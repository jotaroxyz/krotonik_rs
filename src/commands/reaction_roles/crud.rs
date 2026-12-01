use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Result, bail};
use serenity::all::{
    ChannelId, CommandInteraction, CreateEmbed, CreateInteractionResponseFollowup,
    EditInteractionResponse, EditMessage, EmojiId, GuildId, Message, MessageId, Permissions,
    ReactionType, RoleId,
};
use serenity::client::Context;

use super::embed::{list_pages, render_updated_embeds};
use crate::app::App;
use crate::commands::{option_bool, option_role, option_string};
use crate::discord;
use crate::logger::root;
use crate::modules::reaction_roles::emoji::{emojis_equal, parse_emoji, reaction_string};
use crate::modules::reaction_roles::messages::{guild_messages, remove_message, update_message};
use crate::storage::{ReactionRoleEntry, ReactionRoleMessage};

/// Adds or removes one entry, mirroring `changeEntry` in the TypeScript wizard.
fn change_entry(
    current: &ReactionRoleMessage,
    emoji: &str,
    entry: Option<ReactionRoleEntry>,
) -> Result<ReactionRoleMessage> {
    let index = current
        .entries
        .iter()
        .position(|item| emojis_equal(&item.emoji, emoji));
    match (index, entry) {
        (Some(_), Some(_)) => bail!("This emoji is already used in this reaction role message!"),
        (Some(index), None) => {
            let mut next = current.clone();
            next.entries.remove(index);
            Ok(next)
        }
        (None, Some(entry)) => {
            let mut next = current.clone();
            next.entries.push(entry);
            Ok(next)
        }
        (None, None) => bail!("No role found with that emoji in this message!"),
    }
}

fn reaction_type(emoji: &str) -> ReactionType {
    let parsed = parse_emoji(emoji);
    match &parsed.id {
        Some(id) => ReactionType::Custom {
            animated: parsed.animated,
            id: EmojiId::new(id.parse().unwrap_or_default()),
            name: Some(parsed.name),
        },
        None => ReactionType::Unicode(parsed.name),
    }
}

pub(super) fn guild_emojis(ctx: &Context, guild_id: GuildId) -> HashSet<EmojiId> {
    ctx.cache
        .guild(guild_id)
        .map(|guild| guild.emojis.keys().copied().collect())
        .unwrap_or_default()
}

/// Bot permissions in a channel, read from the cache without holding guards across awaits.
pub(super) fn bot_permissions(
    ctx: &Context,
    guild_id: GuildId,
    channel: &serenity::all::GuildChannel,
) -> Option<Permissions> {
    let cache = &ctx.cache;
    let guild = cache.guild(guild_id)?;
    let bot_id = cache.current_user().id;
    let member = guild.members.get(&bot_id)?;
    Some(guild.user_permissions_in(channel, member))
}

/// Whether the bot may assign the role: exists, unmanaged, not @everyone, below its top role.
pub(super) fn assignable(ctx: &Context, guild_id: GuildId, role_id: RoleId) -> bool {
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return false;
    };
    let Some(role) = guild.roles.get(&role_id) else {
        return false;
    };
    let bot_id = ctx.cache.current_user().id;
    let Some(bot) = guild.members.get(&bot_id) else {
        return false;
    };
    let highest = bot
        .roles
        .iter()
        .filter_map(|role_id| guild.roles.get(role_id))
        .map(|role| role.position)
        .max()
        .unwrap_or(0);
    !role.managed && role.id != RoleId::new(guild_id.get()) && role.position < highest
}

