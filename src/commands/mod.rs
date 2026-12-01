//! Slash command registry and registration.
//!
//! Mirrors the metadata contract in `src/types/index.ts` and the validation in
//! `src/handlers/commands.ts`: containers hold subcommands, leaves hold a handler, and each
//! command is registered with Discord globally or in `GUILD_ID`.

pub mod add;
pub mod dispatch;
pub mod level;
pub mod nicknames;
pub mod reaction_roles;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use serenity::all::{
    Command as DiscordCommand, CommandDataOption, CommandDataOptionValue, CommandInteraction,
    CommandOptionType, CreateCommand, CreateCommandOption, GuildId, Permissions,
};
use serenity::client::Context;
use serenity::http::Http;

use crate::app::App;
use crate::logger::root;

pub type BoxFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
pub type Run = fn(Context, Arc<App>, CommandInteraction) -> BoxFuture;
pub type Autocomplete = fn(Context, Arc<App>, CommandInteraction) -> BoxFuture;

pub struct Command {
    pub name: &'static str,
    pub description: &'static str,
    pub owner_only: bool,
    pub member_permissions: Option<Permissions>,
    pub default_member_permissions: Option<Permissions>,
    pub dm_permission: Option<bool>,
    pub subcommands: Vec<Command>,
    pub options: Vec<CreateCommandOption>,
    pub run: Option<Run>,
    pub autocomplete: Option<Autocomplete>,
}

impl Command {
    pub fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            owner_only: false,
            member_permissions: None,
            default_member_permissions: None,
            dm_permission: None,
            subcommands: Vec::new(),
            options: Vec::new(),
            run: None,
            autocomplete: None,
        }
    }

    pub fn run(mut self, run: Run) -> Self {
        self.run = Some(run);
        self
    }

    pub fn options(mut self, options: Vec<CreateCommandOption>) -> Self {
        self.options = options;
        self
    }

    pub fn autocomplete(mut self, autocomplete: Autocomplete) -> Self {
        self.autocomplete = Some(autocomplete);
        self
    }

    pub fn owner_only(mut self) -> Self {
        self.owner_only = true;
        self
    }

    pub fn member_permissions(mut self, permissions: Permissions) -> Self {
        self.member_permissions = Some(permissions);
        self
    }

    pub fn dm_permission(mut self, allowed: bool) -> Self {
        self.dm_permission = Some(allowed);
        self
    }

    pub fn subcommands(mut self, subcommands: Vec<Command>) -> Self {
        self.subcommands = subcommands;
        self
    }

    /// The TypeScript loader's checks, minus the ones the type system already enforces.
    fn validate(&self, child: bool) -> Result<()> {
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 32
            && self.name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            });
        if !name_ok {
            bail!("Invalid command name: {:?}", self.name);
        }
        let description = self.description.trim();
        if description.is_empty() || description.chars().count() > 100 {
            bail!("Invalid description for command {}", self.name);
        }

        if self.subcommands.is_empty() {
            if self.run.is_none() {
                bail!("Missing command handler for {}", self.name);
            }
            return Ok(());
        }

        if child || self.run.is_some() || !self.options.is_empty() {
            bail!("Invalid command container: {}", self.name);
        }
        if self.subcommands.len() > 25 {
            bail!("Too many subcommands in {}", self.name);
        }
        let mut names = std::collections::HashSet::new();
        for subcommand in &self.subcommands {
            subcommand.validate(true)?;
            if !names.insert(subcommand.name) {
                bail!("Duplicate subcommand name: {}", subcommand.name);
            }
        }
        Ok(())
    }

    fn to_create_command(&self) -> CreateCommand {
        let mut command = CreateCommand::new(self.name).description(self.description);
        if let Some(permissions) = self.default_member_permissions {
            command = command.default_member_permissions(permissions);
        }
        if let Some(allowed) = self.dm_permission {
            command = command.dm_permission(allowed);
        }
        for option in &self.options {
            command = command.add_option(option.clone());
        }
        for subcommand in &self.subcommands {
            let mut option = CreateCommandOption::new(
                CommandOptionType::SubCommand,
                subcommand.name,
                subcommand.description,
            );
            for child in &subcommand.options {
                option = option.add_sub_option(child.clone());
            }
            command = command.add_option(option);
        }
        command
    }
}

pub struct Commands {
    roots: Vec<Command>,
    index: HashMap<&'static str, usize>,
}

impl Commands {
    pub fn new(roots: Vec<Command>) -> Result<Self> {
        let mut index = HashMap::new();
        for (position, command) in roots.iter().enumerate() {
            command.validate(false)?;
            if index.insert(command.name, position).is_some() {
                bail!("Duplicate command name: {}", command.name);
            }
        }
        Ok(Self { roots, index })
    }

    pub fn get(&self, name: &str) -> Option<&Command> {
        self.index.get(name).map(|position| &self.roots[*position])
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn len(&self) -> usize {
        self.roots.len()
    }
}

/// Overwrites the registered commands. An empty registry skips registration so a partially
/// ported build cannot wipe the commands of a running bot.
pub async fn register(app: &App, http: &Http) -> Result<usize> {
    let log = root().scope("handlers/commands");
    if app.commands.is_empty() {
        log.warn("No commands loaded; skipping registration to keep existing commands");
        return Ok(0);
    }

    let commands: Vec<CreateCommand> = app
        .commands
        .roots
        .iter()
        .map(Command::to_create_command)
        .collect();

    let count = match &app.config.guild_id {
        Some(guild_id) => {
            let guild_id: u64 = guild_id
                .parse()
                .with_context(|| format!("GUILD_ID must be a snowflake, got {guild_id:?}"))?;
            let registered = GuildId::new(guild_id)
                .set_commands(http, commands)
                .await?
                .len();
            log.info(format!("Registered {registered} guild commands"));
            registered
        }
        None => {
            let registered = DiscordCommand::set_global_commands(http, commands)
                .await?
                .len();
            log.info(format!("Registered {registered} global commands"));
            registered
        }
    };
    Ok(count)
}

/// Options of the selected leaf subcommand (or of the command itself).
pub fn leaf_options(interaction: &CommandInteraction) -> &[CommandDataOption] {
    if let Some(CommandDataOption {
        value: CommandDataOptionValue::SubCommand(options),
        ..
    }) = interaction.data.options.first()
    {
        return options;
    }
    &interaction.data.options
}

fn find_option<'a>(
    interaction: &'a CommandInteraction,
    name: &str,
) -> Option<&'a CommandDataOption> {
    leaf_options(interaction)
        .iter()
        .find(|option| option.name == name)
}

