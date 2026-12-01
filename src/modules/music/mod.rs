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
use songbird::tracks::{PlayMode, TrackHandle, TrackResult, TrackState};
use songbird::{Call, Songbird};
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
            "Music player connected to {voice_id}, dashboard in {music_id}"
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
        let (join_tx, join_rx) = mpsc::unbounded_channel();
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
            join_tx,
            joining: false,
            last_render: None,
            retry_at: None,
            next_connect: Instant::now(),
            progress_at: Instant::now(),
            settle: None,
            wake,
        };
        let task = tokio::spawn(run(player, receiver, join_rx));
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
    handle: TrackHandle,
    children: Vec<Child>,
    logged_progress: bool,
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
    Observed(TrackState),
    Finished,
    TimedOut,
}

fn classify_track_poll(info: Result<TrackResult<TrackState>, Elapsed>) -> TrackPoll {
    match info {
        Ok(Ok(info)) if !info.playing.is_done() => TrackPoll::Observed(info),
        Ok(_) => TrackPoll::Finished,
        // a synchronous PCM read can block the mixer without ending playback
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
    /// Sender of the join task result; the actor never waits on a connection attempt.
    join_tx: mpsc::UnboundedSender<Option<Arc<AsyncMutex<Call>>>>,
    joining: bool,
    last_render: Option<Instant>,
    retry_at: Option<Instant>,
    next_connect: Instant,
    /// When the current position was last seen moving, for the stall watchdog.
    progress_at: Instant,
    /// Pause/resume effects are only visible to `get_info` after the mixer's next tick.
    settle: Option<Instant>,
    wake: Arc<Notify>,
}

async fn run(
    mut player: Player,
    mut receiver: mpsc::UnboundedReceiver<Command>,
    mut joins: mpsc::UnboundedReceiver<Option<Arc<AsyncMutex<Call>>>>,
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
                    player.end_current();
                    let _ = player.songbird.leave(player.guild).await;
                    let _ = reply.send(());
                    return;
                }
                Some(command) => player.handle(command).await,
                None => {
                    player.end_current();
                    let _ = player.songbird.leave(player.guild).await;
                    return;
                }
            },
            result = joins.recv() => player.joined(result),
            _ = wake.notified() => {}
            _ = ticker.tick() => {}
        }
        player.maintain().await;
        player.render().await;
    }
}

impl Player {
    async fn maintain(&mut self) {
        self.ensure_voice();
        self.poll_track().await;
        if self.state.current.is_none() && !self.state.queue.is_empty() {
            self.start_next().await;
        }
    }

    /// Keeps the bot in `channels.voice`; songbird reconnects on its own in between.
    fn ensure_voice(&mut self) {
        let connected = self
            .cache
            .guild(self.guild)
            .and_then(|guild| {
                guild
                    .voice_states
                    .get(&self.bot)
                    .and_then(|state| state.channel_id)
            })
            .is_some_and(|channel| channel == self.voice);
        if connected {
            self.joining = false;
            if self.call.is_none() {
                self.call = self.songbird.get(self.guild);
            }
            return;
        }

        // not in the channel: whatever is playing is not reaching anyone
        self.call = None;
        if self.state.current.is_some() {
            self.requeue_current();
            self.state.dirty = true;
        }
        if self.joining || Instant::now() < self.next_connect {
            return;
        }
        self.joining = true;
        self.next_connect = Instant::now() + RECONNECT_DELAY;
        let songbird = self.songbird.clone();
        let sender = self.join_tx.clone();
        let (guild, voice) = (self.guild, self.voice);
        tokio::spawn(async move {
            match songbird.join(guild, voice).await {
                Ok(call) => {
                    let mut handle = call.lock().await;
                    let _ = handle.deafen(true).await;
                    drop(handle);
                    let _ = sender.send(Some(call));
                }
                Err(error) => {
                    root().scope("music").error(format!(
                        "Could not join the music voice channel {voice}: {error}"
                    ));
                    let _ = sender.send(None);
                }
            }
        });
    }

    fn joined(&mut self, result: Option<Option<Arc<AsyncMutex<Call>>>>) {
        self.joining = false;
        let Some(Some(call)) = result else {
            return;
        };
        let changed = self
            .call
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, &call));
        self.call = Some(call);
        if changed {
            // a new connection starts with no tracks
            self.requeue_current();
            self.state.dirty = true;
            root()
                .scope("music")
                .info(format!("Joined the music voice channel {}", self.voice));
        }
    }

    async fn poll_track(&mut self) {
        if self.settle.is_some_and(|until| Instant::now() < until) {
            return;
        }
        let Some(current) = self.state.current.as_mut() else {
            return;
        };
        let handle = current.handle.clone();
        let info = tokio::time::timeout(TRACK_REQUEST_TIMEOUT, handle.get_info()).await;
        match classify_track_poll(info) {
            TrackPoll::Observed(info) => {
                let position = info.position.as_secs();
                let paused = !matches!(info.playing, PlayMode::Play);
                if position != self.state.position || paused {
                    self.progress_at = Instant::now();
                }
                if !current.logged_progress && !info.position.is_zero() {
                    current.logged_progress = true;
                    root().quiet_scope("music").debug(format_args!(
                        "First playback progress for #{}",
                        current.track.id
                    ));
                }
                self.state.position = position;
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
        // only play into a confirmed connection; `ensure_voice` owns reconnecting
        let Some(call) = self.call.clone() else {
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
        let handle = call.lock().await.play_input(player::input(pipeline.audio));
        root().quiet_scope("music").debug(format_args!(
            "Submitted playback pipeline for #{}",
            track.id
        ));
        root()
            .scope("music")
            .info(format!("Playing #{} {}", track.id, track.info.title));
        self.state.current = Some(Current {
            track,
            handle,
            children: pipeline.children,
            logged_progress: false,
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
            let _ = current.handle.stop();
            ytdlp::dispose(current.children);
        }
        self.state.position = 0;
        self.state.paused = false;
    }

    /// Restarts a stalled track once; a track that stalls again is dropped.
    fn restart_stalled(&mut self) {
        let Some(current) = self.state.current.take() else {
            return;
        };
        let _ = current.handle.stop();
        ytdlp::dispose(current.children);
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
            let _ = current.handle.stop();
            ytdlp::dispose(current.children);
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
                if let Some(current) = self.state.current.as_ref() {
                    let _ = current.handle.pause();
                }
                self.state.paused = paused;
                self.state.dirty = true;
                self.settle = Some(Instant::now() + SETTLE);
                let _ = reply.send(paused);
            }
            Command::Resume { reply } => {
                let resumed = self.state.current.is_some();
                if let Some(current) = self.state.current.as_ref() {
                    let _ = current.handle.play();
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
                join_tx: mpsc::unbounded_channel().0,
                joining: false,
                last_render: None,
                retry_at: None,
                next_connect: Instant::now(),
                progress_at: Instant::now(),
                settle: None,
                wake: Arc::new(Notify::new()),
            }
        }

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
    async fn elapsed_status_request_does_not_finish_playback() {
        let info = tokio::time::timeout(Duration::from_millis(1), std::future::pending()).await;
        assert!(matches!(classify_track_poll(info), TrackPoll::TimedOut));
    }

    #[test]
    fn ended_track_and_finished_handle_are_terminal() {
        let ended = TrackState {
            playing: PlayMode::End,
            ..TrackState::default()
        };
        assert!(matches!(
            classify_track_poll(Ok(Ok(ended))),
            TrackPoll::Finished
        ));
        assert!(matches!(
            classify_track_poll(Ok(Err(ControlError::Finished))),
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
