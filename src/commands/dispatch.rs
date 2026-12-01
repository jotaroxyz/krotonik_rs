//! Interaction routing, authorisation and cooldowns.
//!
//! Mirrors `src/events/interactionCreate.ts`: resolve the root command and its selected
//! subcommand once, check owner/permission requirements for both, apply the per-user cooldown,
//! then run the leaf handler. Failures are reported with an ephemeral message.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serenity::all::{
    CommandDataOption, CommandDataOptionValue, CommandInteraction, CreateAutocompleteResponse,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    GuildId, Permissions, UserId,
};
use serenity::client::Context;

use super::{Command, Commands};
use crate::app::App;
use crate::logger::root;

pub const COOLDOWN: Duration = Duration::from_secs(3);

const OWNER_DENIED: &str = "❌ Only the server owner can use this command.";
const PERMISSION_DENIED: &str = "❌ You do not have permission to use this command.";

#[derive(Debug, PartialEq, Eq)]
pub enum RouteError {
    UnknownCommand,
    MissingSubcommand,
    UnexpectedGroup,
    UnknownSubcommand,
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownCommand => "Unknown command",
            Self::MissingSubcommand => "Missing subcommand",
            Self::UnexpectedGroup => "Unexpected subcommand group",
            Self::UnknownSubcommand => "Unknown subcommand",
        })
    }
}

impl std::error::Error for RouteError {}

pub struct Routed<'a> {
    pub root: &'a Command,
    pub leaf: &'a Command,
    pub path: String,
}

/// Picks the leaf exactly once; containers never fall back to the root handler.
pub fn route<'a>(
    commands: &'a Commands,
    name: &str,
    subcommand: Option<&str>,
    has_group: bool,
) -> Result<Routed<'a>, RouteError> {
    let root = commands.get(name).ok_or(RouteError::UnknownCommand)?;
    if root.subcommands.is_empty() {
        return Ok(Routed {
            root,
            leaf: root,
            path: root.name.to_string(),
        });
    }
    if has_group {
        return Err(RouteError::UnexpectedGroup);
    }
    let subcommand = subcommand.ok_or(RouteError::MissingSubcommand)?;
    let leaf = root
        .subcommands
        .iter()
        .find(|command| command.name == subcommand)
        .ok_or(RouteError::UnknownSubcommand)?;
    Ok(Routed {
        root,
        leaf,
        path: format!("{} {}", root.name, leaf.name),
    })
}

/// What Discord lets us know about the caller, independent of the interaction object.
pub struct Actor {
    pub user_id: UserId,
    pub guild_id: Option<GuildId>,
    pub member_permissions: Option<Permissions>,
    pub owner_id: Option<UserId>,
}

/// The first failed requirement, checked on the root and then on the leaf (the TypeScript
/// dispatcher checks both when they differ).
pub fn denial(actor: &Actor, root: &Command, leaf: &Command) -> Option<&'static str> {
    let chain: &[&Command] = if std::ptr::eq(root, leaf) {
        &[root]
    } else {
        &[root, leaf]
    };
    for command in chain {
        if command.owner_only && (actor.guild_id.is_none() || actor.owner_id != Some(actor.user_id))
        {
            return Some(OWNER_DENIED);
        }
        if let Some(required) = command.member_permissions {
            let Some(permissions) = actor.member_permissions else {
                return Some(PERMISSION_DENIED);
            };
            if actor.guild_id.is_none() || !permissions.contains(required) {
                return Some(PERMISSION_DENIED);
            }
        }
    }
    None
}

#[derive(Default)]
pub struct Cooldowns {
    last: HashMap<String, Instant>,
}

impl Cooldowns {
    /// Returns the remaining cooldown when the caller must wait, otherwise records the use.
    pub fn check(&mut self, key: &str, now: Instant) -> Option<Duration> {
        if self.last.len() > 4096 {
            let window = COOLDOWN;
            self.last
                .retain(|_, used| now.duration_since(*used) < window);
        }
        match self.last.get(key) {
            Some(used) if now.duration_since(*used) < COOLDOWN => {
                Some(COOLDOWN - now.duration_since(*used))
            }
            _ => {
                self.last.insert(key.to_string(), now);
                None
            }
        }
    }
}

