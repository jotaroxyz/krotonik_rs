//! Music player.
//!
//! The bot joins `channels.voice` at startup and stays there. A single actor task owns the
//! queue, one songbird track at a time and the dashboard message in `channels.music`, so no
//! state is shared behind locks. Commands and the dashboard controls talk to it over a channel.

mod dashboard;
mod player;
mod spotify;
mod ytdlp;

use std::collections::VecDeque;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use serenity::all::{
    ActionRowComponent, Channel, ChannelId, ChannelType, ComponentInteraction,
    ComponentInteractionDataKind, CreateActionRow, CreateAllowedMentions, CreateInputText,
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, CreateModal,
    EditInteractionResponse, EditMessage, GuildId, InputTextStyle, InteractionId, MessageId,
    ModalInteraction, ModalInteractionData, Permissions, UserId,
};
use serenity::async_trait;
use serenity::cache::Cache;
use serenity::client::Context;
use serenity::http::Http;
use songbird::events::{
    CoreEvent, Event, EventContext, EventHandler, TrackEvent, context_data::DisconnectReason,
};
use songbird::tracks::{PlayMode, Track as AudioTrack, TrackHandle, TrackResult, TrackState};
use songbird::{Call, ConnectionInfo, Songbird};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::time::error::Elapsed;

use self::dashboard::{QueueView, TrackView, View};
use self::ytdlp::TrackInfo;
use crate::discord;
use crate::logger::root;
use crate::modules::{BotContext, GatewayEvents, Module};
use crate::storage::{self, Key};

/// How often the dashboard progress is refreshed while a track plays.
const RENDER_INTERVAL: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_secs(1);
/// Minimum delay between voice rejoin attempts.
const RECONNECT_DELAY: Duration = Duration::from_secs(10);
/// Upper bound on a `TrackHandle` round trip through the mixer.
const TRACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// A playing track whose position stops moving for this long is restarted.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause/resume is reflected by `get_info` only after the mixer's next tick.
const SETTLE: Duration = Duration::from_secs(2);
const QUEUE_DISPLAY: usize = 25;
const QUEUE_SEARCH_LIMIT: usize = 25;
const QUEUE_SEARCH_TIMEOUT: Duration = Duration::from_millis(500);

/// Discord's "Unknown Message" error, raised when the dashboard was deleted.
fn unknown_message(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if response.error.code == 10008
    )
}

/// Whether a component or modal belongs to the music dashboard.
pub fn is_music_component(custom_id: &str) -> bool {
    custom_id.starts_with(dashboard::PREFIX)
}

pub struct MusicModule {
    songbird: Arc<Songbird>,
    service: Mutex<Option<Arc<MusicService>>>,
}

impl MusicModule {
    pub fn new(songbird: Arc<Songbird>) -> Self {
        Self {
            songbird,
            service: Mutex::new(None),
        }
    }
}

#[async_trait]
impl Module for MusicModule {
    fn name(&self) -> &'static str {
        "music"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["storage"]
    }

    fn post_ready(&self) -> bool {
        true
    }

    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        let log = root().scope("music");
        let channels = storage::map(Key::Channels).await?;
        let (Some(voice), Some(music)) = (channels.get("voice"), channels.get("music")) else {
            log.error("channels.voice and channels.music are required; music is disabled");
            return Ok(());
        };
        let voice_id = parse_channel(voice, "voice")?;
        let music_id = parse_channel(music, "music")?;
        if voice_id == music_id {
            bail!("channels.music must differ from channels.voice");
        }

        let Channel::Guild(voice_channel) = voice_id
            .to_channel(&ctx.http)
            .await
            .context("could not fetch channels.voice")?
        else {
            bail!("channels.voice is not a guild channel");
        };
        if voice_channel.kind != ChannelType::Voice {
            bail!("channels.voice must be a voice channel");
        }
        let guild_id = voice_channel.guild_id;

        let Channel::Guild(music_channel) = music_id
            .to_channel(&ctx.http)
            .await
            .context("could not fetch channels.music")?
        else {
            bail!("channels.music is not a guild channel");
        };
        if music_channel.guild_id != guild_id {
            bail!("channels.voice and channels.music must belong to the same guild");
        }
        if music_channel.kind != ChannelType::Text {
            bail!("channels.music must be a text channel");
        }
        if let Some(expected) = &ctx.app.config.guild_id
            && *expected != guild_id.to_string()
        {
            bail!("channels.voice belongs to {guild_id}, not GUILD_ID {expected}");
        }

        let bot = ctx.cache.current_user().id;
        let member = guild_id
            .member(&ctx.http, bot)
            .await
            .context("could not resolve the bot member for channels.music")?;
        let guild = guild_id
            .to_partial_guild(&ctx.http)
            .await
            .context("could not resolve the guild of channels.voice")?;
        let permissions = guild.user_permissions_in(&music_channel, &member);
        let required = Permissions::VIEW_CHANNEL
            | Permissions::SEND_MESSAGES
            | Permissions::EMBED_LINKS
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::MANAGE_MESSAGES;
        if !permissions.contains(required) {
            bail!("the bot needs view, send, embed, history and manage-messages in channels.music");
        }

        dashboard::sweep(&ctx.http, music_id, bot).await;

        let service = MusicService::start(
            ctx.http.clone(),
            ctx.cache.clone(),
            self.songbird.clone(),
            guild_id,
            voice_id,
            music_id,
            bot,
        );
        ctx.app.provide(service.clone()).await;
        ctx.app.subscribe(service.clone()).await;
        *self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(service);
        log.info(format!(
            "Music player configured for {voice_id}, dashboard in {music_id}"
        ));
        Ok(())
    }

    async fn shutdown(&self, ctx: &BotContext) -> Result<()> {
        let service = self
            .service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(service) = service {
            let hook: Arc<dyn GatewayEvents> = service.clone();
            ctx.app.unsubscribe(&hook).await;
            service.stop().await;
        }
        Ok(())
    }
}

fn parse_channel(value: &str, name: &str) -> Result<ChannelId> {
    if !discord::is_snowflake(value) {
        bail!("channels.{name} is not a snowflake");
    }
    Ok(ChannelId::new(value.parse().with_context(|| {
        format!("channels.{name} is not a snowflake")
    })?))
}

#[derive(Clone, Copy)]
pub(crate) enum Removal {
    Position(i64),
    TrackId(u64),
}

impl Removal {
    fn remove_from(self, queue: &mut VecDeque<Track>) -> Option<Track> {
        let index = match self {
            Self::Position(position) => usize::try_from(position).ok()?.checked_sub(1)?,
            Self::TrackId(id) => queue.iter().position(|track| track.id == id)?,
        };
        queue.remove(index)
    }
}

pub(crate) enum QueueSearch {
    Empty,
    Matches(Vec<QueueMatch>),
}

pub(crate) struct QueueMatch {
    pub position: usize,
    pub id: u64,
    pub title: String,
}

fn queue_search(queue: &VecDeque<Track>, query: &str) -> QueueSearch {
    if queue.is_empty() {
        return QueueSearch::Empty;
    }

    let query = query.trim().to_lowercase();
    let numeric = query.bytes().all(|byte| byte.is_ascii_digit());
    let matches = queue
        .iter()
        .enumerate()
        .filter_map(|(index, track)| {
            let position = index + 1;
            (query.is_empty()
                || (numeric && position.to_string().starts_with(&query))
                || track.info.title.to_lowercase().contains(&query))
            .then(|| QueueMatch {
                position,
                id: track.id,
                title: track.info.title.clone(),
            })
        })
        .take(QUEUE_SEARCH_LIMIT)
        .collect();
    QueueSearch::Matches(matches)
}

enum Command {
    SearchQueue {
        query: String,
        reply: oneshot::Sender<QueueSearch>,
    },
    Add {
        interaction_id: InteractionId,
        info: TrackInfo,
        reply: oneshot::Sender<String>,
    },
    Remove {
        removal: Removal,
        reply: oneshot::Sender<Option<String>>,
    },
    Pause {
        reply: oneshot::Sender<bool>,
    },
    Resume {
        reply: oneshot::Sender<bool>,
    },
    Skip {
        reply: oneshot::Sender<bool>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Handle published as the module service; commands and component interactions use it.
pub struct MusicService {
    guild: GuildId,
    voice: ChannelId,
    bot: UserId,
    sender: mpsc::UnboundedSender<Command>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    wake: Arc<Notify>,
}

impl MusicService {
    fn start(
        http: Arc<Http>,
        cache: Arc<Cache>,
        songbird: Arc<Songbird>,
        guild: GuildId,
        voice: ChannelId,
        channel: ChannelId,
        bot: UserId,
    ) -> Arc<Self> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let wake = Arc::new(Notify::new());
        let service = Arc::new(Self {
            guild,
            voice,
            bot,
            sender,
            task: Mutex::new(None),
            wake: wake.clone(),
        });
        let player = Player {
            http,
            cache,
            songbird,
            guild,
            voice,
            channel,
            bot,
            call: None,
            state: State {
                queue: VecDeque::new(),
                current: None,
                paused: false,
                position: 0,
                message: None,
                dirty: true,
            },
            join_attempt: None,
            departing: false,
            generation: 0,
            call_registered: false,
            driver_ready: false,
            connection_info: None,
            renew: false,
            observed_voice: false,
            last_render: None,
            retry_at: None,
            next_connect: Instant::now(),
            progress_at: Instant::now(),
            settle: None,
            event_tx,
            join_task: None,
            wake,
        };
        let task = tokio::spawn(run(player, receiver, event_rx));
        *service
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task);
        service
    }

