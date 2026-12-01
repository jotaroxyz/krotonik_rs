//! `/nick` handlers: the 750 ms spaced rename loop and the single-member variants.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Result;
use serenity::all::{
    CommandInteraction, CreateInteractionResponseFollowup, EditInteractionResponse, EditMember,
    GuildId, Member, UserId,
};
use serenity::client::Context;

use super::Mode;
use super::generate::{generate_nickname, utf16_len};
use crate::commands::option_user;
use crate::discord;
use crate::rng::Rng;

const MAX_CONTENT: usize = 2000;

async fn guild_only(ctx: &Context, interaction: &CommandInteraction) -> Option<GuildId> {
    if let Some(guild_id) = interaction.guild_id {
        return Some(guild_id);
    }
    discord::reply_ephemeral(
        ctx,
        interaction,
        "This command can only be used in a server.",
    )
    .await;
    None
}

async fn fetch_all_members(ctx: &Context, guild_id: GuildId) -> Result<Vec<Member>> {
    let mut members = Vec::new();
    let mut after: Option<UserId> = None;
    loop {
        let page = guild_id.members(&ctx.http, Some(1000), after).await?;
        let Some(last) = page.last().map(|member| member.user.id) else {
            break;
        };
        members.extend(page);
        if after == Some(last) {
            break;
        }
        after = Some(last);
    }
    Ok(members)
}

/// Highest role position held by the given member.
fn highest_position(ctx: &Context, guild_id: GuildId, member: &Member) -> u16 {
    ctx.cache
        .guild(guild_id)
        .map(|guild| {
            member
                .roles
                .iter()
                .filter_map(|role_id| guild.roles.get(role_id))
                .map(|role| role.position)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

fn bot_highest_position(ctx: &Context, guild_id: GuildId, bot_id: UserId) -> u16 {
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return 0;
    };
    let Some(bot) = guild.members.get(&bot_id).cloned() else {
        return 0;
    };
    drop(guild);
    highest_position(ctx, guild_id, &bot)
}

fn owner_of(ctx: &Context, guild_id: GuildId) -> Option<UserId> {
    ctx.cache.guild(guild_id).map(|guild| guild.owner_id)
}

async fn push_line(
    ctx: &Context,
    interaction: &CommandInteraction,
    lines: &mut VecDeque<String>,
    line: String,
) {
    lines.push_back(line);
    let mut content = lines.iter().cloned().collect::<Vec<_>>().join("\n");
    while utf16_len(&content) > MAX_CONTENT && !lines.is_empty() {
        lines.pop_front();
        content = lines.iter().cloned().collect::<Vec<_>>().join("\n");
    }
    let _ = interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new().content(if content.is_empty() {
                "starting...".to_string()
            } else {
                content
            }),
        )
        .await;
}

pub(super) async fn rename_all(
    ctx: Context,
    interaction: CommandInteraction,
    mode: Mode,
) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    discord::defer_ephemeral(&ctx, &interaction).await;
    let members = fetch_all_members(&ctx, guild_id).await?;
    let bot_id = ctx.cache.current_user().id;
    let bot_highest = bot_highest_position(&ctx, guild_id, bot_id);
    let owner = owner_of(&ctx, guild_id);

    let mut rng = Rng::new();
    let mut renamed = 0u32;
    let mut skipped = 0u32;
    let mut failed = 0u32;
    let mut lines: VecDeque<String> = VecDeque::new();

    for member in members {
        let tag = member.user.tag();
        if member.user.id == bot_id {
            push_line(
                &ctx,
                &interaction,
                &mut lines,
                format!("⏭️ Skipping bot ({tag})"),
            )
            .await;
            skipped += 1;
            continue;
        }
        if Some(member.user.id) == owner {
            push_line(
                &ctx,
                &interaction,
                &mut lines,
                format!("⏭️ Skipping guild owner ({tag})"),
            )
            .await;
            skipped += 1;
            continue;
        }
        if highest_position(&ctx, guild_id, &member) >= bot_highest {
            push_line(
                &ctx,
                &interaction,
                &mut lines,
                format!("⛔ Can't rename {tag} — role hierarchy too high"),
            )
            .await;
            skipped += 1;
            continue;
        }

        let nickname = match mode {
            Mode::Cringe => Some(generate_nickname(&mut rng, &member.user.name)),
            Mode::Niglet => Some(format!("niglet #{}", renamed + 1)),
            Mode::Clear => None,
        };
        let reason = match mode {
            Mode::Cringe => "cringe nicknamer bot 🤡",
            Mode::Niglet => "niglet nicknamer 🤡",
            Mode::Clear => "clear nickname",
        };
        let result =
            rename_member(&ctx, guild_id, member.user.id, nickname.as_deref(), reason).await;
        match result {
            Ok(()) => {
                renamed += 1;
                let line = match &nickname {
                    Some(nickname) => format!("✅ {tag} → {nickname}"),
                    None => format!("✅ {tag}"),
                };
                push_line(&ctx, &interaction, &mut lines, line).await;
                tokio::time::sleep(Duration::from_millis(750)).await;
            }
            Err(error) => {
                failed += 1;
                push_line(
                    &ctx,
                    &interaction,
                    &mut lines,
                    format!("❌ Failed to rename {tag}: {error}"),
                )
                .await;
            }
        }
    }

    let _ = interaction
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new()
                .content(format!(
                    "**Operation finished**\n✅ Renamed: {renamed}\n⏭️ Skipped: {skipped}\n❌ Failed: {failed}"
                ))
                .ephemeral(true),
        )
        .await;
    Ok(())
}

