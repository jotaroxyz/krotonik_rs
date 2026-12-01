//! `/music`: queue management and playback controls.

use std::sync::Arc;

use anyhow::Result;
use serenity::all::{CommandInteraction, CommandOptionType, CreateCommandOption};
use serenity::client::Context;

use super::{Command, option_integer, option_string};
use crate::app::App;
use crate::discord;
use crate::logger::root;
use crate::modules::music::MusicService;

const UNAVAILABLE: &str = "Music is not configured in this server.";
const NOT_IN_VOICE: &str = "You must be connected to the music voice channel to control playback.";

pub fn command() -> Command {
    Command::new("music", "Play YouTube music in the voice channel")
        .dm_permission(false)
        .subcommands(vec![
            Command::new("play", "Add a YouTube track to the queue")
                .options(vec![
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "url",
                        "YouTube video link",
                    )
                    .required(true),
                ])
                .run(|ctx, app, interaction| Box::pin(play(ctx, app, interaction))),
            Command::new("resume", "Resume the current track")
                .run(|ctx, app, interaction| Box::pin(resume(ctx, app, interaction))),
            Command::new("pause", "Pause the current track")
                .run(|ctx, app, interaction| Box::pin(pause(ctx, app, interaction))),
            Command::new("skip", "Skip the current track")
                .run(|ctx, app, interaction| Box::pin(skip(ctx, app, interaction))),
            Command::new("remove", "Remove a track from the queue")
                .options(vec![
                    CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "id",
                        "queue id shown in the dashboard",
                    )
                    .required(true)
                    .min_int_value(1),
                ])
                .run(|ctx, app, interaction| Box::pin(remove(ctx, app, interaction))),
        ])
}

/// The music service, after checking that the caller is allowed to control playback.
async fn allowed(
    ctx: &Context,
    app: &App,
    interaction: &CommandInteraction,
) -> Option<Arc<MusicService>> {
    let Some(music) = app.service::<MusicService>().await else {
        discord::reply_ephemeral(ctx, interaction, UNAVAILABLE).await;
        return None;
    };
    if !music.in_voice(&ctx.cache, interaction.user.id) {
        discord::reply_ephemeral(ctx, interaction, NOT_IN_VOICE).await;
        return None;
    }
    Some(music)
}

async fn play(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    let Some(url) = option_string(&interaction, "url") else {
        return Ok(());
    };
    // yt-dlp resolution takes seconds; defer before awaiting it.
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = match music.add(url).await {
        Ok(added) => format!("Added **#{}** — {}", added.id, added.title),
        Err(error) => {
            root()
                .scope("music")
                .warn_with("Could not add a track", &error);
            format!("Could not add that track: {error}")
        }
    };
    discord::edit_response(&ctx, &interaction, &content).await;
    Ok(())
}

async fn resume(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    // the actor may be busy; acknowledge before waiting for it
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = if music.resume().await {
        "Resumed."
    } else {
        "Nothing is playing."
    };
    discord::edit_response(&ctx, &interaction, content).await;
    Ok(())
}

async fn pause(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    // the actor may be busy; acknowledge before waiting for it
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = if music.pause().await {
        "Paused."
    } else {
        "Nothing is playing."
    };
    discord::edit_response(&ctx, &interaction, content).await;
    Ok(())
}

async fn skip(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    // the actor may be busy; acknowledge before waiting for it
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = if music.skip().await {
        "Skipped."
    } else {
        "Nothing is playing."
    };
    discord::edit_response(&ctx, &interaction, content).await;
    Ok(())
}

async fn remove(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    let Some(id) = option_integer(&interaction, "id").and_then(|id| u64::try_from(id).ok()) else {
        return Ok(());
    };
    // the actor may be busy; acknowledge before waiting for it
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = match music.remove(id).await {
        Some(title) => format!("Removed **#{id}** — {title}"),
        None => format!("**#{id}** is not in the queue."),
    };
    discord::edit_response(&ctx, &interaction, &content).await;
    Ok(())
}
