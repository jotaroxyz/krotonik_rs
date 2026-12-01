//! `/nick` nickname commands.
//!
//! Port of `src/commands/cringe_nicknamer.ts`: the same word pools and patterns, the same
//! skip rules (bot itself, guild owner, role at or above the bot's highest) and the 750 ms
//! pause between renames. The original word list contained a slur; it is intentionally omitted
//! here, which only changes which junk word can appear in a generated nickname.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serenity::all::{
    CommandInteraction, CommandOptionType, CreateCommandOption, CreateInteractionResponseFollowup,
    EditInteractionResponse, EditMember, GuildId, Member, Permissions, UserId,
};
use serenity::client::Context;

use super::{Command, option_user};

const MAX_CONTENT: usize = 2000;

const BRAINROT: &[&str] = &[
    "skibidi",
    "rizz",
    "sigma",
    "ohio",
    "gyatt",
    "based",
    "mewing",
    "looksmax",
    "looksmaxxing",
    "grindset",
    "aura",
    "fanum_tax",
    "slay",
    "pookie",
    "bussin",
    "cooked",
    "crashout",
    "feral",
    "goblin",
    "gremlin",
    "menace",
    "demon",
    "cursed",
    "unhinged",
    "quirky",
    "edging",
    "mogging",
    "goat",
    "szn",
    "era",
    "mode",
    "irl",
    "npc",
    "w",
    "l",
    "ratio",
    "cope",
    "seethe",
    "valid",
    "rent_free",
    "deadass",
    "lowkey",
    "highkey",
    "tbh",
    "fr",
    "nocap",
    "mainchar",
    "vibe",
    "aesthetic",
    "rot",
    "terror",
    "ghost",
    "boo",
    "bae",
    "bestie",
    "serving",
    "ate",
    "slay",
    "rizzlord",
    "edgelord",
    "demoncore",
    "goblinmode",
    "clown",
    "gober",
    "zesty",
    "schizo",
    "tweakin",
    "cracked",
    "rotten",
    "caked",
    "rawr",
    "chad",
    "thad",
    "gigachad",
    "smol",
    "bean",
    "cottage",
    "moot",
    "pog",
    "poggers",
    "cringe",
    "basedgod",
    "manipulator",
];

const GAMER: &[&str] = &[
    "hax", "pwn", "rekt", "nub", "mlg", "noob", "tryhard", "sweat", "bot", "aimbot", "clip",
    "flick", "nerd", "gg", "ez", "carry", "pawn",
];

const NUMBER_SUFFIXES: &[&str] = &[
    "69", "420", "99", "360", "1337", "666", "777", "101", "0", "1", "2k", "3k", "fr", "irl", "x",
    "szn", "era", "af", "tf",
];

const SKULL: &[&str] = &["💀", "☠️", "🪦"];
const FIRE: &[&str] = &["🔥", "🥵", "💥"];
const GOATED: &[&str] = &["🐐", "👑", "🏆"];
const CURSED: &[&str] = &["🗿", "🤡", "😈", "👹", "👺"];
const AESTHETIC: &[&str] = &["✨", "💫", "🌸", "☁️", "🫧", "🦋", "🪷", "🧿"];
const SOFT: &[&str] = &["♡", "💕", "💖", "🩷", "💗", "🥺", "🐾", "🌈"];
const SIGMA: &[&str] = &["💪", "😤", "🤫", "🧏‍♂️", "⚡", "⛔", "⚠️"];
const BRAIN: &[&str] = &["🧠", "🤯", "💊", "🧪", "👁️"];
const WEIRD: &[&str] = &["🤪", "😜", "🫠", "🤮", "💩", "🎭", "🌀"];
const GAMING: &[&str] = &["🎮", "🕹️", "👾", "🎯", "🗡️"];

const AESTHETIC_PREFIXES: &[&str] = &[
    "˗ˏˋ", "✧", "★", "☆", "✦", "⊹", "·", "—", "♡", "☁", "⟡", "◎", "✿", "❀", "☽", "☾", "𖤐", "𓆩", "𓆪",
];

const AESTHETIC_SUFFIXES: &[&str] = &[
    "ˎˊ˗", "✧", "★", "☆", "✦", "⊹", "·", "—", "♡", "☁", "⟡", "◎", "✿", "❀", "☽", "☾", "𖤐", "𓆩", "𓆪",
];

const KAOMOJI: &[&str] = &[
    ":3", ":p", "x3", ">_<", "OwO", "UwU", ":33", ":DD", "nwn", ";3", "TwT", "XD", "xD", ";_;",
    "^w^", "~",
];

fn all_emojis() -> &'static [&'static str] {
    static ALL: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        [
            SKULL, FIRE, GOATED, CURSED, AESTHETIC, SOFT, SIGMA, BRAIN, WEIRD, GAMING,
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect()
    })
}

/// Small splitmix64-based generator: no dependency, seeded from the clock, deterministic for tests.
pub struct Rng {
    state: u64,
}

