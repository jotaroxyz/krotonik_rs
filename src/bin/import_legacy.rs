//! Imports the pre-MariaDB JSON datasets (`data/legacy/*.json`) into the relational schema.
//!
//! The TypeScript bot migrated these files into MariaDB in 2.0. This importer keeps the
//! legacy data usable for fresh deployments:
//!
//! ```sh
//! cargo run --bin import-legacy -- data/legacy
//! ```
//!
//! Existing datasets are replaced. Run only against an intentionally empty or disposable
//! database, and stop the bot first.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use indexmap::IndexMap;
use krotonik::logger::{Logger, root};
use krotonik::storage::{
    self, Key, LevelSystemData, LevelTotals, ReactionRoleEntry, ReactionRoleMessage, Value,
    parse_database_url,
};
use serde_json::Map;
use serde_json::Value as Json;

#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::dotenv().ok();
    let log = root().scope("import-legacy");

    let mut args = std::env::args().skip(1);
    let directory = match (args.next(), args.next()) {
        (None, _) => PathBuf::from("data/legacy"),
        (Some(flag), None) if flag == "--help" || flag == "-h" => {
            println!("usage: import-legacy [directory]  (default: data/legacy)");
            return ExitCode::SUCCESS;
        }
        (Some(directory), None) => PathBuf::from(directory),
        _ => {
            log.error("usage: import-legacy [directory]");
            return ExitCode::FAILURE;
        }
    };

    match run(&directory, &log).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log.error(error);
            ExitCode::FAILURE
        }
    }
}

async fn run(directory: &Path, log: &Logger) -> Result<(), String> {
    // only DATABASE_URL is needed; importing into a fresh database must not require a
    // configured Discord application.
    let database_url =
        std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set".to_string())?;
    let spec = parse_database_url(&database_url).map_err(|error| error.to_string())?;
    storage::init(&spec)
        .await
        .map_err(|error| error.to_string())?;

    let result = import(directory, log).await;
    storage::close().await;
    result
}

async fn import(directory: &Path, log: &Logger) -> Result<(), String> {
    let datasets = [
        (
            Key::Channels,
            Value::Map(map_of(&load(directory, "channels")?)?),
        ),
        (Key::Roles, Value::Map(map_of(&load(directory, "roles")?)?)),
        (
            Key::Google,
            Value::Map(map_of(&load(directory, "google")?)?),
        ),
        (
            Key::LevelSystem,
            Value::Level(level_of(&load(directory, "level_system")?)?),
        ),
        (
            Key::ReactionRoles,
            Value::ReactionRoles(reaction_roles_of(&load(directory, "reaction_roles")?)?),
        ),
    ];
    for (key, value) in datasets {
        let stored = storage::set(key, value)
            .await
            .map_err(|error| error.to_string())?;
        if !stored {
            return Err(format!("{key}: rejected by validation"));
        }
        log.info(format!("imported {key}"));
    }
    Ok(())
}

fn load(directory: &Path, name: &str) -> Result<Json, String> {
    let path = directory.join(format!("{name}.json"));
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn object(value: &Json) -> Result<&Map<String, Json>, String> {
    value
        .as_object()
        .ok_or_else(|| "expected a JSON object".to_string())
}

fn field<'a>(object: &'a Map<String, Json>, name: &str) -> Result<&'a Json, String> {
    object.get(name).ok_or_else(|| format!("missing {name}"))
}

fn text(value: &Json) -> Result<String, String> {
    value
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| "expected a JSON string".to_string())
}

fn integer(value: &Json) -> Result<i64, String> {
    value
        .as_i64()
        .ok_or_else(|| "expected a JSON integer".to_string())
}

fn optional_text(object: &Map<String, Json>, name: &str) -> Result<Option<String>, String> {
    match object.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => text(value).map(Some),
    }
}

fn optional_bool(object: &Map<String, Json>, name: &str) -> Result<Option<bool>, String> {
    match object.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{name} must be a boolean")),
    }
}

/// Pre-MariaDB totals used `voiceMs`; the runtime floors it to whole minutes.
fn voice_minutes(totals: &Map<String, Json>) -> Result<String, String> {
    if totals.contains_key("voiceMinutes") {
        return text(field(totals, "voiceMinutes")?);
    }
    let milliseconds: u64 = text(field(totals, "voiceMs")?)?
        .parse()
        .map_err(|_| "voiceMs must be a decimal string".to_string())?;
    Ok((milliseconds / 60_000).to_string())
}

fn map_of(value: &Json) -> Result<IndexMap<String, String>, String> {
    object(value)?
        .iter()
        .map(|(name, value)| Ok((name.clone(), text(value)?)))
        .collect()
}

fn level_of(value: &Json) -> Result<LevelSystemData, String> {
    let data = object(value)?;
    let mut totals = BTreeMap::new();
    for (user_id, totals_json) in data
        .get("totals")
        .and_then(Json::as_object)
        .ok_or_else(|| "expected a totals object".to_string())?
    {
        let totals_json = object(totals_json)?;
        totals.insert(
            user_id.clone(),
            LevelTotals {
                xp: text(field(totals_json, "xp")?)?,
                voice_minutes: voice_minutes(totals_json)?,
            },
        );
    }
    Ok(LevelSystemData {
        guild_id: text(field(data, "guildId")?)?,
        channel_id: text(field(data, "channelId")?)?,
        message_id: optional_text(data, "messageId")?,
        creation_pending: data
            .get("creationPending")
            .and_then(Json::as_bool)
            .unwrap_or(false),
        totals,
    })
}

fn reaction_roles_of(value: &Json) -> Result<Vec<ReactionRoleMessage>, String> {
    let messages = value
        .as_array()
        .ok_or_else(|| "expected a JSON array".to_string())?;
    messages
        .iter()
        .map(|message| {
            let message = object(message)?;
            let entries = message
                .get("entries")
                .and_then(Json::as_array)
                .ok_or_else(|| "expected an entries array".to_string())?
                .iter()
                .map(|entry| {
                    let entry = object(entry)?;
                    Ok(ReactionRoleEntry {
                        emoji: text(field(entry, "emoji")?)?,
                        role_id: text(field(entry, "roleId")?)?,
                        emoji_id: optional_text(entry, "emojiId")?,
                        emoji_name: optional_text(entry, "emojiName")?,
                        emoji_animated: optional_bool(entry, "emojiAnimated")?,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(ReactionRoleMessage {
                id: text(field(message, "id")?)?,
                message_id: text(field(message, "messageId")?)?,
                channel_id: text(field(message, "channelId")?)?,
                guild_id: text(field(message, "guildId")?)?,
                title: text(field(message, "title")?)?,
                entries,
                created_at: integer(field(message, "createdAt")?)?,
                updated_at: integer(field(message, "updatedAt")?)?,
                created_by: text(field(message, "createdBy")?)?,
            })
        })
        .collect()
}