/// `shortcut:` clearing sends an empty nickname because `EditMember` cannot express `null`;
/// Discord treats an empty nickname as "no nickname". A rejection surfaces as a failed rename.
async fn rename_member(
    ctx: &Context,
    guild_id: GuildId,
    user_id: UserId,
    nickname: Option<&str>,
    reason: &str,
) -> Result<(), Box<serenity::Error>> {
    let edit = EditMember::new()
        .nickname(nickname.unwrap_or_default())
        .audit_log_reason(reason);
    guild_id
        .edit_member(&ctx.http, user_id, edit)
        .await
        .map(|_| ())
        .map_err(Box::new)
}

async fn fetch_member(ctx: &Context, guild_id: GuildId, user_id: UserId) -> Option<Member> {
    if let Some(member) = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| guild.members.get(&user_id).cloned())
    {
        return Some(member);
    }
    guild_id.member(&ctx.http, user_id).await.ok()
}

pub(super) async fn rename_self(ctx: Context, interaction: CommandInteraction) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    discord::defer_ephemeral(&ctx, &interaction).await;
    let Some(member) = fetch_member(&ctx, guild_id, interaction.user.id).await else {
        discord::edit_response(
            &ctx,
            &interaction,
            "couldn't find that member in this server.",
        )
        .await;
        return Ok(());
    };
    let bot_id = ctx.cache.current_user().id;
    let bot_highest = bot_highest_position(&ctx, guild_id, bot_id);
    if Some(member.user.id) == owner_of(&ctx, guild_id) {
        discord::edit_response(
            &ctx,
            &interaction,
            "can't rename the guild owner, sorry king 👑",
        )
        .await;
        return Ok(());
    }
    if highest_position(&ctx, guild_id, &member) >= bot_highest {
        discord::edit_response(
            &ctx,
            &interaction,
            "your role is too high for me to rename you ⛔",
        )
        .await;
        return Ok(());
    }
    let nickname = generate_nickname(&mut Rng::new(), &member.user.name);
    match rename_member(
        &ctx,
        guild_id,
        member.user.id,
        Some(&nickname),
        &format!("requested by {}", interaction.user.tag()),
    )
    .await
    {
        Ok(()) => {
            discord::edit_response(
                &ctx,
                &interaction,
                &format!("✅ you are now **{nickname}**"),
            )
            .await
        }
        Err(error) => {
            discord::edit_response(
                &ctx,
                &interaction,
                &format!("❌ couldn't rename you: {error}"),
            )
            .await
        }
    }
    Ok(())
}

pub(super) async fn rename_user(ctx: Context, interaction: CommandInteraction) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    let target = option_user(&interaction, "target");
    discord::defer_ephemeral(&ctx, &interaction).await;
    let Some(target) = target else {
        discord::edit_response(
            &ctx,
            &interaction,
            "couldn't find that member in this server.",
        )
        .await;
        return Ok(());
    };
    let Some(member) = fetch_member(&ctx, guild_id, target).await else {
        discord::edit_response(
            &ctx,
            &interaction,
            "couldn't find that member in this server.",
        )
        .await;
        return Ok(());
    };
    let bot_id = ctx.cache.current_user().id;
    let bot_highest = bot_highest_position(&ctx, guild_id, bot_id);
    let tag = member.user.tag();
    if Some(member.user.id) == owner_of(&ctx, guild_id) {
        discord::edit_response(
            &ctx,
            &interaction,
            "can't rename the guild owner, sorry king 👑",
        )
        .await;
        return Ok(());
    }
    if highest_position(&ctx, guild_id, &member) >= bot_highest {
        discord::edit_response(
            &ctx,
            &interaction,
            &format!("⛔ can't rename {tag}, their role is too high for me."),
        )
        .await;
        return Ok(());
    }
    let nickname = generate_nickname(&mut Rng::new(), &member.user.name);
    match rename_member(
        &ctx,
        guild_id,
        member.user.id,
        Some(&nickname),
        &format!("set by admin {}", interaction.user.tag()),
    )
    .await
    {
        Ok(()) => {
            discord::edit_response(
                &ctx,
                &interaction,
                &format!("✅ {tag} is now **{nickname}**"),
            )
            .await
        }
        Err(error) => {
            discord::edit_response(
                &ctx,
                &interaction,
                &format!("❌ couldn't rename {tag}: {error}"),
            )
            .await
        }
    }
    Ok(())
}
