//! `/nick` nickname commands.
//!
//! Port of `src/commands/cringe_nicknamer.ts`: the same word pools and patterns, the same
//! skip rules (bot itself, guild owner, role at or above the bot's highest) and the 750 ms
//! pause between renames. The original word list contained a slur; it is intentionally omitted
//! here, which only changes which junk word can appear in a generated nickname.

use serenity::all::{CommandOptionType, CreateCommandOption, Permissions};

use super::Command;

mod generate;
mod rename;
mod words;

use rename::{rename_all, rename_self, rename_user};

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