    pub async fn add(&self, url: &str, interaction_id: InteractionId) -> Result<String> {
        let info = ytdlp::resolve(url).await?;
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(Command::Add {
                interaction_id,
                info,
                reply,
            })
            .map_err(|_| anyhow!("the music player is not running"))?;
        receiver
            .await
            .map_err(|_| anyhow!("the music player is not running"))
    }

    pub async fn remove_at(&self, position: i64) -> Option<String> {
        self.remove(Removal::Position(position)).await
    }

    pub(crate) async fn remove(&self, removal: Removal) -> Option<String> {
        self.request(|reply| Command::Remove { removal, reply })
            .await
            .flatten()
    }

    pub(crate) async fn search_queue(&self, query: &str) -> Option<QueueSearch> {
        tokio::time::timeout(
            QUEUE_SEARCH_TIMEOUT,
            self.request(|reply| Command::SearchQueue {
                query: query.to_owned(),
                reply,
            }),
        )
        .await
        .ok()
        .flatten()
    }

    pub async fn pause(&self) -> bool {
        self.request(|reply| Command::Pause { reply })
            .await
            .unwrap_or(false)
    }

    pub async fn resume(&self) -> bool {
        self.request(|reply| Command::Resume { reply })
            .await
            .unwrap_or(false)
    }

    pub async fn skip(&self) -> bool {
        self.request(|reply| Command::Skip { reply })
            .await
            .unwrap_or(false)
    }

    async fn request<T>(&self, build: impl FnOnce(oneshot::Sender<T>) -> Command) -> Option<T> {
        let (reply, receiver) = oneshot::channel();
        self.sender.send(build(reply)).ok()?;
        receiver.await.ok()
    }

    async fn stop(&self) {
        let (reply, receiver) = oneshot::channel();
        if self.sender.send(Command::Shutdown { reply }).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(3), receiver).await;
        }
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
    }

    pub(crate) fn guild_id(&self) -> GuildId {
        self.guild
    }

    /// Playback controls are only for members connected to the configured voice channel.
    pub fn in_voice(&self, cache: &Cache, user: UserId) -> bool {
        cache
            .guild(self.guild)
            .and_then(|guild| {
                guild
                    .voice_states
                    .get(&user)
                    .and_then(|state| state.channel_id)
            })
            .is_some_and(|channel| channel == self.voice)
    }

    async fn deny(&self, ctx: &Context, component: &ComponentInteraction) -> Result<()> {
        respond(
            ctx,
            component,
            "You must be connected to the music voice channel to control playback.",
        )
        .await
    }

    pub async fn handle_component(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
    ) -> Result<()> {
        if component.data.custom_id == dashboard::MODAL {
            if !self.in_voice(&ctx.cache, component.user.id) {
                return self.deny(ctx, component).await;
            }
            let modal = CreateModal::new(dashboard::MODAL, "Add a track").components(vec![
                CreateActionRow::InputText(
                    CreateInputText::new(
                        InputTextStyle::Short,
                        "YouTube, SoundCloud or Spotify track link",
                        "url",
                    )
                    .max_length(500),
                ),
            ]);
            component
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await?;
            return Ok(());
        }
        if !self.in_voice(&ctx.cache, component.user.id) {
            return self.deny(ctx, component).await;
        }
        // the actor may be busy; acknowledge before waiting for it
        defer_component(ctx, component).await?;
        let content = match component.data.custom_id.as_str() {
            dashboard::PAUSE => {
                if self.pause().await {
                    "Paused.".to_string()
                } else {
                    "Nothing is playing.".to_string()
                }
            }
            dashboard::RESUME => {
                if self.resume().await {
                    "Resumed.".to_string()
                } else {
                    "Nothing is playing.".to_string()
                }
            }
            dashboard::SKIP => {
                if self.skip().await {
                    "Skipped.".to_string()
                } else {
                    "Nothing is playing.".to_string()
                }
            }
            dashboard::REMOVE => match selected_track(component) {
                Some(id) => match self.remove(Removal::TrackId(id)).await {
                    Some(title) => format!("Removed — {title}"),
                    None => "That track is no longer in the queue.".to_string(),
                },
                None => "Invalid selection.".to_string(),
            },
            _ => "Unknown control.".to_string(),
        };
        edit_component(ctx, component, &content).await
    }

    pub async fn handle_modal(&self, ctx: &Context, modal: &ModalInteraction) -> Result<()> {
        if modal.data.custom_id != dashboard::MODAL {
            return Ok(());
        }
        if !self.in_voice(&ctx.cache, modal.user.id) {
            return respond_modal(
                ctx,
                modal,
                "You must be connected to the music voice channel to control playback.",
            )
            .await;
        }
        let Some(url) = modal_value(&modal.data, "url") else {
            return respond_modal(ctx, modal, "No URL was submitted.").await;
        };
        modal
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Defer(
                    CreateInteractionResponseMessage::new().ephemeral(true),
                ),
            )
            .await?;
        let content = match self.add(url, modal.id).await {
            Ok(title) => format!("Added — {title}"),
            Err(error) => {
                root()
                    .scope("music")
                    .warn_with("Could not add a track from the dashboard", &error);
                format!("Could not add that track: {error}")
            }
        };
        modal
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await?;
        Ok(())
    }
}

#[async_trait]
impl GatewayEvents for MusicService {
    async fn voice_state_update(
        &self,
        _old: Option<&serenity::all::VoiceState>,
        new: &serenity::all::VoiceState,
    ) {
        if new.guild_id == Some(self.guild) && new.user_id == self.bot {
            self.wake.notify_one();
        }
    }
}

fn selected_track(component: &ComponentInteraction) -> Option<u64> {
    match &component.data.kind {
        ComponentInteractionDataKind::StringSelect { values } => {
            values.first().and_then(|value| value.parse().ok())
        }
        _ => None,
    }
}

async fn defer_component(ctx: &Context, interaction: &ComponentInteraction) -> Result<()> {
    interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new().ephemeral(true),
            ),
        )
        .await?;
    Ok(())
}

async fn edit_component(
    ctx: &Context,
    interaction: &ComponentInteraction,
    content: &str,
) -> Result<()> {
    interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(content)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await?;
    Ok(())
}

async fn respond(ctx: &Context, interaction: &ComponentInteraction, content: &str) -> Result<()> {
    interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true)
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await?;
    Ok(())
}

async fn respond_modal(ctx: &Context, interaction: &ModalInteraction, content: &str) -> Result<()> {
    interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true)
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await?;
    Ok(())
}

fn modal_value<'a>(data: &'a ModalInteractionData, id: &str) -> Option<&'a str> {
    data.components
        .iter()
        .flat_map(|row| &row.components)
        .find_map(|component| match component {
            ActionRowComponent::InputText(input) if input.custom_id == id => input.value.as_deref(),
            _ => None,
        })
}

struct Track {
    /// Snowflake of the interaction that enqueued this track.
    id: u64,
    info: TrackInfo,
    /// Stall restarts so far; a track that keeps stalling is dropped instead.
    stalls: u8,
}

struct Current {
    track: Track,
    handle: Option<TrackHandle>,
    playback_id: String,
    audio: player::Worker,
    delivered_frames: u64,
    children: Vec<Child>,
    started: bool,
    logged_status_timeout: bool,
}

struct State {
    queue: VecDeque<Track>,
    current: Option<Current>,
    paused: bool,
    position: u64,
    message: Option<MessageId>,
    dirty: bool,
}

enum TrackPoll {
    Preparing,
    Observed(TrackState),
    Finished,
    Errored,
    PcmError(String),
    TimedOut,
}

fn classify_track_poll(
    info: Result<TrackResult<TrackState>, Elapsed>,
    pcm_error: Option<String>,
) -> TrackPoll {
    if let Some(error) = pcm_error {
        return TrackPoll::PcmError(error);
    }
    match info {
        Ok(Ok(info)) => match &info.playing {
            PlayMode::Errored(_) => TrackPoll::Errored,
            mode if mode.is_done() => TrackPoll::Finished,
            _ => TrackPoll::Observed(info),
        },
        Ok(Err(songbird::tracks::ControlError::Finished)) => TrackPoll::Finished,
        Ok(Err(_)) => TrackPoll::Errored,
        Err(_) => TrackPoll::TimedOut,
    }
}

fn playback_stalled(paused: bool, without_progress: Duration) -> bool {
    !paused && without_progress >= STALL_TIMEOUT
}

struct Player {
    http: Arc<Http>,
    cache: Arc<Cache>,
    songbird: Arc<Songbird>,
    guild: GuildId,
    voice: ChannelId,
    channel: ChannelId,
    bot: UserId,
    call: Option<Arc<AsyncMutex<Call>>>,
    state: State,
    /// Sender for Songbird callbacks and connection-task results; the actor owns all state.
    event_tx: mpsc::UnboundedSender<PlayerEvent>,
    join_task: Option<tokio::task::AbortHandle>,
    join_attempt: Option<u64>,
    departing: bool,
    generation: u64,
    call_registered: bool,
    driver_ready: bool,
    connection_info: Option<ConnectionInfo>,
    renew: bool,
    observed_voice: bool,
    last_render: Option<Instant>,
    retry_at: Option<Instant>,
    next_connect: Instant,
    /// When the current position was last seen moving, for the stall watchdog.
    progress_at: Instant,
    /// Pause/resume effects are only visible to `get_info` after the mixer's next tick.
    settle: Option<Instant>,
    wake: Arc<Notify>,
}

