use std::process::ExitCode;

use krotonik::config;
use krotonik::logger::root;
use krotonik::storage::{self, Key, parse_database_url};

/// Phase 1 entry point: configuration and MariaDB connectivity.
/// The Discord client, modules and commands are ported next.
#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::dotenv().ok();
    let log = root().scope("app");

    let config = match config::load() {
        Ok(config) => config,
        Err(error) => {
            log.error(error);
            return ExitCode::FAILURE;
        }
    };
    log.info(format!(
        "Configuration loaded (guild {}, owner {})",
        config.guild_id.as_deref().unwrap_or("global"),
        config.owner_id.as_deref().unwrap_or("unset"),
    ));

    let spec = match parse_database_url(&config.database_url) {
        Ok(spec) => spec,
        Err(error) => {
            log.error(error);
            return ExitCode::FAILURE;
        }
    };

    if let Err(error) = storage::init(&spec).await {
        log.error(error);
        return ExitCode::FAILURE;
    }

    match storage::get(Key::Channels).await {
        Ok(Some(value)) => log.info(format!("Storage read ok: channels = {value:?}")),
        Ok(None) => log.info("Storage read ok: no channels dataset yet"),
        Err(error) => {
            log.error(error);
            storage::close().await;
            return ExitCode::FAILURE;
        }
    }

    storage::close().await;
    ExitCode::SUCCESS
}
