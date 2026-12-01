use std::sync::Arc;

use anyhow::Result;
use serenity::all::{
    ActivityData, Client, Context, CreateInteractionResponse, CreateInteractionResponseMessage,
    CreateMessage, EventHandler, GatewayIntents, Guild, Interaction, Member, Message, OnlineStatus,
    Reaction, Ready, UnavailableGuild, VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tokio::sync::oneshot;

use crate::app::App;
use crate::commands::{self, dispatch};
use crate::config::{ActivityType, Status};
use crate::logger::root;
use crate::modules::BotContext;
use crate::storage::{self, Key};

/// Privileged intents (`GUILD_MEMBERS`, `MESSAGE_CONTENT`) must be enabled in the Discord
/// developer portal. `GUILD_PRESENCES` is not requested: the TypeScript bot requested it but
/// never read presence events.
fn intents() -> GatewayIntents {
    GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::GUILD_MEMBERS
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::GUILD_MESSAGE_REACTIONS
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::DIRECT_MESSAGE_REACTIONS
}

fn activity(app: &App) -> ActivityData {
    let name = app.config.activity.as_str();
    match app.config.activity_type {
        ActivityType::Playing => ActivityData::playing(name),
        ActivityType::Watching => ActivityData::watching(name),
        ActivityType::Listening => ActivityData::listening(name),
        ActivityType::Competing => ActivityData::competing(name),
        ActivityType::Streaming => ActivityData::playing(name),
    }
}

fn status(app: &App) -> OnlineStatus {
    match app.config.status {
        Status::Online => OnlineStatus::Online,
        Status::Idle => OnlineStatus::Idle,
        Status::Dnd => OnlineStatus::DoNotDisturb,
        Status::Invisible => OnlineStatus::Invisible,
    }
}

pub struct Handler {
    app: Arc<App>,
    ready: std::sync::Mutex<Option<oneshot::Sender<Result<(), String>>>>,
}

impl Handler {
    pub fn new(app: Arc<App>, ready: oneshot::Sender<Result<(), String>>) -> Self {
        Self {
            app,
            ready: std::sync::Mutex::new(Some(ready)),
        }
    }

    fn signal_ready(&self, result: Result<(), String>) {
        if let Some(sender) = self
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = sender.send(result);
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let log = root().scope("clientReady");
        log.info(format!("Bot is ready! Logged in as {}", ready.user.tag()));
        log.info(format!("Serving {} guild(s)", ready.guilds.len()));

        crate::config::initialize_owner_info(&ctx.http).await;
        let refresh_http = ctx.http.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
                crate::config::initialize_owner_info(&refresh_http).await;
            }
        });

        let bot = BotContext::new(self.app.clone(), ctx.http.clone(), ctx.cache.clone());
        if let Err(error) = self.app.modules.initialize(&bot, true).await {
            log.error_with("Failed to initialize post-ready modules", &error);
            self.signal_ready(Err(error.to_string()));
            return;
        }
        match commands::register(&self.app, &ctx.http).await {
            Ok(_) => self.signal_ready(Ok(())),
            Err(error) => {
                log.error_with("Failed to register commands", &error);
                self.signal_ready(Err(error.to_string()));
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(command) => {
                // Commands run in their own task: Drive uploads and voice lookups must not
                // stall the gateway's event loop.
                let app = self.app.clone();
                tokio::spawn(async move { dispatch::handle(app, ctx, command).await });
            }
            Interaction::Autocomplete(command) => {
                let app = self.app.clone();
                tokio::spawn(async move { dispatch::handle_autocomplete(app, ctx, command).await });
            }
            Interaction::Component(component) => {
                if !crate::modules::music::is_music_component(&component.data.custom_id) {
                    root()
                        .scope("interactionCreate")
                        .debug(format!("Unhandled component: {}", component.data.custom_id));
                    return;
                }
                let app = self.app.clone();
                tokio::spawn(async move {
                    match app.service::<crate::modules::music::MusicService>().await {
                        Some(music) => {
                            if let Err(error) = music.handle_component(&ctx, &component).await {
                                root()
                                    .scope("music")
                                    .error_with("Music control failed", &error);
                            }
                        }
                        None => unconfigured(&ctx, &component).await,
                    }
                });
            }
            Interaction::Modal(modal) => {
                if !crate::modules::music::is_music_component(&modal.data.custom_id) {
                    root()
                        .scope("interactionCreate")
                        .debug(format!("Unhandled modal: {}", modal.data.custom_id));
                    return;
                }
                let app = self.app.clone();
                tokio::spawn(async move {
                    match app.service::<crate::modules::music::MusicService>().await {
                        Some(music) => {
                            if let Err(error) = music.handle_modal(&ctx, &modal).await {
                                root()
                                    .scope("music")
                                    .error_with("Music modal failed", &error);
                            }
                        }
                        None => {
                            let _ = modal
                                .create_response(
                                    &ctx.http,
                                    CreateInteractionResponse::Message(
                                        CreateInteractionResponseMessage::new()
                                            .content("Music is not configured in this server.")
                                            .ephemeral(true),
                                    ),
                                )
                                .await;
                        }
                    }
                });
            }
            Interaction::Ping(_) => {}
            _ => {}
        }
    }

    // Gateway handlers only enqueue work: awaiting a slow hook inline would stall every later
    // event on the shard (serenity dispatches events sequentially).
    async fn message(&self, _ctx: Context, message: Message) {
        let hooks = self.app.hooks().await;
        tokio::spawn(async move {
            for hook in hooks {
                hook.message(&message).await;
            }
        });
    }

    async fn voice_state_update(&self, _ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        let hooks = self.app.hooks().await;
        tokio::spawn(async move {
            for hook in hooks {
                hook.voice_state_update(old.as_ref(), &new).await;
            }
        });
    }

    async fn reaction_add(&self, _ctx: Context, add_reaction: Reaction) {
        let hooks = self.app.hooks().await;
        tokio::spawn(async move {
            for hook in hooks {
                hook.reaction_add(&add_reaction).await;
            }
        });
    }

    async fn reaction_remove(&self, _ctx: Context, removed_reaction: Reaction) {
        let hooks = self.app.hooks().await;
        tokio::spawn(async move {
            for hook in hooks {
                hook.reaction_remove(&removed_reaction).await;
            }
        });
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, is_new: Option<bool>) {
        let log = root().scope("guildCreate");
        // With no GUILD_ID configured the bot is meant to serve any guild it is invited to.
        // Unlike the TypeScript bot, it does not leave `unexpected` guilds in that mode.
        if let Some(expected) = &self.app.config.guild_id {
            if guild.id.to_string() != *expected {
                log.info(format!(
                    "Bot joined an unexpected guild: {} ({})",
                    guild.name, guild.id
                ));
                if let Err(error) = guild.leave(&ctx.http).await {
                    log.error_with("Failed to leave unexpected guild", &error);
                }
            }
        } else {
            log.info(format!(
                "Bot joined guild: {} ({}), new: {}",
                guild.name,
                guild.id,
                is_new.unwrap_or(false)
            ));
        }
    }

    async fn guild_delete(&self, _ctx: Context, incomplete: UnavailableGuild, full: Option<Guild>) {
        let name = full.map(|guild| guild.name).unwrap_or_default();
        root()
            .scope("guildDelete")
            .info(format!("Left guild: {name} ({})", incomplete.id));
    }

    async fn guild_member_addition(&self, ctx: Context, member: Member) {
        tokio::spawn(async move { welcome(&ctx, &member).await });
    }
}