enum PlayerEvent {
    Departed {
        generation: u64,
        reply: oneshot::Sender<bool>,
    },
    Joined {
        generation: u64,
        call: Option<Arc<AsyncMutex<Call>>>,
        registered: bool,
        succeeded: bool,
    },
    Prepared {
        generation: u64,
        track_id: u64,
        audio: AudioTrack,
    },
    Driver(SessionEvent),
}

enum SessionEvent {
    Ready {
        generation: u64,
        channel: u64,
        guild: u64,
        session_id: String,
    },
    Disconnected {
        generation: u64,
        channel: u64,
        guild: u64,
        session_id: String,
        intentional: bool,
    },
    TrackError {
        generation: u64,
        track_id: u64,
        playback_id: String,
    },
}

struct SongbirdEvents {
    generation: u64,
    sender: mpsc::UnboundedSender<PlayerEvent>,
    track: Option<(u64, String)>,
}

#[async_trait]
impl EventHandler for SongbirdEvents {
    async fn act(&self, context: &EventContext<'_>) -> Option<Event> {
        let is_track_error = self.track.is_some();
        let event = match (self.track.as_ref(), context) {
            (Some((track_id, playback_id)), EventContext::Track(_)) => SessionEvent::TrackError {
                generation: self.generation,
                track_id: *track_id,
                playback_id: playback_id.clone(),
            },
            (None, EventContext::DriverConnect(data) | EventContext::DriverReconnect(data)) => {
                SessionEvent::Ready {
                    generation: self.generation,
                    channel: data.channel_id.0.get(),
                    guild: data.guild_id.0.get(),
                    session_id: data.session_id.to_owned(),
                }
            }
            (None, EventContext::DriverDisconnect(data)) => SessionEvent::Disconnected {
                generation: self.generation,
                channel: data.channel_id.0.get(),
                guild: data.guild_id.0.get(),
                session_id: data.session_id.to_owned(),
                intentional: data.reason.is_none()
                    || matches!(data.reason, Some(DisconnectReason::Requested)),
            },
            _ => return None,
        };
        let _ = self.sender.send(PlayerEvent::Driver(event));
        is_track_error.then_some(Event::Cancel)
    }
}

async fn run(
    mut player: Player,
    mut receiver: mpsc::UnboundedReceiver<Command>,
    mut events: mpsc::UnboundedReceiver<PlayerEvent>,
) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let wake = player.wake.clone();
    loop {
        tokio::select! {
            received = receiver.recv() => match received {
                Some(Command::SearchQueue { query, reply }) => {
                    if !reply.is_closed() {
                        let _ = reply.send(queue_search(&player.state.queue, &query));
                    }
                    continue;
                }
                Some(Command::Shutdown { reply }) => {
                    player.cancel_join();
                    player.end_current();
                    let _ = player.songbird.leave(player.guild).await;
                    let _ = reply.send(());
                    return;
                }
                Some(command) => player.handle(command).await,
                None => {
                    player.cancel_join();
                    player.end_current();
                    let _ = player.songbird.leave(player.guild).await;
                    return;
                }
            },
            event = events.recv() => player.event(event).await,
            _ = wake.notified() => {}
            _ = ticker.tick() => {}
        }
        player.maintain().await;
        player.render().await;
    }
}

impl Player {
    async fn maintain(&mut self) {
        self.observe_voice().await;
        self.poll_track().await;
        if self.state.current.is_none()
            && !self.state.queue.is_empty()
            && self.driver_ready
            && self.call.is_some()
        {
            self.start_next().await;
        }
    }

    async fn observe_voice(&mut self) {
        let channel = self.cache.guild(self.guild).and_then(|guild| {
            guild
                .voice_states
                .get(&self.bot)
                .and_then(|state| state.channel_id)
        });
        self.record_voice_channel(channel);
        self.observe_gateway_session().await;
        if !self.driver_ready
            && (self.renew || self.call.is_none())
            && self.join_attempt.is_none()
            && Instant::now() >= self.next_connect
        {
            self.begin_join();
        }
    }

    fn record_voice_channel(&mut self, channel: Option<ChannelId>) {
        if channel == Some(self.voice) {
            self.observed_voice = true;
        } else if self.observed_voice {
            self.observed_voice = false;
            if !self.departing || channel.is_some() {
                self.connection_lost();
            }
        }
    }