fn selection(interaction: &CommandInteraction) -> (Option<&str>, bool) {
    match interaction.data.options.first() {
        Some(CommandDataOption {
            name,
            value: CommandDataOptionValue::SubCommand(_),
            ..
        }) => (Some(name.as_str()), false),
        Some(CommandDataOption {
            value: CommandDataOptionValue::SubCommandGroup(_),
            ..
        }) => (None, true),
        _ => (None, false),
    }
}

pub async fn handle(app: Arc<App>, ctx: Context, interaction: CommandInteraction) {
    if let Err(error) = dispatch(&app, &ctx, &interaction).await {
        root().scope("interactionCreate").error_with(
            format!("Error executing command {}", interaction.data.name),
            &error,
        );
        reply_ephemeral(
            &ctx,
            &interaction,
            "There was an error executing this command!",
        )
        .await;
    }
}

fn actor_of(ctx: &Context, interaction: &CommandInteraction) -> Actor {
    Actor {
        user_id: interaction.user.id,
        guild_id: interaction.guild_id,
        member_permissions: interaction
            .member
            .as_ref()
            .and_then(|member| member.permissions),
        owner_id: interaction
            .guild_id
            .and_then(|guild_id| ctx.cache.guild(guild_id).map(|guild| guild.owner_id)),
    }
}

async fn dispatch(app: &Arc<App>, ctx: &Context, interaction: &CommandInteraction) -> Result<()> {
    let (subcommand, has_group) = selection(interaction);
    let routed = route(&app.commands, &interaction.data.name, subcommand, has_group)
        .map_err(|error| anyhow!(error.to_string()))?;

    let actor = actor_of(ctx, interaction);
    if let Some(message) = denial(&actor, routed.root, routed.leaf) {
        reply_ephemeral(ctx, interaction, message).await;
        return Ok(());
    }

    let key = format!("{}-{}", routed.path, actor.user_id);
    let remaining = app
        .cooldowns
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .check(&key, Instant::now());
    if let Some(remaining) = remaining {
        reply_ephemeral(
            ctx,
            interaction,
            &format!(
                "Please wait {:.1} more second(s) before using this command again.",
                remaining.as_secs_f64()
            ),
        )
        .await;
        return Ok(());
    }

    let run = routed
        .leaf
        .run
        .ok_or_else(|| anyhow!("Missing command handler"))?;
    root().scope("interactionCreate").debug(format!(
        "Executing command: {} (user {}, guild {})",
        routed.path,
        interaction.user.tag(),
        interaction
            .guild_id
            .map(|guild_id| guild_id.to_string())
            .unwrap_or_default()
    ));
    run(ctx.clone(), app.clone(), interaction.clone()).await
}

/// Autocomplete: denials and unknown commands answer with no choices, matching the TypeScript
/// dispatcher, instead of surfacing an error to the user.
pub async fn handle_autocomplete(app: Arc<App>, ctx: Context, interaction: CommandInteraction) {
    let (subcommand, has_group) = selection(&interaction);
    let allowed = route(&app.commands, &interaction.data.name, subcommand, has_group)
        .ok()
        .filter(|routed| denial(&actor_of(&ctx, &interaction), routed.root, routed.leaf).is_none())
        .and_then(|routed| routed.leaf.autocomplete);
    if let Some(autocomplete) = allowed {
        if let Err(error) = autocomplete(ctx.clone(), app, interaction.clone()).await {
            root().scope("interactionCreate").error_with(
                format!("Error in autocomplete for {}", interaction.data.name),
                &error,
            );
            respond_no_choices(&ctx, &interaction).await;
        }
    } else {
        respond_no_choices(&ctx, &interaction).await;
    }
}

async fn respond_no_choices(ctx: &Context, interaction: &CommandInteraction) {
    let _ = interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Autocomplete(
                CreateAutocompleteResponse::new().set_choices(Vec::new()),
            ),
        )
        .await;
}