/// Welcome message for a joining member; runs off the gateway task.
async fn welcome(ctx: &Context, member: &Member) {
    let log = root().scope("guildMemberAdd");
    let name = member
        .user
        .global_name
        .clone()
        .unwrap_or_else(|| member.user.name.clone());
    log.info(format!("New guild member: {name} ({})", member.user.id));

    let channels = match storage::map(Key::Channels).await {
        Ok(channels) => channels,
        Err(error) => {
            log.error_with("Failed to read channels for welcome message", error);
            return;
        }
    };
    let (Some(welcome), Some(verify)) = (channels.get("welcome"), channels.get("verify")) else {
        return;
    };
    let Ok(welcome) = welcome.parse::<u64>() else {
        return;
    };

    let content = format!(
        "Witom cie <@{}> bardzo serdecznie! Obczaj <#{}>",
        member.user.id, verify
    );
    if let Err(error) = serenity::model::id::ChannelId::new(welcome)
        .send_message(&ctx.http, CreateMessage::new().content(content))
        .await
    {
        log.error_with("Failed to send welcome message", &error);
    }
}

/// Builds the client with the required intents, presence, voice manager and handlers.
pub async fn build(
    app: Arc<App>,
    songbird: Arc<Songbird>,
) -> Result<(Client, oneshot::Receiver<Result<(), String>>)> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let client = Client::builder(&app.config.token, intents())
        .event_handler(Handler::new(app.clone(), ready_tx))
        .register_songbird_with(songbird)
        .activity(activity(&app))
        .status(status(&app))
        .await?;
    Ok((client, ready_rx))
}

/// Answers a music control that arrives while the module is not initialised.
async fn unconfigured(ctx: &Context, interaction: &serenity::all::ComponentInteraction) {
    let _ = interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("Music is not configured in this server.")
                    .ephemeral(true),
            ),
        )
        .await;
}