    fn begin_join(&mut self) {
        let generation = self.generation.wrapping_add(1);
        self.generation = generation;
        self.driver_ready = false;
        self.connection_info = None;
        self.join_attempt = Some(generation);
        self.next_connect = Instant::now() + RECONNECT_DELAY;

        let songbird = self.songbird.clone();
        let cache = self.cache.clone();
        let bot = self.bot;
        let sender = self.event_tx.clone();
        let (guild, voice) = (self.guild, self.voice);
        let replace = self.renew || self.call_registered;
        self.departing = replace;
        let registered_before = self.call_registered;
        let task = tokio::spawn(async move {
            let mut registered = registered_before;
            if replace {
                let departure = tokio::time::timeout(RECONNECT_DELAY, async {
                    if songbird.get(guild).is_some() {
                        songbird.remove(guild).await?;
                    }
                    registered = false;
                    loop {
                        let channel = cache.guild(guild).and_then(|guild| {
                            guild
                                .voice_states
                                .get(&bot)
                                .and_then(|state| state.channel_id)
                        });
                        if channel.is_none() {
                            break;
                        }
                        tokio::time::sleep(TICK).await;
                    }
                    let (reply, confirmed) = oneshot::channel();
                    sender
                        .send(PlayerEvent::Departed { generation, reply })
                        .map_err(|_| anyhow!("the music player stopped during renewal"))?;
                    if !confirmed.await.unwrap_or(false) {
                        bail!("the music voice renewal was superseded");
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .context("music voice departure timed out")
                .and_then(|result| result);
                if let Err(error) = departure {
                    root().scope("music").warn_with(
                        "Could not confirm departure from the music voice channel",
                        &error,
                    );
                    let _ = sender.send(PlayerEvent::Joined {
                        generation,
                        call: songbird.get(guild),
                        registered,
                        succeeded: false,
                    });
                    return;
                }
            }
            let existed = songbird.get(guild).is_some();
            let call = songbird.get_or_insert(guild);
            if !existed {
                registered = false;
            }
            if !registered {
                let mut handler = call.lock().await;
                for event in [
                    CoreEvent::DriverConnect,
                    CoreEvent::DriverReconnect,
                    CoreEvent::DriverDisconnect,
                ] {
                    handler.add_global_event(
                        Event::Core(event),
                        SongbirdEvents {
                            generation,
                            sender: sender.clone(),
                            track: None,
                        },
                    );
                }
                registered = true;
            }
            let succeeded = match songbird.join(guild, voice).await {
                Ok(joined_call) => {
                    let _ = joined_call.lock().await.deafen(true).await;
                    true
                }
                Err(error) => {
                    root().scope("music").error(format!(
                        "Could not join the music voice channel {voice}: {error}"
                    ));
                    false
                }
            };
            let _ = sender.send(PlayerEvent::Joined {
                generation,
                call: Some(call),
                registered,
                succeeded,
            });
        });
        self.join_task = Some(task.abort_handle());
    }

    async fn event(&mut self, event: Option<PlayerEvent>) {
        match event {
            Some(PlayerEvent::Departed { generation, reply }) => {
                let channel = self.cache.guild(self.guild).and_then(|guild| {
                    guild
                        .voice_states
                        .get(&self.bot)
                        .and_then(|state| state.channel_id)
                });
                let accepted = self.generation == generation
                    && self.join_attempt == Some(generation)
                    && self.departing
                    && channel.is_none();
                if accepted {
                    self.observed_voice = false;
                    self.departing = false;
                }
                let _ = reply.send(accepted);
            }
            Some(PlayerEvent::Joined {
                generation,
                call,
                registered,
                succeeded,
            }) => {
                self.joined(generation, call, registered, succeeded);
            }
            Some(PlayerEvent::Prepared {
                generation,
                track_id,
                mut audio,
            }) => {
                let Some(current) = self.state.current.as_mut().filter(|current| {
                    generation == self.generation
                        && current.track.id == track_id
                        && current.playback_id == audio.uuid.to_string()
                        && current.handle.is_none()
                }) else {
                    return;
                };
                let Some(call) = self.call.as_ref().filter(|_| self.driver_ready) else {
                    self.requeue_current();
                    self.state.dirty = true;
                    return;
                };
                if self.state.paused {
                    audio = audio.pause();
                }
                let handle = call.lock().await.play(audio);
                if let Err(error) = handle.add_event(
                    Event::Track(TrackEvent::Error),
                    SongbirdEvents {
                        generation,
                        sender: self.event_tx.clone(),
                        track: Some((track_id, current.playback_id.clone())),
                    },
                ) {
                    root().scope("music").warn(format!(
                        "Could not observe playback errors for #{track_id}: {error}"
                    ));
                }
                current.handle = Some(handle);
                self.progress_at = Instant::now();
            }
            Some(PlayerEvent::Driver(event)) => self.session_event(event).await,
            None => {}
        }
    }

    fn joined(
        &mut self,
        generation: u64,
        call: Option<Arc<AsyncMutex<Call>>>,
        registered: bool,
        succeeded: bool,
    ) {
        if self.join_attempt != Some(generation) {
            return;
        }
        self.join_attempt = None;
        self.join_task = None;
        self.departing = false;
        if generation != self.generation {
            self.renew = true;
            return;
        }
        self.call = call;
        self.call_registered = registered;
        if succeeded {
            self.renew = false;
        } else {
            self.connection_lost();
        }
    }

    async fn observe_gateway_session(&mut self) -> Option<String> {
        if self.departing {
            return None;
        }
        let established = self.call.is_some() && self.join_attempt.is_none();
        if self.renew && self.join_attempt.is_none() && !established {
            return None;
        }
        let call = self
            .call
            .clone()
            .or_else(|| self.songbird.get(self.guild))?;
        // Call updates gateway session data before attempting a driver connection
        let (channel, connection_info) = {
            let call = call.lock().await;
            (
                call.current_channel(),
                call.current_connection()
                    .filter(|connection| {
                        connection.channel_id.0.get() == self.voice.get()
                            && connection.guild_id.0.get() == self.guild.get()
                    })
                    .cloned(),
            )
        };
        if established && channel.map(|channel| channel.0.get()) != Some(self.voice.get()) {
            self.connection_lost();
            return None;
        }
        if self.connection_info.as_ref().is_some_and(|previous| {
            connection_info.as_ref().is_some_and(|current| {
                previous.endpoint != current.endpoint || previous.token != current.token
            })
        }) {
            self.connection_lost();
            return None;
        }
        if self.renew && self.join_attempt.is_none() {
            return None;
        }
        let session_id = connection_info
            .as_ref()
            .map(|connection| connection.session_id.clone());
        if self
            .connection_info
            .as_ref()
            .map(|connection| &connection.session_id)
            != session_id.as_ref()
        {
            self.driver_ready = false;
        }
        if let Some(connection_info) = connection_info {
            self.connection_info = Some(connection_info);
        }
        session_id
    }

    async fn session_event(&mut self, event: SessionEvent) {
        match &event {
            SessionEvent::Ready {
                generation,
                channel,
                guild,
                session_id,
            }
            | SessionEvent::Disconnected {
                generation,
                channel,
                guild,
                session_id,
                ..
            } => {
                if *generation != self.generation
                    || *channel != self.voice.get()
                    || *guild != self.guild.get()
                {
                    return;
                }
                let observed_session = self.observe_gateway_session().await;
                if *generation != self.generation || observed_session.as_deref() != Some(session_id)
                {
                    return;
                }
            }
            SessionEvent::TrackError { .. } => {}
        }
        match event {
            SessionEvent::Ready { .. } => {
                let newly_ready = !self.driver_ready;
                self.driver_ready = true;
                if newly_ready {
                    root()
                        .scope("music")
                        .info(format!("Joined the music voice channel {}", self.voice));
                }
            }
            SessionEvent::Disconnected {
                intentional: false, ..
            } => {
                self.connection_lost();
            }
            SessionEvent::TrackError {
                generation,
                track_id,
                playback_id,
            } if generation == self.generation
                && self.state.current.as_ref().is_some_and(|current| {
                    current.track.id == track_id && current.playback_id == playback_id
                }) =>
            {
                let error = self
                    .state
                    .current
                    .as_ref()
                    .and_then(|current| current.audio.progress().1);
                root().scope("music").warn(match error {
                    Some(error) => format!("PCM worker failed for #{track_id}: {error}"),
                    None => format!("Playback failed for #{track_id}"),
                });
                self.end_current();
                self.state.dirty = true;
            }
            _ => {}
        }
    }

    fn cancel_join(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.join_attempt = None;
        self.departing = false;
        self.driver_ready = false;
        self.connection_info = None;
        if let Some(task) = self.join_task.take() {
            task.abort();
        }
    }

    fn connection_lost(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.driver_ready = false;
        self.connection_info = None;
        self.call = None;
        self.renew = true;
        self.next_connect = Instant::now() + RECONNECT_DELAY;
        if self.state.current.is_some() {
            self.requeue_current();
        }
        self.state.dirty = true;
    }

    async fn poll_track(&mut self) {
        if self.settle.is_some_and(|until| Instant::now() < until) {
            return;
        }
        let Some(current) = self.state.current.as_mut() else {
            return;
        };
        let (frames, error) = current.audio.progress();
        if let Some(error) = error {
            root().scope("music").warn(format!(
                "PCM worker failed for #{}: {error}",
                current.track.id
            ));
            self.end_current();
            self.state.dirty = true;
            return;
        }
        if frames != current.delivered_frames || self.state.paused {
            self.progress_at = Instant::now();
        }
        current.delivered_frames = frames;
        self.state.position = frames / player::SAMPLE_RATE;
        if !current.started && frames != 0 {
            current.started = true;
            root().quiet_scope("music").debug(format_args!(
                "First playback progress for #{}",
                current.track.id
            ));
            root().scope("music").info(format!(
                "Playing #{} {}",
                current.track.id, current.track.info.title
            ));
            self.state.dirty = true;
        }
        let poll = if let Some(handle) = current.handle.clone() {
            classify_track_poll(
                tokio::time::timeout(TRACK_REQUEST_TIMEOUT, handle.get_info()).await,
                current.audio.progress().1,
            )
        } else {
            TrackPoll::Preparing
        };
        match poll {
            TrackPoll::Preparing => {}
            TrackPoll::Observed(info) => {
                let paused = !matches!(info.playing, PlayMode::Play);
                if paused || paused != self.state.paused {
                    self.progress_at = Instant::now();
                }
                if paused != self.state.paused {
                    self.state.paused = paused;
                    self.state.dirty = true;
                }
            }
            TrackPoll::TimedOut => {
                if !current.logged_status_timeout {
                    current.logged_status_timeout = true;
                    root().quiet_scope("music").debug(format_args!(
                        "No playback status for #{} within {}s; keeping the track",
                        current.track.id,
                        TRACK_REQUEST_TIMEOUT.as_secs(),
                    ));
                }
            }
            TrackPoll::PcmError(error) => {
                root().scope("music").warn(format!(
                    "PCM worker failed for #{}: {error}",
                    current.track.id
                ));
                self.end_current();
                self.state.dirty = true;
                return;
            }
            TrackPoll::Errored => {
                root()
                    .scope("music")
                    .warn(format!("Playback failed for #{}", current.track.id));
                self.end_current();
                self.state.dirty = true;
                return;
            }
            TrackPoll::Finished => {
                root()
                    .quiet_scope("music")
                    .debug(format_args!("Playback ended for #{}", current.track.id));
                self.end_current();
                self.state.dirty = true;
                return;
            }
        }
        if playback_stalled(self.state.paused, self.progress_at.elapsed()) {
            self.restart_stalled();
            self.state.dirty = true;
        }
    }

    async fn start_next(&mut self) {
        let Some(track) = self.state.queue.pop_front() else {
            return;
        };
        // only play after a driver-ready event; `observe_voice` owns reconnecting
        let Some(_) = self.call.as_ref().filter(|_| self.driver_ready) else {
            self.state.queue.push_front(track);
            return;
        };
        let pipeline = match ytdlp::spawn(&track.info.url) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                root().scope("music").error_with(
                    format!("Could not start #{} {}", track.id, track.info.title),
                    &error,
                );
                self.state.dirty = true;
                return;
            }
        };
        let (input, audio) = match player::input(pipeline.audio) {
            Ok(input) => input,
            Err(error) => {
                ytdlp::dispose(pipeline.children);
                root().scope("music").warn(format!(
                    "Could not start PCM worker for #{}: {error}",
                    track.id
                ));
                self.state.dirty = true;
                return;
            }
        };
        let prepared = AudioTrack::new(input);
        let playback_id = prepared.uuid.to_string();
        let prefill = audio.prefill();
        let sender = self.event_tx.clone();
        let generation = self.generation;
        let track_id = track.id;
        tokio::spawn(async move {
            prefill.await;
            let _ = sender.send(PlayerEvent::Prepared {
                generation,
                track_id,
                audio: prepared,
            });
        });
        root().quiet_scope("music").debug(format_args!(
            "Preparing playback pipeline for #{}",
            track.id
        ));
        self.state.current = Some(Current {
            track,
            handle: None,
            playback_id,
            audio,
            delivered_frames: 0,
            children: pipeline.children,
            started: false,
            logged_status_timeout: false,
        });
        self.state.position = 0;
        self.state.paused = false;
        self.state.dirty = true;
        self.progress_at = Instant::now();
        self.settle = None;
    }

    /// Drops the current track without putting it back.
    fn end_current(&mut self) {
        if let Some(current) = self.state.current.take() {
            if let Some(handle) = current.handle {
                let _ = handle.stop();
            }
            current.audio.dispose(current.children);
        }
        self.state.position = 0;
        self.state.paused = false;
    }

    /// Restarts a stalled track once; a track that stalls again is dropped.
    fn restart_stalled(&mut self) {
        let Some(current) = self.state.current.take() else {
            return;
        };
        if let Some(handle) = current.handle {
            let _ = handle.stop();
        }
        current.audio.dispose(current.children);
        let mut track = current.track;
        track.stalls += 1;
        if track.stalls >= 2 {
            root()
                .scope("music")
                .warn(format!("Dropped #{} after repeated stalls", track.id));
        } else {
            root()
                .scope("music")
                .warn(format!("Playback stalled on #{}; restarting it", track.id));
            self.state.queue.push_front(track);
        }
        self.state.position = 0;
        self.state.paused = false;
        self.progress_at = Instant::now();
    }

    /// Drops the current track and plays it again once playback can resume.
    fn requeue_current(&mut self) {
        if let Some(current) = self.state.current.take() {
            if let Some(handle) = current.handle {
                let _ = handle.stop();
            }
            current.audio.dispose(current.children);
            self.state.queue.push_front(current.track);
        }
        self.state.position = 0;
        self.state.paused = false;
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Add {
                interaction_id,
                info,
                reply,
            } => {
                let title = info.title.clone();
                self.state.queue.push_back(Track {
                    id: interaction_id.get(),
                    info,
                    stalls: 0,
                });
                self.state.dirty = true;
                let _ = reply.send(title);
            }
            Command::Remove { removal, reply } => {
                let removed = removal.remove_from(&mut self.state.queue);
                if removed.is_some() {
                    self.state.dirty = true;
                }
                let _ = reply.send(removed.map(|track| track.info.title));
            }
            Command::Pause { reply } => {
                let paused = self.state.current.is_some();
                if let Some(handle) = self
                    .state
                    .current
                    .as_ref()
                    .and_then(|current| current.handle.as_ref())
                {
                    let _ = handle.pause();
                }
                self.state.paused = paused;
                self.state.dirty = true;
                self.settle = Some(Instant::now() + SETTLE);
                let _ = reply.send(paused);
            }
            Command::Resume { reply } => {
                let resumed = self.state.current.is_some();
                if let Some(handle) = self
                    .state
                    .current
                    .as_ref()
                    .and_then(|current| current.handle.as_ref())
                {
                    let _ = handle.play();
                }
                self.state.paused = !resumed;
                self.state.dirty = true;
                self.settle = Some(Instant::now() + SETTLE);
                self.progress_at = Instant::now();
                let _ = reply.send(resumed);
            }
            Command::Skip { reply } => {
                let skipped = self.state.current.is_some();
                if skipped {
                    self.end_current();
                }
                self.state.dirty = true;
                let _ = reply.send(skipped);
            }
            Command::SearchQueue { .. } | Command::Shutdown { .. } => {
                unreachable!("handled by the run loop");
            }
        }
    }