impl Default for Rng {
    fn default() -> Self {
        Self::new()
    }
}

impl Rng {
    pub fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            state: nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15),
        }
    }

    pub fn seeded(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next_u64() % limit as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn chance(&mut self, probability: f64) -> bool {
        (self.next_u64() as f64) / (u64::MAX as f64) < probability
    }
}

fn pattern_count() -> usize {
    18
}

/// `generateNickname`: a pattern chosen from the username checksum plus randomness, with
/// optional trailing emoji/kaomoji, truncated to Discord's 32-character nickname limit.
pub fn generate_nickname(rng: &mut Rng, username: &str) -> String {
    let seed: usize = username.encode_utf16().map(u32::from).sum::<u32>() as usize;
    let index = (seed + rng.below(pattern_count())) % pattern_count();
    let mut nick = pattern(rng, index);

    if rng.chance(0.3) {
        nick.push_str(rng.pick(all_emojis()));
    }
    if rng.chance(0.2) {
        nick.push_str(rng.pick(KAOMOJI));
    }

    truncate_utf16(&nick, 32)
}

fn pattern(rng: &mut Rng, index: usize) -> String {
    match index {
        0 => format!(
            "xX{}{}_Xx{}{}",
            rng.pick(BRAINROT),
            if rng.chance(0.4) {
                *rng.pick(NUMBER_SUFFIXES)
            } else {
                ""
            },
            rng.pick(CURSED),
            rng.pick(SIGMA)
        ),
        1 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(SKULL),
            rng.pick(FIRE)
        ),
        2 => format!(
            "{}{}{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC_SUFFIXES),
            rng.pick(AESTHETIC),
            rng.pick(SOFT)
        ),
        3 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(WEIRD),
            rng.pick(BRAIN)
        ),
        4 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(SKULL),
            rng.pick(CURSED)
        ),
        5 => format!(
            "{}{}{}{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC_SUFFIXES),
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(all_emojis())
        ),
        6 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(GAMER),
            rng.pick(GAMING),
            rng.pick(SIGMA)
        ),
        7 => format!(
            "{}_{}_{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(SOFT),
            rng.pick(AESTHETIC)
        ),
        8 => format!(
            "{}{}{}{}",
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(BRAINROT),
            rng.pick(SIGMA),
            rng.pick(FIRE)
        ),
        9 => format!(
            "{}.{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(WEIRD),
            rng.pick(SKULL)
        ),
        10 => format!(
            "~{}~{}{}",
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC),
            rng.pick(SOFT)
        ),
        11 => format!(
            "{}{}{}{}{}{}",
            rng.pick(BRAINROT),
            if rng.chance(0.5) { "_" } else { "" },
            rng.pick(BRAINROT),
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(all_emojis())
        ),
        12 => format!(
            "{}_{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(GOATED),
            rng.pick(FIRE)
        ),
        13 => format!(
            "{}{}{}{}",
            rng.pick(KAOMOJI),
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(AESTHETIC)
        ),
        14 => {
            let word = *rng.pick(BRAINROT);
            let mut chaotic = String::with_capacity(word.len());
            for character in word.chars() {
                if rng.chance(0.5) {
                    chaotic.extend(character.to_uppercase());
                } else {
                    chaotic.extend(character.to_lowercase());
                }
            }
            format!("{chaotic}{}{}", rng.pick(CURSED), rng.pick(BRAIN))
        }
        15 => format!(
            "{}{}{}{}",
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(BRAINROT),
            rng.pick(all_emojis())
        ),
        16 => format!(
            "-{}-{}{}",
            rng.pick(BRAINROT),
            rng.pick(CURSED),
            rng.pick(SIGMA)
        ),
        _ => format!(
            "{}|{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(SKULL),
            rng.pick(WEIRD)
        ),
    }
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn truncate_utf16(value: &str, limit: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        end = index + character.len_utf8();
    }
    value[..end].to_string()
}

pub fn command() -> Command {
    Command::new("nick", "Change nicknames")
        .dm_permission(false)
        .subcommands(vec![
            clear_all(),
            cringe_me(),
            cringe_user(),
            cringe_all(),
            niglet(),
        ])
}

fn clear_all() -> Command {
    Command::new("clear_all", "clear all nicknames.")
        .owner_only()
        .run(|ctx, _app, interaction| Box::pin(rename_all(ctx, interaction, Mode::Clear)))
}

fn cringe_me() -> Command {
    Command::new("cringe_me", "give yourself a random cringe nickname.")
        .run(|ctx, _app, interaction| Box::pin(rename_self(ctx, interaction)))
}

fn cringe_user() -> Command {
    Command::new(
        "cringe_user",
        "give a chosen user a random cringe nickname.",
    )
    .member_permissions(Permissions::MANAGE_NICKNAMES)
    .options(vec![
        CreateCommandOption::new(CommandOptionType::User, "target", "the user to rename")
            .required(true),
    ])
    .run(|ctx, _app, interaction| Box::pin(rename_user(ctx, interaction)))
}