/// Ephemeral reply that falls back to a follow-up when the interaction is already acknowledged.
pub async fn reply_ephemeral(ctx: &Context, interaction: &CommandInteraction, content: &str) {
    let response = interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true),
            ),
        )
        .await;
    if response.is_err() {
        let _ = interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content(content)
                    .ephemeral(true),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Command;

    fn leaf(name: &'static str) -> Command {
        Command::new(name, "description").run(|_, _, _| Box::pin(async { Ok(()) }))
    }

    fn registry() -> Commands {
        Commands::new(vec![
            leaf("level"),
            Command::new("nick", "Change nicknames").subcommands(vec![
                leaf("self"),
                leaf("user").member_permissions(Permissions::MANAGE_NICKNAMES),
                leaf("all").owner_only(),
            ]),
        ])
        .expect("valid registry")
    }

    fn actor(user: u64, owner: u64) -> Actor {
        Actor {
            user_id: UserId::new(user),
            guild_id: Some(GuildId::new(1)),
            member_permissions: Some(Permissions::empty()),
            owner_id: Some(UserId::new(owner)),
        }
    }

    #[test]
    fn routes_leaves_once() {
        let commands = registry();
        let routed = route(&commands, "nick", Some("self"), false).expect("routed");
        assert_eq!(routed.path, "nick self");
        assert!(!std::ptr::eq(routed.root, routed.leaf));

        let single = route(&commands, "level", None, false).expect("routed");
        assert!(std::ptr::eq(single.root, single.leaf));
    }

    #[test]
    fn rejects_malformed_selection_without_fallback() {
        let commands = registry();
        assert_eq!(
            route(&commands, "missing", None, false).err(),
            Some(RouteError::UnknownCommand)
        );
        assert_eq!(
            route(&commands, "nick", None, false).err(),
            Some(RouteError::MissingSubcommand)
        );
        assert_eq!(
            route(&commands, "nick", Some("self"), true).err(),
            Some(RouteError::UnexpectedGroup)
        );
        assert_eq!(
            route(&commands, "nick", Some("unknown"), false).err(),
            Some(RouteError::UnknownSubcommand)
        );
    }

    #[test]
    fn owner_only_requires_guild_ownership() {
        let commands = registry();
        let routed = route(&commands, "nick", Some("all"), false).expect("routed");
        assert_eq!(denial(&actor(7, 7), routed.root, routed.leaf), None);
        assert_eq!(
            denial(&actor(8, 7), routed.root, routed.leaf),
            Some(OWNER_DENIED)
        );

        let dm = Actor {
            user_id: UserId::new(7),
            guild_id: None,
            member_permissions: Some(Permissions::empty()),
            owner_id: None,
        };
        assert_eq!(denial(&dm, routed.root, routed.leaf), Some(OWNER_DENIED));
    }

    #[test]
    fn permissions_are_checked_for_the_root_and_the_leaf() {
        let commands = registry();
        let routed = route(&commands, "nick", Some("user"), false).expect("routed");
        assert_eq!(
            denial(&actor(7, 1), routed.root, routed.leaf),
            Some(PERMISSION_DENIED)
        );

        let allowed = Actor {
            user_id: UserId::new(7),
            guild_id: Some(GuildId::new(1)),
            member_permissions: Some(Permissions::MANAGE_NICKNAMES),
            owner_id: Some(UserId::new(1)),
        };
        assert_eq!(denial(&allowed, routed.root, routed.leaf), None);

        let public = route(&commands, "nick", Some("self"), false).expect("routed");
        assert_eq!(denial(&actor(7, 1), public.root, public.leaf), None);
    }

    #[test]
    fn cooldown_round_trips() {
        let mut cooldowns = Cooldowns::default();
        let now = Instant::now();
        assert_eq!(cooldowns.check("level-1", now), None);
        let remaining = cooldowns
            .check("level-1", now + Duration::from_millis(1000))
            .expect("cooling");
        assert!((remaining.as_secs_f64() - 2.0).abs() < 0.01);
        assert_eq!(cooldowns.check("level-1", now + COOLDOWN), None);
        assert_eq!(cooldowns.check("level-2", now), None);
    }
}