    async fn render(&mut self) {
        let now = Instant::now();
        let changed = self.state.dirty && self.retry_at.is_none_or(|retry| now >= retry);
        let tick = self.state.current.is_some()
            && self
                .last_render
                .is_none_or(|last| now.duration_since(last) >= RENDER_INTERVAL);
        if !changed && !tick {
            return;
        }
        self.last_render = Some(now);

        let view = View {
            current: self.state.current.as_ref().map(|current| TrackView {
                title: current.track.info.title.clone(),
                duration: current.track.info.duration,
                thumbnail: current.track.info.thumbnail.clone(),
                started: current.started,
            }),
            paused: self.state.paused,
            position: self.state.position,
            hidden: self.state.queue.len().saturating_sub(QUEUE_DISPLAY),
            queue: self
                .state
                .queue
                .iter()
                .take(QUEUE_DISPLAY)
                .map(|track| QueueView {
                    id: track.id,
                    title: track.info.title.clone(),
                    duration: track.info.duration,
                })
                .collect(),
        };
        let (embeds, components) = dashboard::render(&view);
        let send = CreateMessage::new()
            .embeds(embeds.clone())
            .components(components.clone())
            .allowed_mentions(CreateAllowedMentions::new());
        let edit = EditMessage::new()
            .embeds(embeds)
            .components(components)
            .allowed_mentions(CreateAllowedMentions::new());

        let delivered = if let Some(message) = self.state.message {
            match self.channel.edit_message(&self.http, message, edit).await {
                Ok(_) => true,
                // someone deleted the dashboard: post it again
                Err(error) if unknown_message(&error) => {
                    self.state.message = None;
                    self.post(send).await
                }
                Err(error) => {
                    root()
                        .scope("music")
                        .warn_with("Dashboard update failed", &error);
                    false
                }
            }
        } else {
            self.post(send).await
        };
        if delivered {
            self.state.dirty = false;
            self.retry_at = None;
        } else {
            self.retry_at = Some(now + RENDER_INTERVAL);
        }
    }

