//! `/rr` management command.
//!
//! Port of `src/commands/reaction_roles.ts`: a collector-driven wizard for creating
//! configurations, plus list/delete/add/remove with autocomplete. Component ids are session
//! scoped by the wizard, so stale buttons from earlier renders are ignored.

mod crud;
mod embed;
mod wizard;

use serenity::all::{ChannelType, CreateCommandOption, CreateInteractionResponse};

use super::{Autocomplete, Command, focused_value};
use crate::modules::reaction_roles::messages::guild_messages;
use crate::modules::reaction_roles::wizard::bounded_label;

use crud::{delete_execute, list_execute, mutate_role};
use wizard::create_execute;

const MAX_ENTRIES: usize = 20;

pub fn command() -> Command {
    Command::new("rr", "Manage reaction roles")
        .owner_only()
        .dm_permission(false)
        .subcommands(vec![create(), list(), delete(), add_role(), remove_role()])
}

fn create() -> Command {
    Command::new("create", "Create a new reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Channel,
                "channel",
                "Channel to send / find the message in",
            )
            .channel_types(vec![ChannelType::Text])
            .required(true),
        ])
        .run(|ctx, app, interaction| Box::pin(create_execute(ctx, app, interaction)))
}

fn list() -> Command {
    Command::new("list", "List all reaction role messages in this server")
        .owner_only()
        .run(|ctx, app, interaction| Box::pin(list_execute(ctx, app, interaction)))
}

fn delete() -> Command {
    Command::new("delete", "Delete a reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role to delete",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Boolean,
                "delete_message",
                "Also delete the Discord message (default: false)",
            ),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(delete_execute(ctx, app, interaction)))
}

fn add_role() -> Command {
    Command::new("add", "Add a role to an existing reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role message",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "emoji",
                "Emoji to react with (unicode or custom <:name:id>)",
            )
            .required(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Role,
                "role",
                "Role to assign",
            )
            .required(true),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(mutate_role(ctx, app, interaction, true)))
}

fn remove_role() -> Command {
    Command::new("remove", "Remove a role from a reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role message",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "emoji",
                "Emoji of the role to remove",
            )
            .required(true),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(mutate_role(ctx, app, interaction, false)))
}

const AUTOCOMPLETE: Autocomplete = |ctx, app, interaction| {
    Box::pin(async move {
        let Some(guild_id) = interaction.guild_id else {
            return Ok(());
        };
        let focused = focused_value(&interaction)
            .unwrap_or_default()
            .to_lowercase();
        let choices = guild_messages(&guild_id.to_string())
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|message| {
                message.title.to_lowercase().contains(&focused)
                    || message.id.to_lowercase().contains(&focused)
            })
            .filter(|message| !message.id.is_empty() && message.id.len() <= 100)
            .take(25)
            .map(|message| {
                serenity::all::AutocompleteChoice::new(
                    bounded_label(&format!("{} ({})", message.title, message.id), 100),
                    message.id,
                )
            })
            .collect();
        let _ = interaction
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Autocomplete(
                    serenity::all::CreateAutocompleteResponse::new().set_choices(choices),
                ),
            )
            .await;
        let _ = app;
        Ok(())
    })
};