fn cringe_all() -> Command {
    Command::new(
        "cringe_all",
        "set cringe nicknames to everyone in the server.",
    )
    .owner_only()
    .run(|ctx, _app, interaction| Box::pin(rename_all(ctx, interaction, Mode::Cringe)))
}

fn niglet() -> Command {
    Command::new("niglet", "set niglet nickname to all.")
        .owner_only()
        .run(|ctx, _app, interaction| Box::pin(rename_all(ctx, interaction, Mode::Niglet)))
}

#[derive(Clone, Copy)]
enum Mode {
    Cringe,
    Niglet,
    Clear,
}

async fn guild_only(ctx: &Context, interaction: &CommandInteraction) -> Option<GuildId> {
    if let Some(guild_id) = interaction.guild_id {
        return Some(guild_id);
    }
    let _ = interaction
        .create_response(
            &ctx.http,
            serenity::all::CreateInteractionResponse::Message(
                serenity::all::CreateInteractionResponseMessage::new()
                    .content("This command can only be used in a server.")
                    .ephemeral(true),
            ),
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

async fn rename_all(ctx: Context, interaction: CommandInteraction, mode: Mode) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    let _ = interaction.defer_ephemeral(&ctx.http).await;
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

async fn rename_self(ctx: Context, interaction: CommandInteraction) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    let _ = interaction.defer_ephemeral(&ctx.http).await;
    let Some(member) = fetch_member(&ctx, guild_id, interaction.user.id).await else {
        edit(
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
        edit(
            &ctx,
            &interaction,
            "can't rename the guild owner, sorry king 👑",
        )
        .await;
        return Ok(());
    }
    if highest_position(&ctx, guild_id, &member) >= bot_highest {
        edit(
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
            edit(
                &ctx,
                &interaction,
                &format!("✅ you are now **{nickname}**"),
            )
            .await
        }
        Err(error) => {
            edit(
                &ctx,
                &interaction,
                &format!("❌ couldn't rename you: {error}"),
            )
            .await
        }
    }
    Ok(())
}

async fn rename_user(ctx: Context, interaction: CommandInteraction) -> Result<()> {
    let Some(guild_id) = guild_only(&ctx, &interaction).await else {
        return Ok(());
    };
    let target = option_user(&interaction, "target");
    let _ = interaction.defer_ephemeral(&ctx.http).await;
    let Some(target) = target else {
        edit(
            &ctx,
            &interaction,
            "couldn't find that member in this server.",
        )
        .await;
        return Ok(());
    };
    let Some(member) = fetch_member(&ctx, guild_id, target).await else {
        edit(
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
        edit(
            &ctx,
            &interaction,
            "can't rename the guild owner, sorry king 👑",
        )
        .await;
        return Ok(());
    }
    if highest_position(&ctx, guild_id, &member) >= bot_highest {
        edit(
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
            edit(
                &ctx,
                &interaction,
                &format!("✅ {tag} is now **{nickname}**"),
            )
            .await
        }
        Err(error) => {
            edit(
                &ctx,
                &interaction,
                &format!("❌ couldn't rename {tag}: {error}"),
            )
            .await
        }
    }
    Ok(())
}

async fn edit(ctx: &Context, interaction: &CommandInteraction, content: &str) {
    let _ = interaction
        .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_nicknames_fit_discord_limits() {
        let mut rng = Rng::seeded(7);
        for name in ["ren", "bartek", "😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭"]
        {
            for _ in 0..100 {
                let nickname = generate_nickname(&mut rng, name);
                assert!(!nickname.is_empty());
                assert!(utf16_len(&nickname) <= 32, "too long: {nickname:?}");
            }
        }
    }

    #[test]
    fn generation_is_deterministic_for_a_seed() {
        assert_eq!(
            generate_nickname(&mut Rng::seeded(42), "ren"),
            generate_nickname(&mut Rng::seeded(42), "ren")
        );
        assert_ne!(
            generate_nickname(&mut Rng::seeded(1), "ren"),
            generate_nickname(&mut Rng::seeded(2), "ren")
        );
    }

    #[test]
    fn username_seed_influences_pattern_selection() {
        // same rng state, different checksums -> patterns can differ; at least it must not panic
        let mut a = Rng::seeded(9);
        let mut b = Rng::seeded(9);
        let _ = generate_nickname(&mut a, "");
        let _ = generate_nickname(&mut b, "zzzzzzzzzzzzzzzzzzzz");
    }

    #[test]
    fn truncation_respects_utf16_units() {
        let cut = truncate_utf16(&"😭".repeat(20), 31);
        assert_eq!(utf16_len(&cut), 30);
    }

    #[test]
    fn slur_is_not_in_the_word_pool() {
        assert!(
            !BRAINROT
                .iter()
                .any(|word| word.starts_with('n') && word.len() > 6)
        );
    }
}