    async fn post(&mut self, message: CreateMessage) -> bool {
        match self.channel.send_message(&self.http, message).await {
            Ok(sent) => {
                self.state.message = Some(sent.id);
                true
            }
            Err(error) => {
                root()
                    .scope("music")
                    .error_with("Could not send the music dashboard", &error);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use songbird::tracks::ControlError;

    use super::*;

    fn track(id: u64, title: impl Into<String>) -> Track {
        Track {
            id,
            info: TrackInfo {
                url: String::new(),
                title: title.into(),
                duration: None,
                thumbnail: None,
            },
            stalls: 0,
        }
    }

    fn queue() -> VecDeque<Track> {
        [1, 7, 9, 12]
            .into_iter()
            .map(|id| track(id, format!("Song {id}")))
            .collect()
    }

    fn offline_player() -> Player {
        Player {
            http: Arc::new(Http::new("unused")),
            cache: Arc::new(Cache::default()),
            songbird: Songbird::serenity(),
            guild: GuildId::new(1),
            voice: ChannelId::new(2),
            channel: ChannelId::new(3),
            bot: UserId::new(4),
            call: None,
            state: State {
                queue: VecDeque::new(),
                current: None,
                paused: false,
                position: 0,
                message: None,
                dirty: true,
            },
            event_tx: mpsc::unbounded_channel().0,
            join_task: None,
            join_attempt: None,
            departing: false,
            generation: 0,
            call_registered: false,
            driver_ready: false,
            connection_info: None,
            renew: false,
            observed_voice: false,
            last_render: None,
            retry_at: None,
            next_connect: Instant::now(),
            progress_at: Instant::now(),
            settle: None,
            wake: Arc::new(Notify::new()),
        }
    }

    async fn gateway_call(player: &Player, session_id: &str) -> Arc<AsyncMutex<Call>> {
        let mut call = Call::standalone(player.guild, player.bot);
        // gateway-only setup exercises session changes without starting network audio
        assert!(call.join_gateway(player.voice).await.is_err());
        call.update_state(session_id.to_owned(), Some(player.voice));
        call.update_server("voice.invalid".into(), "unused".into());
        assert_eq!(call.current_connection().unwrap().session_id, session_id);
        Arc::new(AsyncMutex::new(call))
    }

    fn cache_voice(player: &Player, channel: Option<ChannelId>, session_id: &str) {
        let mut guild = serenity::all::Guild::default();
        guild.id = player.guild;
        if let Some(channel) = channel {
            let state = serde_json::from_value(serde_json::json!({
                "channel_id": channel,
                "guild_id": player.guild,
                "user_id": player.bot,
                "session_id": session_id,
                "deaf": false,
                "mute": false,
                "self_deaf": true,
                "self_mute": false,
                "self_video": false,
                "suppress": false,
            }))
            .unwrap();
            guild.voice_states.insert(player.bot, state);
        }
        let mut event: serenity::all::GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        player.cache.update(&mut event);
    }

    fn ready(player: &Player, session_id: &str) -> SessionEvent {
        SessionEvent::Ready {
            generation: player.generation,
            channel: player.voice.get(),
            guild: player.guild.get(),
            session_id: session_id.into(),
        }
    }

    fn disconnected(player: &Player, session_id: &str) -> SessionEvent {
        SessionEvent::Disconnected {
            generation: player.generation,
            channel: player.voice.get(),
            guild: player.guild.get(),
            session_id: session_id.into(),
            intentional: false,
        }
    }

    fn matches(queue: &VecDeque<Track>, query: &str) -> Vec<(usize, u64)> {
        let QueueSearch::Matches(matches) = queue_search(queue, query) else {
            panic!("expected a nonempty queue");
        };
        matches
            .into_iter()
            .map(|track| (track.position, track.id))
            .collect()
    }

    #[test]
    fn queue_search_returns_ids_after_filtering_and_caps_results() {
        let mut queue: VecDeque<_> = (101..=130).map(|id| track(id, "Other song")).collect();
        queue[29].info.title = "Mixed CASE".into();
        assert_eq!(matches(&queue, "cAsE"), [(30, 130)]);
        assert_eq!(matches(&queue, "3"), [(3, 103), (30, 130)]);
        let first_25: Vec<_> = (1..=25)
            .map(|position| (position, position as u64 + 100))
            .collect();
        assert_eq!(matches(&queue, ""), first_25);
        assert!(matches(&queue, "no match").is_empty());
        assert!(matches!(
            queue_search(&VecDeque::new(), ""),
            QueueSearch::Empty
        ));
    }

    #[test]
    fn removal_by_position_uses_the_live_upcoming_queue() {
        let mut queue = queue();
        let current = queue.pop_front().unwrap();
        for position in [i64::MIN, -1, 0, 4, i64::MAX] {
            assert!(
                Removal::Position(position)
                    .remove_from(&mut queue)
                    .is_none()
            );
        }
        assert_eq!(queue.len(), 3);
        assert_eq!(Removal::Position(2).remove_from(&mut queue).unwrap().id, 9);
        assert_eq!(Removal::Position(1).remove_from(&mut queue).unwrap().id, 7);
        assert_eq!(queue.front().unwrap().id, 12);
        assert_eq!(current.id, 1);
    }

    #[test]
    fn removal_by_track_id_survives_queue_shifts_and_ignores_stale_ids() {
        let mut queue = queue();
        queue.pop_front();
        Removal::Position(1).remove_from(&mut queue).unwrap();
        assert_eq!(Removal::TrackId(9).remove_from(&mut queue).unwrap().id, 9);
        for id in [1, 7, 9] {
            assert!(Removal::TrackId(id).remove_from(&mut queue).is_none());
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.front().unwrap().id, 12);
    }

    #[tokio::test]
    async fn stale_queue_pick_does_not_remove_track_at_reused_position_after_restart() {
        async fn add(player: &mut Player, interaction_id: InteractionId, title: &str) {
            let (reply, result) = oneshot::channel();
            player
                .handle(Command::Add {
                    interaction_id,
                    info: TrackInfo {
                        url: String::new(),
                        title: title.into(),
                        duration: None,
                        thumbnail: None,
                    },
                    reply,
                })
                .await;
            assert_eq!(result.await.unwrap(), title);
        }

        let prior_id = InteractionId::new(1_234_567_890_123_456_789);
        let fresh_id = InteractionId::new(1_234_567_932_066_496_789);
        let mut prior = offline_player();
        add(&mut prior, prior_id, "Prior track").await;
        let [(position, stale_id)]: [(usize, u64); 1] =
            matches(&prior.state.queue, "1").try_into().unwrap();
        drop(prior);

        let mut fresh = offline_player();
        add(&mut fresh, fresh_id, "Fresh track").await;
        let (reply, result) = oneshot::channel();
        fresh
            .handle(Command::Remove {
                removal: Removal::TrackId(stale_id),
                reply,
            })
            .await;
        assert_eq!(result.await.unwrap(), None);
        assert_eq!((position, stale_id), (1, prior_id.get()));
        assert_eq!(
            matches(&fresh.state.queue, "1"),
            [(position, fresh_id.get())]
        );
    }

    #[tokio::test]
    async fn songbird_track_error_callback_enqueues_an_owned_one_shot_event() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let handler = SongbirdEvents {
            generation: 12,
            sender,
            track: Some((777, "playback-uuid".into())),
        };
        let context = EventContext::Track(&[]);
        assert_eq!(handler.act(&context).await, Some(Event::Cancel));
        assert!(matches!(
            events.recv().await,
            Some(PlayerEvent::Driver(SessionEvent::TrackError {
                generation: 12,
                track_id: 777,
                playback_id,
            })) if playback_id == "playback-uuid"
        ));
    }

    #[tokio::test]
    async fn first_connection_info_sets_a_baseline_without_recovery() {
        let mut player = offline_player();
        player.call = Some(gateway_call(&player, "first session").await);
        assert_eq!(player.generation, 0);
        assert!(player.observe_gateway_session().await.is_some());
        assert_eq!(player.generation, 0);
        assert!(!player.renew);
        assert!(!player.driver_ready);
        assert_eq!(
            player
                .connection_info
                .as_ref()
                .map(|connection| connection.session_id.as_str()),
            Some("first session")
        );
    }

    #[tokio::test]
    async fn authoritative_call_channel_recovers_before_cache_observes_join() {
        for channel in [Some(ChannelId::new(99)), None] {
            let mut player = offline_player();
            let call = gateway_call(&player, "session").await;
            player.call = Some(call.clone());
            assert!(!player.observed_voice);
            if let Some(channel) = channel {
                call.lock()
                    .await
                    .update_state("session".into(), Some(channel));
            } else {
                call.lock()
                    .await
                    .update_state("session".into(), None::<ChannelId>);
            }

            player.observe_voice().await;

            assert_eq!(player.generation, 1);
            assert!(player.renew);
            assert!(player.call.is_none());
            assert!(!player.observed_voice);
        }
    }

    #[tokio::test]
    async fn pending_join_and_departure_ignore_call_channel_mismatches() {
        for departing in [false, true] {
            let mut player = offline_player();
            let call = gateway_call(&player, "session").await;
            player.call = Some(call.clone());
            player.generation = 7;
            player.join_attempt = Some(7);
            player.departing = departing;
            player.renew = departing;
            call.lock()
                .await
                .update_state("session".into(), None::<ChannelId>);

            player.observe_gateway_session().await;

            assert_eq!(player.generation, 7);
            assert_eq!(player.join_attempt, Some(7));
            assert!(player.call.is_some());
            assert_eq!(player.renew, departing);
        }
    }

    #[test]
    fn cache_presence_does_not_mark_the_driver_ready() {
        let mut player = offline_player();
        player.record_voice_channel(Some(player.voice));
        assert!(player.observed_voice);
        assert!(!player.driver_ready);
        assert!(player.call.is_none());
    }

    #[tokio::test]
    async fn late_driver_events_and_join_results_cannot_change_a_newer_session() {
        let mut player = offline_player();
        player.generation = 2;
        player.join_attempt = Some(2);
        player
            .session_event(SessionEvent::Ready {
                generation: 1,
                channel: player.voice.get(),
                guild: player.guild.get(),
                session_id: "old session".into(),
            })
            .await;
        player.joined(1, None, true, true);
        assert!(!player.driver_ready);
        assert_eq!(player.join_attempt, Some(2));
        assert!(player.connection_info.is_none());
    }

    #[test]
    fn join_success_waits_for_driver_ready_event() {
        let mut player = offline_player();
        player.generation = 3;
        player.join_attempt = Some(3);
        player.joined(3, None, true, true);
        assert!(!player.driver_ready);
        assert!(player.call.is_none());
    }

    #[tokio::test]
    async fn intentional_and_stale_disconnects_do_not_end_the_current_session() {
        let mut player = offline_player();
        player.generation = 9;
        player.call = Some(gateway_call(&player, "current session").await);
        player
            .session_event(ready(&player, "current session"))
            .await;
        player
            .session_event(disconnected(&player, "old session"))
            .await;
        player
            .session_event(SessionEvent::Disconnected {
                generation: 9,
                channel: player.voice.get(),
                guild: player.guild.get(),
                session_id: "current session".into(),
                intentional: true,
            })
            .await;
        assert!(player.driver_ready);
        assert!(!player.renew);
        assert_eq!(
            player
                .connection_info
                .as_ref()
                .map(|connection| connection.session_id.as_str()),
            Some("current session")
        );
    }

    #[test]
    fn failed_join_never_marks_ready_and_schedules_a_throttled_renewal() {
        let mut player = offline_player();
        player.generation = 4;
        player.join_attempt = Some(4);
        player.departing = true;
        player.joined(4, None, true, false);
        assert!(!player.departing);
        assert!(!player.driver_ready);
        assert!(player.renew);
        assert!(player.join_attempt.is_none());
        assert_eq!(player.generation, 5);
        assert!(player.next_connect > Instant::now());
    }

    #[tokio::test]
    async fn terminal_failure_with_voice_cache_present_requeues_once_with_its_id() {
        use std::io::Cursor;

        let mut player = offline_player();
        player.generation = 7;
        player.record_voice_channel(Some(player.voice));
        let call = gateway_call(&player, "active session").await;
        player.call = Some(call.clone());
        let (input, audio) = player::input(Cursor::new(Vec::<u8>::new())).unwrap();
        let handle = call.lock().await.play_input(input);
        player.state.current = Some(Current {
            track: track(987654321, "Interrupted"),
            playback_id: handle.uuid().to_string(),
            handle: Some(handle),
            audio,
            delivered_frames: 0,
            children: Vec::new(),
            started: false,
            logged_status_timeout: false,
        });

        player
            .session_event(SessionEvent::Ready {
                generation: 7,
                channel: player.voice.get(),
                guild: player.guild.get(),
                session_id: "active session".into(),
            })
            .await;
        player
            .session_event(SessionEvent::Disconnected {
                generation: 7,
                channel: player.voice.get(),
                guild: player.guild.get(),
                session_id: "active session".into(),
                intentional: false,
            })
            .await;
        player
            .session_event(SessionEvent::Disconnected {
                generation: 7,
                channel: player.voice.get(),
                guild: player.guild.get(),
                session_id: "active session".into(),
                intentional: false,
            })
            .await;
        assert!(player.observed_voice);
        assert!(!player.driver_ready);
        assert!(player.state.current.is_none());
        assert_eq!(
            player
                .state
                .queue
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            [987654321]
        );
    }

    #[tokio::test]
    async fn replacement_gateway_session_failure_before_ready_recovers_and_rejects_old_events() {
        for observed_before_callback in [false, true] {
            let mut player = offline_player();
            let call = gateway_call(&player, "A").await;
            player.call = Some(call.clone());
            cache_voice(&player, Some(player.voice), "A");
            player.session_event(ready(&player, "A")).await;
            assert!(player.driver_ready);
            let generation = player.generation;

            call.lock()
                .await
                .update_state("B".into(), Some(player.voice));
            cache_voice(&player, Some(player.voice), "B");
            if observed_before_callback {
                player.observe_voice().await;
                assert!(!player.driver_ready);
                player.session_event(ready(&player, "A")).await;
                assert!(!player.driver_ready);
                assert_eq!(
                    player
                        .connection_info
                        .as_ref()
                        .map(|connection| connection.session_id.as_str()),
                    Some("B")
                );
                player.session_event(disconnected(&player, "A")).await;
                assert_eq!(player.generation, generation);
                assert!(player.join_attempt.is_none());
                assert!(!player.renew);
            }

            let stale_ready = ready(&player, "A");
            let stale_disconnect = disconnected(&player, "A");
            player.session_event(disconnected(&player, "B")).await;
            assert_ne!(player.generation, generation);
            let recovery_generation = player.generation;
            player.session_event(stale_ready).await;
            player.session_event(stale_disconnect).await;
            assert_eq!(player.generation, recovery_generation);
            assert!(player.renew);
            assert!(!player.driver_ready);
            assert!(player.call.is_none());
            assert!(player.next_connect > Instant::now());
        }
    }

    #[tokio::test]
    async fn endpoint_or_token_replacement_rejoins_and_rejects_old_callbacks() {
        for change_endpoint in [true, false] {
            let mut player = offline_player();
            let call = gateway_call(&player, "same session").await;
            player.call = Some(call.clone());
            player.session_event(ready(&player, "same session")).await;
            assert!(player.driver_ready);
            let generation = player.generation;
            let old_ready = ready(&player, "same session");
            let old_disconnected = disconnected(&player, "same session");
            let old_disconnected_again = disconnected(&player, "same session");

            call.lock().await.update_server(
                if change_endpoint {
                    "voice-replaced.invalid".into()
                } else {
                    "voice.invalid".into()
                },
                if change_endpoint {
                    "unused".into()
                } else {
                    "replacement token".into()
                },
            );
            player.session_event(old_disconnected).await;

            assert_ne!(player.generation, generation);
            let recovery_generation = player.generation;
            assert!(player.renew);
            assert!(!player.driver_ready);
            assert!(player.call.is_none());
            player.session_event(old_ready).await;
            player.session_event(old_disconnected_again).await;
            assert_eq!(player.generation, recovery_generation);
            assert!(!player.driver_ready);
            assert!(player.renew);
        }
    }

    #[tokio::test]
    async fn replacement_gateway_session_can_reconnect_transparently() {
        let mut player = offline_player();
        let call = gateway_call(&player, "A").await;
        player.call = Some(call.clone());
        cache_voice(&player, Some(player.voice), "A");
        player.session_event(ready(&player, "A")).await;
        let generation = player.generation;
        call.lock()
            .await
            .update_state("B".into(), Some(player.voice));
        cache_voice(&player, Some(player.voice), "B");
        player.observe_voice().await;
        assert!(!player.driver_ready);
        assert!(player.join_attempt.is_none());
        player.session_event(ready(&player, "B")).await;
        assert!(player.driver_ready);
        assert_eq!(player.generation, generation);
        assert!(!player.renew);
    }

    #[tokio::test]
    async fn renewal_waits_for_departure_then_accepts_ready_and_joined_in_the_same_attempt() {
        use serenity::futures::StreamExt;
        use serenity::gateway::{ShardRunnerMessage, VoiceGatewayManager};

        let mut player = offline_player();
        let (sender, mut events) = mpsc::unbounded_channel();
        player.event_tx = sender;
        player.songbird.initialise_client_data(1, player.bot);
        let (shard_tx, mut shard_rx) = serenity::futures::channel::mpsc::unbounded();
        player.songbird.register_shard(0, shard_tx).await;
        let call = player.songbird.get_or_insert(player.guild);
        {
            let mut handler = call.lock().await;
            let gateway = handler.join_gateway(player.voice).await.unwrap();
            handler.update_state("A".into(), Some(player.voice));
            handler.update_server("voice.invalid".into(), "unused".into());
            drop(gateway);
        }
        // consume the initial gateway join request
        assert!(matches!(
            shard_rx.next().await,
            Some(ShardRunnerMessage::Message(_))
        ));
        player.call = Some(call);
        cache_voice(&player, Some(player.voice), "A");
        player.observe_voice().await;
        player.session_event(ready(&player, "A")).await;
        player.session_event(disconnected(&player, "A")).await;
        assert!(player.observed_voice);
        assert!(player.renew);
        player.begin_join();
        let generation = player.generation;
        assert_eq!(player.join_attempt, Some(generation));
        assert!(player.departing);

        let leave = tokio::time::timeout(TRACK_REQUEST_TIMEOUT, shard_rx.next())
            .await
            .unwrap()
            .unwrap();
        let ShardRunnerMessage::Message(leave) = leave else {
            panic!("expected gateway leave");
        };
        let leave: serde_json::Value = serde_json::from_str(&leave.to_string()).unwrap();
        assert!(leave["d"]["channel_id"].is_null());
        player.observe_voice().await;
        assert_eq!(player.generation, generation);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), shard_rx.next())
                .await
                .is_err()
        );