pub(super) async fn fetch_message(
    ctx: &Context,
    channel_id: ChannelId,
    message_id: &str,
) -> Option<Message> {
    let id = message_id.parse::<u64>().ok()?;
    tokio::time::timeout(
        discord::REST_DEADLINE,
        channel_id.message(&ctx.http, MessageId::new(id)),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

pub(super) async fn apply_reactions(
    ctx: &Context,
    message: &Message,
    entries: &[ReactionRoleEntry],
) -> bool {
    let mut synced = true;
    for entry in entries {
        match tokio::time::timeout(
            discord::REST_DEADLINE,
            message.react(&ctx.http, reaction_type(&entry.emoji)),
        )
        .await
        {
            Ok(Ok(_)) => {}
            _ => {
                synced = false;
                root().scope("rr create").warn(format!(
                    "Failed to add reaction {} to message {}",
                    entry.emoji, message.id
                ));
            }
        }
    }
    synced
}

pub(super) async fn list_execute(
    ctx: Context,
    _app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    discord::defer_ephemeral(&ctx, &interaction).await;
    let Some(guild_id) = interaction.guild_id else {
        discord::edit_response(
            &ctx,
            &interaction,
            "No reaction role messages configured in this server.",
        )
        .await;
        return Ok(());
    };
    let pages = list_pages(&guild_messages(&guild_id.to_string()).await?);
    let Some((first, rest)) = pages.split_first() else {
        discord::edit_response(
            &ctx,
            &interaction,
            "No reaction role messages configured in this server.",
        )
        .await;
        return Ok(());
    };
    let _ = interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new().embeds(vec![first.clone()]),
        )
        .await;
    for page in rest {
        let _ = interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .embed(page.clone())
                    .ephemeral(true),
            )
            .await;
    }
    Ok(())
}

