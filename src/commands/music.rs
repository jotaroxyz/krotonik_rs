//! `/music`: queue management and playback controls.

use std::sync::Arc;

use anyhow::Result;
use serenity::all::{
    AutocompleteChoice, CommandInteraction, CommandOptionType, CreateAutocompleteResponse,
    CreateCommandOption, CreateInteractionResponse,
};
use serenity::client::Context;

use super::{Command, focused_value, option_string};
use crate::app::App;
use crate::discord;
use crate::logger::root;
use crate::modules::music::{MusicService, QueueSearch, Removal};

const UNAVAILABLE: &str = "Music is not configured in this server.";
const NOT_IN_VOICE: &str = "You must be connected to the music voice channel to control playback.";
const TRACK_VALUE_PREFIX: &str = "track:";
const EMPTY_QUEUE_VALUE: &str = "empty";

pub fn command() -> Command {
    Command::new("music", "Play music in the voice channel")
        .dm_permission(false)
        .subcommands(vec![
            Command::new("play", "Add a track to the queue")
                .options(vec![
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "url",
                        "Single YouTube, SoundCloud or Spotify track link",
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
                        CommandOptionType::String,
                        "id",
                        "Upcoming track or queue position",
                    )
                    .required(true)
                    .set_autocomplete(true),
                ])
                .autocomplete(|ctx, app, interaction| {
                    Box::pin(autocomplete_remove(ctx, app, interaction))
                })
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
    let content = match music.add(url, interaction.id).await {
        Ok(title) => format!("Added — {title}"),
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

fn queue_autocomplete(search: Option<QueueSearch>) -> CreateInteractionResponse {
    let choices = match search {
        Some(QueueSearch::Empty) => {
            vec![AutocompleteChoice::new("Queue is empty", EMPTY_QUEUE_VALUE)]
        }
        Some(QueueSearch::Matches(matches)) => matches
            .into_iter()
            .map(|track| {
                let label: String = format!("#{} {}", track.position, track.title)
                    .chars()
                    .scan(100usize, |remaining, character| {
                        *remaining = remaining.checked_sub(character.len_utf16())?;
                        Some(character)
                    })
                    .collect();
                AutocompleteChoice::new(label, format!("{TRACK_VALUE_PREFIX}{}", track.id))
            })
            .collect(),
        None => Vec::new(),
    };
    CreateInteractionResponse::Autocomplete(CreateAutocompleteResponse::new().set_choices(choices))
}

async fn autocomplete_remove(
    ctx: Context,
    app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    let search = if let Some(query) = focused_value(&interaction)
        && let Some(music) = app.service::<MusicService>().await
        && interaction.guild_id == Some(music.guild_id())
        && music.in_voice(&ctx.cache, interaction.user.id)
    {
        music
            .search_queue(query)
            .await
            .filter(|_| music.in_voice(&ctx.cache, interaction.user.id))
    } else {
        None
    };
    let _ = interaction
        .create_response(&ctx.http, queue_autocomplete(search))
        .await;
    Ok(())
}

fn parse_removal(value: &str) -> Option<Removal> {
    if let Some(id) = value.strip_prefix(TRACK_VALUE_PREFIX) {
        let id: u64 = id.parse().ok()?;
        (id > 0).then_some(Removal::TrackId(id))
    } else {
        let position: i64 = value.parse().ok()?;
        (position > 0).then_some(Removal::Position(position))
    }
}

async fn remove(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let Some(music) = allowed(&ctx, &app, &interaction).await else {
        return Ok(());
    };
    if interaction.guild_id != Some(music.guild_id()) {
        discord::reply_ephemeral(&ctx, &interaction, UNAVAILABLE).await;
        return Ok(());
    }
    let value = option_string(&interaction, "id");
    if value == Some(EMPTY_QUEUE_VALUE) {
        discord::reply_ephemeral(&ctx, &interaction, "No track selected.").await;
        return Ok(());
    }
    let Some(removal) = value.and_then(parse_removal) else {
        discord::reply_ephemeral(
            &ctx,
            &interaction,
            "Invalid queue position or track selection.",
        )
        .await;
        return Ok(());
    };
    // the actor may be busy; acknowledge before waiting for it
    discord::defer_ephemeral(&ctx, &interaction).await;
    let content = match (removal, music.remove(removal).await) {
        (Removal::Position(position), Some(title)) => format!("Removed **#{position}** — {title}"),
        (Removal::Position(position), None) => {
            format!("No upcoming track at queue position {position}.")
        }
        (Removal::TrackId(_), Some(title)) => format!("Removed — {title}"),
        (Removal::TrackId(_), None) => "That track is no longer in the queue.".to_string(),
    };
    discord::edit_response(&ctx, &interaction, &content).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::modules::music::QueueMatch;

    #[test]
    fn registers_required_string_autocomplete_only_for_remove() {
        let music = command();
        let registered = serde_json::to_value(music.to_create_command()).unwrap();
        let remove = registered["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["name"] == "remove")
            .unwrap();
        let [id] = remove["options"].as_array().unwrap().as_slice() else {
            panic!("expected one remove option");
        };
        assert_eq!(id["name"], "id");
        assert_eq!(id["type"], 3);
        assert_eq!(id["required"], true);
        assert_eq!(id["autocomplete"], true);
        for leaf in music.subcommands {
            assert_eq!(leaf.autocomplete.is_some(), leaf.name == "remove");
        }
    }

    #[test]
    fn autocomplete_bounds_utf16_labels_and_returns_stable_ids() {
        let response = queue_autocomplete(Some(QueueSearch::Matches(vec![QueueMatch {
            position: 2,
            id: u64::MAX,
            title: "🎵".repeat(60),
        }])));
        let wire = serde_json::to_value(response).unwrap();
        let choice = &wire["data"]["choices"][0];
        assert_eq!(choice["name"], format!("#2 {}", "🎵".repeat(48)));
        assert!(matches!(
            parse_removal(choice["value"].as_str().unwrap()),
            Some(Removal::TrackId(u64::MAX))
        ));
        assert!(matches!(parse_removal("26"), Some(Removal::Position(26))));
        assert!(parse_removal("0").is_none());
        assert!(parse_removal("track:0").is_none());
    }

    #[test]
    fn shows_empty_sentinel_only_for_an_empty_queue() {
        let empty = serde_json::to_value(queue_autocomplete(Some(QueueSearch::Empty))).unwrap();
        assert_eq!(empty["type"], 8);
        assert_eq!(
            empty["data"]["choices"],
            json!([{"name": "Queue is empty", "value": EMPTY_QUEUE_VALUE}])
        );
        for search in [None, Some(QueueSearch::Matches(Vec::new()))] {
            let response = serde_json::to_value(queue_autocomplete(search)).unwrap();
            assert_eq!(response, json!({"type": 8, "data": {"choices": []}}));
        }
    }
}
