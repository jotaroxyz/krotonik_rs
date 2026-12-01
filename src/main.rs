use std::process::ExitCode;
use std::sync::Arc;

use krotonik::app::App;
use krotonik::commands::{self, Commands};
use krotonik::modules::discord_log::LoggerModule;
use krotonik::modules::google::{Google, GoogleModule};
use krotonik::modules::level_system::{LevelModule, LevelSystem};
use krotonik::modules::music::MusicModule;
use krotonik::modules::reaction_roles::{ReactionRolesHandler, ReactionRolesModule};
use krotonik::modules::{self, BotContext, Modules};
use krotonik::{client, config, logger, storage};
use songbird::Songbird;

/// Starts the gateway, runs the module lifecycle and shuts down on a signal, storage failure
/// or gateway exit.
#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::dotenv().ok();
    let log = logger::root().scope("app");

    let config = match config::load() {
        Ok(config) => config,
        Err(error) => {
            log.error(error);
            return ExitCode::FAILURE;
        }
    };
    logger::set_root_level(config.log_level);
    log.info(format!(
        "Configuration loaded (guild {}, owner {}, log level {})",
        config.guild_id.as_deref().unwrap_or("global"),
        config.owner_id.as_deref().unwrap_or("unset"),
        log.level().label(),
    ));
    log.quiet_scope("app")
        .debug("Startup debug logging enabled");

    let spec = match storage::parse_database_url(&config.database_url) {
        Ok(spec) => spec,
        Err(error) => {
            log.error(error);
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = install_tls_provider() {
        log.error(error);
        return ExitCode::FAILURE;
    }
    let google = Arc::new(Google::new(
        config.google_client_id.clone(),
        config.google_client_secret.clone(),
        config.google_refresh_token.clone(),
    ));
    let level = Arc::new(LevelSystem::new(config.guild_id.clone()));
    let reaction_roles = Arc::new(ReactionRolesHandler::new());
    let songbird = Songbird::serenity();
    let modules = match Modules::new(vec![
        Arc::new(modules::storage::Storage::new(spec)),
        Arc::new(GoogleModule {
            service: google.clone(),
        }),
        Arc::new(LoggerModule),
        Arc::new(LevelModule {
            service: level.clone(),
        }),
        Arc::new(ReactionRolesModule {
            handler: reaction_roles.clone(),
        }),
        Arc::new(MusicModule::new(songbird.clone())),
    ]) {
        Ok(modules) => modules,
        Err(error) => {
            log.error_with("Failed to build the module registry", &error);
            return ExitCode::FAILURE;
        }
    };
    let commands = match Commands::new(vec![
        commands::add::command(),
        commands::add::funny_image(),
        commands::level::command(),
        commands::music::command(),
        commands::nicknames::command(),
        commands::reaction_roles::command(),
    ]) {
        Ok(commands) => commands,
        Err(error) => {
            log.error_with("Invalid command registry", &error);
            return ExitCode::FAILURE;
        }
    };
    let app = Arc::new(App::new(config, Arc::new(modules), commands));

    // a latched storage failure requests shutdown through the same path as a signal.
    let (failure_tx, mut failure_rx) = tokio::sync::mpsc::channel::<()>(1);
    let callback = {
        let failure_tx = failure_tx.clone();
        Arc::new(move || {
            let _ = failure_tx.try_send(());
        })
    };
    storage::on_storage_failure(callback).await;

    let (mut client, ready) = match client::build(app.clone(), songbird).await {
        Ok(built) => built,
        Err(error) => {
            log.error_with("Failed to build the Discord client", &error);
            return ExitCode::FAILURE;
        }
    };
    let shard_manager = client.shard_manager.clone();
    let bot = BotContext::new(app.clone(), client.http.clone(), client.cache.clone());

    if let Err(error) = app.modules.initialize(&bot, false).await {
        log.error_with("Failed to initialize modules", &error);
        app.modules.shutdown(&bot).await;
        return ExitCode::FAILURE;
    }

    let mut gateway = tokio::spawn(async move { client.start().await });

    tokio::select! {
        result = &mut gateway => {
            explain_gateway_failure(&log, &result);
            app.modules.shutdown(&bot).await;
            return ExitCode::FAILURE;
        }
        signal = ready => match signal {
            Ok(Ok(())) => log.info("Startup complete"),
            Ok(Err(error)) => {
                log.error(error);
                app.modules.shutdown(&bot).await;
                shard_manager.shutdown_all().await;
                return ExitCode::FAILURE;
            }
            Err(_) => {
                log.error("Ready signal dropped");
                app.modules.shutdown(&bot).await;
                shard_manager.shutdown_all().await;
                return ExitCode::FAILURE;
            }
        },
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => log.info("Shutting down..."),
        Some(()) = failure_rx.recv() => log.error("Shutting down after a storage failure"),
        result = &mut gateway => explain_gateway_failure(&log, &result),
    }

    app.modules.shutdown(&bot).await;
    shard_manager.shutdown_all().await;
    ExitCode::SUCCESS
}

fn install_tls_provider() -> Result<(), &'static str> {
    // Both Ring and AWS-LC are compiled in, so Rustls cannot infer a process default.
    // Choose Ring explicitly for clients that rely on the process default.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| "Failed to install Ring TLS provider: a process provider is already installed")
}

/// Turns the common gateway refusals into the configuration step that fixes them.
fn explain_gateway_failure(
    log: &logger::Logger,
    result: &Result<Result<(), serenity::Error>, tokio::task::JoinError>,
) {
    match result {
        Ok(Err(serenity::Error::Gateway(
            serenity::gateway::GatewayError::DisallowedGatewayIntents,
        ))) => {
            log.error(
                "Discord rejected the requested intents: enable Server Members, Presence and Message Content in the developer portal for this application",
            );
        }
        Ok(Err(error)) => log.error_with("Gateway exited", error),
        Ok(Ok(())) => log.error("Gateway stopped unexpectedly"),
        Err(error) => log.error_with("Gateway task failed", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_provider_supports_google_and_voice() {
        install_tls_provider().unwrap();
        let _google = Google::new("id".into(), "secret".into(), "token".into());
        let _voice_tls = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
    }
}