        cache_voice(&player, None, "A");
        player.observe_voice().await;
        assert_eq!(player.generation, generation);
        assert_eq!(player.join_attempt, Some(generation));
        let departed = tokio::time::timeout(TRACK_REQUEST_TIMEOUT, events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&departed, PlayerEvent::Departed { .. }));
        player.event(Some(departed)).await;
        assert!(!player.departing);
        assert_eq!(player.join_attempt, Some(generation));
        let join = tokio::time::timeout(TRACK_REQUEST_TIMEOUT, shard_rx.next())
            .await
            .unwrap()
            .unwrap();
        let ShardRunnerMessage::Message(join) = join else {
            panic!("expected gateway join");
        };
        let join: serde_json::Value = serde_json::from_str(&join.to_string()).unwrap();
        assert_eq!(join["d"]["channel_id"], player.voice.get());

        // supply driver/API completion without making a live voice connection
        player.join_task.take().unwrap().abort();
        let connected = gateway_call(&player, "B").await;
        player.call = Some(connected.clone());
        cache_voice(&player, Some(player.voice), "B");
        player.session_event(ready(&player, "B")).await;
        player.joined(generation, Some(connected), true, true);
        assert!(player.driver_ready);
        assert_eq!(player.generation, generation);
        assert!(player.join_attempt.is_none());
        assert!(!player.renew);
    }

    #[test]
    fn a_real_departure_after_joining_starts_still_invalidates_the_attempt() {
        let mut player = offline_player();
        player.generation = 6;
        player.join_attempt = Some(6);
        player.record_voice_channel(Some(player.voice));
        player.record_voice_channel(None);
        assert_ne!(player.generation, 6);
        assert!(player.renew);
        assert_eq!(player.join_attempt, Some(6));
        player.joined(6, None, true, true);
        assert!(player.join_attempt.is_none());
        assert!(!player.driver_ready);
        assert!(player.renew);
    }

    fn install_pcm(
        player: &mut Player,
        input: songbird::input::Input,
        audio: player::Worker,
    ) -> songbird::input::Parsed {
        player.state.current = Some(Current {
            track: track(777, "PCM timing"),
            handle: None,
            playback_id: "test pipeline".into(),
            audio,
            delivered_frames: 0,
            children: Vec::new(),
            started: false,
            logged_status_timeout: false,
        });
        player::tests::parsed(input)
    }

    #[tokio::test]
    async fn inserted_silence_keeps_starting_and_cannot_defeat_the_watchdog() {
        let mut player = offline_player();
        let (sender, source) = player::tests::source();
        let (input, worker) = player::input(source).unwrap();
        let mut parsed = install_pcm(&mut player, input, worker);
        for _ in 0..100 {
            assert_eq!(parsed.format.next_packet().unwrap().dur, 960);
        }
        player.poll_track().await;
        assert!(!player.state.current.as_ref().unwrap().started);
        assert_eq!(player.state.position, 0);
        player.progress_at = Instant::now() - STALL_TIMEOUT;
        player.poll_track().await;
        assert!(player.state.current.is_none());
        assert_eq!(player.state.queue.front().unwrap().id, 777);
        assert_eq!(player.state.queue.front().unwrap().stalls, 1);
        drop(sender);
    }

    #[tokio::test]
    async fn genuine_silent_pcm_promotes_starting_and_resets_stall_clock_below_one_second() {
        let mut player = offline_player();
        let (input, worker) = player::input(std::io::Cursor::new(vec![0; 8 * 100])).unwrap();
        worker.prefill().await;
        let mut parsed = install_pcm(&mut player, input, worker);
        assert!(!player.state.current.as_ref().unwrap().started);
        parsed.format.next_packet().unwrap();
        player.progress_at = Instant::now() - STALL_TIMEOUT;
        player.poll_track().await;
        let current = player.state.current.as_ref().unwrap();
        assert!(current.started);
        assert_eq!(current.delivered_frames, 100);
        assert_eq!(player.state.position, 0);
        assert!(player.progress_at.elapsed() < TICK);
        player.end_current();
    }

    #[tokio::test]
    async fn displayed_position_uses_delivered_frames_instead_of_production_or_silence() {
        let mut player = offline_player();
        let (input, worker) = player::input(std::io::Cursor::new(vec![0; 8 * 48_000])).unwrap();
        worker.prefill().await;
        let mut parsed = install_pcm(&mut player, input, worker);
        player.poll_track().await;
        assert_eq!(player.state.position, 0);
        assert!(!player.state.current.as_ref().unwrap().started);
        let deadline = Instant::now() + Duration::from_secs(3);
        while player.state.current.as_ref().unwrap().audio.progress().0 < 48_000 {
            assert!(Instant::now() < deadline);
            parsed.format.next_packet().unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        player.poll_track().await;
        assert_eq!(player.state.position, 1);
        assert_eq!(
            player.state.current.as_ref().unwrap().delivered_frames,
            48_000
        );
        player.end_current();
    }

    #[tokio::test]
    async fn pause_and_resume_exclude_paused_time_from_watchdog() {
        let mut player = offline_player();
        let (sender, source) = player::tests::source();
        let (input, worker) = player::input(source).unwrap();
        let _parsed = install_pcm(&mut player, input, worker);
        let (reply, result) = oneshot::channel();
        player.handle(Command::Pause { reply }).await;
        assert!(result.await.unwrap());
        player.settle = None;
        player.progress_at = Instant::now() - STALL_TIMEOUT * 2;
        player.poll_track().await;
        assert!(player.state.current.is_some());
        assert_eq!(player.state.current.as_ref().unwrap().audio.progress().0, 0);
        let (reply, result) = oneshot::channel();
        player.handle(Command::Resume { reply }).await;
        assert!(result.await.unwrap());
        assert!(player.progress_at.elapsed() < TICK);
        player.settle = None;
        player.poll_track().await;
        assert!(player.state.current.is_some());
        player.progress_at = Instant::now() - STALL_TIMEOUT;
        player.poll_track().await;
        assert!(player.state.current.is_none());
        drop(sender);
    }

    #[tokio::test]
    async fn requeue_and_replacement_pipeline_reset_delivery_and_starting() {
        let mut player = offline_player();
        let (input, worker) = player::input(std::io::Cursor::new(vec![0; 8 * 100])).unwrap();
        worker.prefill().await;
        let mut old = install_pcm(&mut player, input, worker);
        old.format.next_packet().unwrap();
        player.poll_track().await;
        assert!(player.state.current.as_ref().unwrap().started);
        player.requeue_current();
        assert_eq!(player.state.position, 0);
        assert_eq!(player.state.queue.front().unwrap().id, 777);
        assert_eq!(player.state.queue.front().unwrap().stalls, 0);
        let (sender, source) = player::tests::source();
        let (input, worker) = player::input(source).unwrap();
        let mut replacement = install_pcm(&mut player, input, worker);
        replacement.format.next_packet().unwrap();
        player.poll_track().await;
        assert!(!player.state.current.as_ref().unwrap().started);
        assert_eq!(player.state.current.as_ref().unwrap().delivered_frames, 0);
        assert_eq!(player.state.position, 0);
        player.end_current();
        drop(sender);
    }

    #[tokio::test]
    async fn worker_failure_is_terminal_even_without_songbird_status() {
        let mut player = offline_player();
        let (sender, source) = player::tests::source();
        sender
            .send(Err(std::io::Error::other("failed producer")))
            .unwrap();
        let (input, worker) = player::input(source).unwrap();
        worker.prefill().await;
        let _parsed = install_pcm(&mut player, input, worker);
        player.poll_track().await;
        assert!(player.state.current.is_none());
        assert!(player.state.queue.is_empty());
    }

    #[tokio::test]
    async fn prefill_completion_rejects_old_playback_and_generation_and_preserves_pause() {
        let mut player = offline_player();
        player.call = Some(gateway_call(&player, "session").await);
        player.driver_ready = true;
        let (old_input, old_worker) =
            player::input(std::io::Cursor::new(Vec::<u8>::new())).unwrap();
        let stale = AudioTrack::new(old_input);
        old_worker.dispose(Vec::new());
        let (input, worker) = player::input(std::io::Cursor::new(vec![0; 8 * 100])).unwrap();
        worker.prefill().await;
        let prepared = AudioTrack::new(input);
        let playback_id = prepared.uuid.to_string();
        player.state.current = Some(Current {
            track: track(777, "prepared"),
            handle: None,
            playback_id: playback_id.clone(),
            audio: worker,
            delivered_frames: 0,
            children: Vec::new(),
            started: false,
            logged_status_timeout: false,
        });
        player
            .event(Some(PlayerEvent::Prepared {
                generation: player.generation,
                track_id: 777,
                audio: stale,
            }))
            .await;
        assert!(player.state.current.as_ref().unwrap().handle.is_none());
        assert_eq!(
            player.state.current.as_ref().unwrap().playback_id,
            playback_id
        );
        let (stale_input, stale_worker) =
            player::input(std::io::Cursor::new(Vec::<u8>::new())).unwrap();
        player
            .event(Some(PlayerEvent::Prepared {
                generation: player.generation.wrapping_sub(1),
                track_id: 777,
                audio: AudioTrack::new(stale_input),
            }))
            .await;
        stale_worker.dispose(Vec::new());
        assert!(player.state.current.as_ref().unwrap().handle.is_none());
        let (reply, result) = oneshot::channel();
        player.handle(Command::Pause { reply }).await;
        assert!(result.await.unwrap());
        player
            .event(Some(PlayerEvent::Prepared {
                generation: player.generation,
                track_id: 777,
                audio: prepared,
            }))
            .await;
        assert!(player.state.current.as_ref().unwrap().handle.is_some());
        assert!(player.state.paused);
        assert_eq!(player.state.current.as_ref().unwrap().audio.progress().0, 0);
        player.end_current();
    }

    #[tokio::test]
    async fn prefill_completion_without_a_ready_driver_requeues_the_same_track() {
        for has_call in [false, true] {
            let mut player = offline_player();
            if has_call {
                player.call = Some(gateway_call(&player, "session").await);
            }
            let (input, worker) = player::input(std::io::Cursor::new(vec![0; 8 * 100])).unwrap();
            worker.prefill().await;
            let prepared = AudioTrack::new(input);
            player.state.current = Some(Current {
                track: track(777, "prepared"),
                handle: None,
                playback_id: prepared.uuid.to_string(),
                audio: worker,
                delivered_frames: 0,
                children: Vec::new(),
                started: false,
                logged_status_timeout: false,
            });
            player
                .event(Some(PlayerEvent::Prepared {
                    generation: player.generation,
                    track_id: 777,
                    audio: prepared,
                }))
                .await;
            assert!(player.state.current.is_none());
            assert_eq!(player.state.queue.len(), 1);
            assert_eq!(player.state.queue.front().unwrap().id, 777);
            assert_eq!(player.state.queue.front().unwrap().stalls, 0);
            assert_eq!(player.state.position, 0);
        }
    }

    #[tokio::test]
    async fn terminal_worker_error_during_status_request_overrides_normal_completion() {
        let (sender, source) = player::tests::source();
        sender.send(Ok(vec![0; 8 * 100])).unwrap();
        sender
            .send(Err(std::io::Error::other("terminal producer failure")))
            .unwrap();
        let (input, worker) = player::input(source).unwrap();
        worker.prefill().await;
        let mut parsed = player::tests::parsed(input);
        parsed.format.next_packet().unwrap();
        assert_eq!(worker.progress(), (100, None));

        let status = async {
            assert!(parsed.format.next_packet().is_err());
            Ok(Ok(TrackState {
                playing: PlayMode::End,
                ..TrackState::default()
            }))
        };
        assert!(matches!(
            classify_track_poll(status.await, worker.progress().1),
            TrackPoll::PcmError(error) if error == "terminal producer failure"
        ));
        worker.dispose(Vec::new());
    }

    #[test]
    fn track_errors_are_not_mistaken_for_normal_ends() {
        assert!(matches!(
            classify_track_poll(Ok(Err(ControlError::Dropped)), None),
            TrackPoll::Errored
        ));
        assert!(matches!(
            classify_track_poll(
                Ok(Ok(TrackState {
                    playing: PlayMode::End,
                    ..TrackState::default()
                })),
                None,
            ),
            TrackPoll::Finished
        ));
    }

    #[tokio::test]
    async fn elapsed_status_request_does_not_finish_playback() {
        let info = tokio::time::timeout(Duration::from_millis(1), std::future::pending()).await;
        assert!(matches!(
            classify_track_poll(info, None),
            TrackPoll::TimedOut
        ));
    }

    #[test]
    fn ended_track_and_finished_handle_are_terminal() {
        let ended = TrackState {
            playing: PlayMode::End,
            ..TrackState::default()
        };
        assert!(matches!(
            classify_track_poll(Ok(Ok(ended)), None),
            TrackPoll::Finished
        ));
        assert!(matches!(
            classify_track_poll(Ok(Err(ControlError::Finished)), None),
            TrackPoll::Finished
        ));
    }

    #[test]
    fn watchdog_requires_unpaused_playback_and_30_seconds_without_progress() {
        let before_stall = STALL_TIMEOUT - Duration::from_millis(1);
        assert!(!playback_stalled(false, before_stall));
        assert!(playback_stalled(false, STALL_TIMEOUT));
        assert!(!playback_stalled(true, STALL_TIMEOUT));
    }
}