pub fn option_string<'a>(interaction: &'a CommandInteraction, name: &str) -> Option<&'a str> {
    match &find_option(interaction, name)?.value {
        CommandDataOptionValue::String(value) => Some(value),
        _ => None,
    }
}

pub fn option_bool(interaction: &CommandInteraction, name: &str) -> Option<bool> {
    match find_option(interaction, name)?.value {
        CommandDataOptionValue::Boolean(value) => Some(value),
        _ => None,
    }
}

pub fn option_channel(
    interaction: &CommandInteraction,
    name: &str,
) -> Option<serenity::all::ChannelId> {
    match find_option(interaction, name)?.value {
        CommandDataOptionValue::Channel(channel) => Some(channel),
        _ => None,
    }
}

/// Resolved attachment for an attachment option.
pub fn option_attachment<'a>(
    interaction: &'a CommandInteraction,
    name: &str,
) -> Option<&'a serenity::all::Attachment> {
    let id = match &find_option(interaction, name)?.value {
        CommandDataOptionValue::Attachment(id) => *id,
        _ => return None,
    };
    interaction.data.resolved.attachments.get(&id)
}

pub fn option_user(interaction: &CommandInteraction, name: &str) -> Option<serenity::all::UserId> {
    match find_option(interaction, name)?.value {
        CommandDataOptionValue::User(user) => Some(user),
        _ => None,
    }
}

pub fn option_role(interaction: &CommandInteraction, name: &str) -> Option<serenity::all::RoleId> {
    match find_option(interaction, name)?.value {
        CommandDataOptionValue::Role(role) => Some(role),
        _ => None,
    }
}

/// Value of the option the user is currently typing in an autocomplete interaction.
pub fn focused_value(interaction: &CommandInteraction) -> Option<&str> {
    leaf_options(interaction)
        .iter()
        .find_map(|option| match &option.value {
            CommandDataOptionValue::Autocomplete { value, .. } => Some(value.as_str()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(name: &'static str) -> Command {
        Command::new(name, "description").run(|_, _, _| Box::pin(async { Ok(()) }))
    }

    #[test]
    fn subcommand_options_are_registered() {
        let registry = Commands::new(vec![Command::new("nick", "Change nicknames").subcommands(
            vec![
                Command::new("cringe_user", "rename a user")
                    .options(vec![
                        CreateCommandOption::new(CommandOptionType::User, "target", "the user")
                            .required(true),
                    ])
                    .run(|_, _, _| Box::pin(async { Ok(()) })),
            ],
        )])
        .expect("valid registry");
        let json = serde_json::to_value(registry.roots[0].to_create_command())
            .expect("serializable command");
        let options = json["options"].as_array().expect("options array");
        assert_eq!(options[0]["name"], "cringe_user");
        let nested = options[0]["options"].as_array().expect("nested options");
        assert_eq!(nested[0]["name"], "target");
        assert_eq!(nested[0]["type"], 6);
        assert_eq!(nested[0]["required"], true);
    }

    #[test]
    fn leaves_may_carry_options() {
        let with_options = leaf("track").options(vec![
            CreateCommandOption::new(CommandOptionType::String, "url", "YouTube video URL")
                .required(true),
        ]);
        assert!(Commands::new(vec![with_options]).is_ok());
    }

    #[test]
    fn accepts_containers_and_leaves() {
        let commands = Commands::new(vec![
            leaf("level"),
            Command::new("nick", "Change nicknames").subcommands(vec![leaf("self"), leaf("all")]),
        ])
        .expect("valid registry");
        assert_eq!(commands.len(), 2);
        assert!(commands.get("level").is_some());
        assert!(commands.get("missing").is_none());
    }

    #[test]
    fn rejects_invalid_metadata() {
        for (label, command) in [
            ("no handler", Command::new("level", "description")),
            (
                "bad name",
                Command::new("Level!", "description").run(|_, _, _| Box::pin(async { Ok(()) })),
            ),
            (
                "long description",
                Command::new("level", Box::leak("x".repeat(101).into_boxed_str()))
                    .run(|_, _, _| Box::pin(async { Ok(()) })),
            ),
            (
                "empty container",
                Command::new("nick", "Change nicknames").subcommands(vec![]),
            ),
            (
                "nested container",
                Command::new("nick", "Change nicknames").subcommands(vec![
                    Command::new("self", "self").subcommands(vec![leaf("x")]),
                ]),
            ),
            (
                "duplicate subcommand",
                Command::new("nick", "Change nicknames")
                    .subcommands(vec![leaf("self"), leaf("self")]),
            ),
        ] {
            assert!(
                Commands::new(vec![command]).is_err(),
                "accepted invalid command: {label}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_roots() {
        assert!(Commands::new(vec![leaf("level"), leaf("level")]).is_err());
    }
}
