use std::env;
use std::fmt;
use std::sync::{OnceLock, RwLock};

use crate::logger::{LogLevel, root};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Online,
    Idle,
    Dnd,
    Invisible,
}

impl Status {
    fn parse(value: &str) -> Self {
        match value {
            "idle" => Self::Idle,
            "dnd" => Self::Dnd,
            "invisible" => Self::Invisible,
            other => {
                if other != "online" {
                    // discord.js silently forwards unknown statuses until the API rejects them.
                    root().warn(format!("Unknown BOT_STATUS {other:?}; using online"));
                }
                Self::Online
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityType {
    Playing,
    Watching,
    Listening,
    Streaming,
    Competing,
}

impl ActivityType {
    fn parse(value: &str) -> Self {
        match value {
            "WATCHING" => Self::Watching,
            "LISTENING" => Self::Listening,
            "STREAMING" => Self::Streaming,
            "COMPETING" => Self::Competing,
            _ => Self::Playing,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub token: String,
    pub client_id: String,
    /// None registers application commands globally.
    pub guild_id: Option<String>,
    pub status: Status,
    pub activity: String,
    pub activity_type: ActivityType,
    pub log_level: LogLevel,
    pub owner_id: Option<String>,
    pub google_client_id: String,
    pub google_client_secret: String,
    pub google_refresh_token: String,
    pub database_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Missing(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(key) => write!(f, "Missing required environment variable: {key}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Empty is treated as missing, matching `validateConfig()` in the TypeScript bot.
fn required(key: &'static str) -> Result<String, ConfigError> {
    env::var(key)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or(ConfigError::Missing(key))
}

fn optional(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.is_empty())
}

/// Reads the process environment. `.env` must be loaded before this call.
pub fn load() -> Result<Config, ConfigError> {
    let log_level = optional("LOG_LEVEL")
        .as_deref()
        .and_then(LogLevel::parse)
        .unwrap_or(LogLevel::Info);

    Ok(Config {
        token: required("DISCORD_TOKEN")?,
        client_id: required("CLIENT_ID")?,
        guild_id: optional("GUILD_ID"),
        status: Status::parse(&optional("BOT_STATUS").unwrap_or_else(|| "online".into())),
        activity: optional("BOT_ACTIVITY").unwrap_or_else(|| "with Rust".into()),
        activity_type: ActivityType::parse(
            &optional("BOT_ACTIVITY_TYPE").unwrap_or_else(|| "PLAYING".into()),
        ),
        log_level,
        owner_id: optional("OWNER_ID"),
        google_client_id: required("GOOGLE_CLIENT_ID")?,
        google_client_secret: required("GOOGLE_CLIENT_SECRET")?,
        google_refresh_token: required("GOOGLE_REFRESH_TOKEN")?,
        database_url: required("DATABASE_URL")?,
    })
}

/// Display metadata for the owner, refreshed at runtime. `OWNER_ID` is identity only;
/// owner-only commands compare against the current guild owner.
#[derive(Clone, Debug, Default)]
pub struct OwnerInfo {
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
}

static OWNER: OnceLock<RwLock<OwnerInfo>> = OnceLock::new();

pub fn owner_info() -> OwnerInfo {
    OWNER
        .get_or_init(|| RwLock::new(OwnerInfo::default()))
        .read()
        .map(|info| info.clone())
        .unwrap_or_default()
}

pub fn owner_icon() -> Option<String> {
    owner_info().avatar_url
}

/// Fetches display metadata for `OWNER_ID`; embeds use it for the footer credit.
pub async fn initialize_owner_info(http: &serenity::http::Http) {
    let logger = root().scope("config");
    let Some(owner_id) = optional("OWNER_ID") else {
        logger.warn("No OWNER_ID set in environment variables");
        return;
    };
    let Ok(id) = owner_id.parse::<u64>() else {
        logger.warn("OWNER_ID is not a snowflake");
        return;
    };
    let user = match http.get_user(serenity::all::UserId::new(id)).await {
        Ok(user) => user,
        Err(error) => {
            logger.error_with("Failed to fetch owner info", &error);
            return;
        }
    };
    let mut nickname = user.display_name().to_string();
    if let Some(guild_id) = optional("GUILD_ID").and_then(|guild| guild.parse::<u64>().ok()) {
        let guild_id = serenity::all::GuildId::new(guild_id);
        match guild_id.member(http, serenity::all::UserId::new(id)).await {
            Ok(member) => {
                if let Some(nick) = member.nick {
                    nickname = nick;
                }
            }
            Err(error) => logger.warn_with("Could not resolve owner guild nickname", &error),
        }
    }
    let avatar_url = user
        .avatar_url()
        .unwrap_or_else(|| user.default_avatar_url());
    logger.info(format!("Owner info loaded: {nickname}, {avatar_url}"));
    set_owner_info(OwnerInfo {
        nickname: Some(nickname),
        avatar_url: Some(avatar_url),
    });
}

pub fn set_owner_info(next: OwnerInfo) {
    if let Ok(mut info) = OWNER
        .get_or_init(|| RwLock::new(OwnerInfo::default()))
        .write()
    {
        *info = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_falls_back_to_online() {
        assert_eq!(Status::parse("idle"), Status::Idle);
        assert_eq!(Status::parse("bogus"), Status::Online);
    }

    #[test]
    fn activity_type_falls_back_to_playing() {
        assert_eq!(ActivityType::parse("WATCHING"), ActivityType::Watching);
        assert_eq!(ActivityType::parse("bogus"), ActivityType::Playing);
    }
}