pub(super) async fn delete_execute(
    ctx: Context,
    _app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    discord::defer_ephemeral(&ctx, &interaction).await;
    let Some(guild_id) = interaction.guild_id else {
        discord::edit_response(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let Some(id) = option_string(&interaction, "config_id") else {
        discord::edit_response(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let removed = match remove_message(id, &guild_id.to_string()).await {
        Ok(removed) => removed,
        Err(_) => {
            discord::edit_response(&ctx, &interaction, "Failed to delete reaction role.").await;
            return Ok(());
        }
    };
    let Some(record) = removed else {
        discord::edit_response(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let mut synced = true;
    if option_bool(&interaction, "delete_message").unwrap_or(false) {
        let channel = record.channel_id.parse::<u64>().ok().map(ChannelId::new);
        let message = record.message_id.parse::<u64>().ok().map(MessageId::new);
        match (channel, message) {
            (Some(channel), Some(message)) => {
                if let Err(error) = channel.delete_message(&ctx.http, message).await {
                    synced = false;
                    root()
                        .scope("rr delete")
                        .warn_with("Failed to delete Discord message", &error);
                }
            }
            _ => synced = false,
        }
    }
    discord::edit_response(
        &ctx,
        &interaction,
        if synced {
            "✅ Deleted reaction role config."
        } else {
            "⚠️ Config deleted, but the Discord message could not be deleted."
        },
    )
    .await;
    Ok(())
}

pub(super) async fn mutate_role(
    ctx: Context,
    _app: Arc<App>,
    interaction: CommandInteraction,
    adding: bool,
) -> Result<()> {
    discord::defer_ephemeral(&ctx, &interaction).await;
    let scope = if adding { "rr add" } else { "rr remove" };
    let Some(guild_id) = interaction.guild_id else {
        discord::edit_response(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };
    let Some(id) = option_string(&interaction, "config_id") else {
        discord::edit_response(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };
    let emoji = option_string(&interaction, "emoji")
        .unwrap_or_default()
        .trim()
        .to_string();
    let role_id = option_role(&interaction, "role");

    if adding {
        let parsed = parse_emoji(&emoji);
        if emoji.is_empty()
            || (parsed.id.is_some()
                && !guild_emojis(&ctx, guild_id).contains(&EmojiId::new(
                    parsed
                        .id
                        .as_deref()
                        .unwrap_or_default()
                        .parse()
                        .unwrap_or_default(),
                )))
        {
            discord::edit_response(&ctx, &interaction, "Custom emoji not found in this server!")
                .await;
            return Ok(());
        }
        match role_id {
            Some(role) if assignable(&ctx, guild_id, role) => {}
            _ => {
                discord::edit_response(
                    &ctx,
                    &interaction,
                    "I cannot assign that role (managed role or hierarchy too high)!",
                )
                .await;
                return Ok(());
            }
        }
    }

    let guild_key = guild_id.to_string();
    let Some(snapshot) = guild_messages(&guild_key)
        .await?
        .into_iter()
        .find(|message| message.id == id)
    else {
        discord::edit_response(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };

    // fetching is best-effort; failures only skip the Discord-side sync.
    let (channel_id, message_id) = match snapshot.channel_id.parse::<u64>() {
        Ok(channel_id) => (ChannelId::new(channel_id), snapshot.message_id.clone()),
        Err(_) => {
            discord::edit_response(&ctx, &interaction, "Reaction role message not found!").await;
            return Ok(());
        }
    };
    let fetched = fetch_message(&ctx, channel_id, &message_id).await;
    let bot_id = ctx.cache.current_user().id;
    let owned = fetched
        .as_ref()
        .is_some_and(|message| message.author.id == bot_id);
    let previous_entries = snapshot.entries.clone();
    let base_description = fetched
        .as_ref()
        .and_then(|message| message.embeds.first())
        .and_then(|embed| embed.description.clone())
        .unwrap_or_default();

    let mut rendered: Option<Vec<CreateEmbed>> = None;
    let updated = update_message(id, &guild_key, |current| {
        let proposed = change_entry(
            current,
            &emoji,
            if adding {
                role_id.map(|role| ReactionRoleEntry {
                    emoji: emoji.clone(),
                    role_id: role.to_string(),
                    emoji_id: None,
                    emoji_name: None,
                    emoji_animated: None,
                })
            } else {
                None
            },
        )?;
        if let (true, Some(message)) = (owned, &fetched) {
            let embeds = render_updated_embeds(
                message,
                &base_description,
                &previous_entries,
                &proposed.entries,
            )?;
            rendered = Some(embeds);
        }
        Ok(proposed)
    })
    .await;

    let updated = match updated {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            discord::edit_response(&ctx, &interaction, "Reaction role message not found!").await;
            return Ok(());
        }
        Err(error) => {
            discord::edit_response(
                &ctx,
                &interaction,
                &format!("❌ Config not changed: {error}"),
            )
            .await;
            return Ok(());
        }
    };

    let mut synced = fetched.is_some();
    if let Some(mut message) = fetched.clone() {
        let reaction = reaction_type(&emoji);
        if adding {
            if message.react(&ctx.http, reaction).await.is_err() {
                synced = false;
                root()
                    .scope(scope)
                    .warn(format!("Failed to sync reaction on {}", updated.message_id));
            }
        } else if message
            .reactions
            .iter()
            .any(|item| emojis_equal(&reaction_string(&item.reaction_type), &emoji))
            && message
                .delete_reaction(&ctx.http, Some(bot_id), reaction)
                .await
                .is_err()
        {
            synced = false;
            root().scope(scope).warn(format!(
                "Failed to remove reaction from {}",
                updated.message_id
            ));
        }
        if let Some(embeds) = rendered.take()
            && message
                .edit(&ctx.http, EditMessage::new().embeds(embeds))
                .await
                .is_err()
        {
            synced = false;
            root()
                .scope(scope)
                .warn(format!("Failed to sync embed on {}", updated.message_id));
        }
    }

    discord::edit_response(
        &ctx,
        &interaction,
        if synced {
            if adding {
                "✅ Role added to config and message synced."
            } else {
                "✅ Role removed from config and message synced."
            }
        } else {
            "⚠️ Config saved, but the Discord message did not fully sync."
        },
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(emoji: &str, role: &str) -> ReactionRoleEntry {
        ReactionRoleEntry {
            emoji: emoji.into(),
            role_id: role.into(),
            emoji_id: None,
            emoji_name: None,
            emoji_animated: None,
        }
    }

    fn config(entries: Vec<ReactionRoleEntry>) -> ReactionRoleMessage {
        ReactionRoleMessage {
            id: "rr_1".into(),
            message_id: "8".into(),
            channel_id: "2".into(),
            guild_id: "1".into(),
            title: "title".into(),
            entries,
            created_at: 0,
            updated_at: 0,
            created_by: "9".into(),
        }
    }

    #[test]
    fn change_entry_adds_removes_and_rejects_conflicts() {
        let base = config(vec![entry("😭", "1")]);
        let added = change_entry(&base, "🤙", Some(entry("🤙", "2"))).expect("added");
        assert_eq!(added.entries.len(), 2);

        assert!(change_entry(&base, "😭", Some(entry("😭", "2"))).is_err());
        assert!(change_entry(&base, "🤙", None).is_err());

        let removed = change_entry(&base, "😭", None).expect("removed");
        assert!(removed.entries.is_empty());

        let custom = config(vec![entry("<:kek:123456789012345678>", "1")]);
        assert!(
            change_entry(
                &custom,
                "<a:kek:123456789012345678>",
                Some(entry("<a:kek:123456789012345678>", "2"))
            )
            .is_err()
        );
    }
}
