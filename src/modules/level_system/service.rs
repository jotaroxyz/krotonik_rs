//! Live activity tracking and the scoreboard message.
//!
//! Port of `src/modules/level_system/service.ts`. The durable scoreboard guard is preserved:
//! the message is only created after `creationPending` is persisted, and a failed or timed-out
//! creation keeps the flag so the operator can reconcile instead of silently duplicating the
//! scoreboard.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use chrono::Local;
use num_bigint::BigUint;
use serenity::all::{
    Channel, ChannelId, ChannelType, CreateAllowedMentions, CreateEmbed, CreateMessage,
    EditMessage, EmojiId, GuildChannel, GuildId, Message, MessageId, Permissions, ReactionType,
    UserId, VoiceState,
};
use serenity::cache::Cache;
use serenity::http::{Http, HttpError};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use super::state::{
    ActivityTotals, LevelProfile, activity_footer, load_data, render_scoreboard, valid_id,
};
use crate::discord;
use crate::logger::root;
use crate::modules::{BotContext, GatewayEvents, Module};
use crate::storage::{self, Key, LevelTotals, Value};

const TICK: Duration = Duration::from_secs(60);
const NOTIFICATION_QUEUE: usize = 16;
const LEVEL_UP_EMOJI: u64 = 1_569_464_706_471_821_383;

const RECOVERY: &str = "Scoreboard creation uncertain: stop the bot, inspect channels.scoreboard, set level_system.messageId to the bot message and remove creationPending; clear pending without an ID only after confirming absence and no send remains in flight";

struct Notification {
    message: Message,
    level: BigUint,
}

struct Inner {
    stopped: bool,
    initialized: bool,
    guild: Option<GuildId>,
    destination: Option<ChannelId>,
    activity: Option<ActivityTotals>,
    /// Serialized snapshot, used to skip redundant writes.
    saved: String,
    notifications: VecDeque<Notification>,
    resolving: HashSet<UserId>,
}

pub struct LevelSystem {
    /// `GUILD_ID` from configuration; the destination channel must belong to it when set.
    guild_id: Option<String>,
    http: std::sync::OnceLock<Arc<Http>>,
    cache: std::sync::OnceLock<Arc<Cache>>,
    bot_id: std::sync::OnceLock<UserId>,
    inner: Mutex<Inner>,
    tick_lock: AsyncMutex<()>,
    stop: Notify,
    work: Notify,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl LevelSystem {
    pub fn new(guild_id: Option<String>) -> Self {
        Self {
            guild_id,
            http: std::sync::OnceLock::new(),
            cache: std::sync::OnceLock::new(),
            bot_id: std::sync::OnceLock::new(),
            inner: Mutex::new(Inner {
                stopped: false,
                initialized: false,
                guild: None,
                destination: None,
                activity: None,
                saved: String::new(),
                notifications: VecDeque::new(),
                resolving: HashSet::new(),
            }),
            tick_lock: AsyncMutex::new(()),
            stop: Notify::new(),
            work: Notify::new(),
            tasks: Mutex::new(Vec::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn stopped(&self) -> bool {
        self.lock().stopped
    }

    fn http(&self) -> Result<Arc<Http>> {
        self.http
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("level_system is not initialized"))
    }

    fn creation_pending(&self) -> bool {
        self.lock()
            .activity
            .as_ref()
            .is_some_and(|activity| activity.data.creation_pending)
    }

    fn set_creation_pending(&self, pending: bool) {
        if let Some(activity) = self.lock().activity.as_mut() {
            activity.data.creation_pending = pending;
        }
    }

    /// Validates the destination, permission set and stored dataset, then starts the ticker.
    pub async fn initialize(self: &Arc<Self>, ctx: &BotContext) -> Result<()> {
        {
            let inner = self.lock();
            if inner.stopped || inner.initialized {
                bail!("level_system already initialized or stopped");
            }
        }
        let http = ctx.http.clone();
        let _ = self.http.set(http.clone());
        let _ = self.cache.set(ctx.cache.clone());
        let _ = self.bot_id.set(ctx.cache.current_user().id);

        let channels = storage::map(Key::Channels).await?;
        let scoreboard = channels.get("scoreboard").cloned().unwrap_or_default();
        if !valid_id(&scoreboard) {
            bail!("channels.scoreboard must be configured");
        }
        if channels.get("music") == Some(&scoreboard) {
            bail!("channels.scoreboard must be distinct from channels.music");
        }
        let channel_id = scoreboard
            .parse::<u64>()
            .map_err(|_| anyhow!("channels.scoreboard must be a snowflake"))?;

        let channel = tokio::time::timeout(
            discord::REST_DEADLINE,
            ChannelId::new(channel_id).to_channel(&http),
        )
        .await
        .map_err(|_| anyhow!("channels.scoreboard lookup timed out"))??;
        let Channel::Guild(channel) = channel else {
            bail!("channels.scoreboard must be a guild text channel");
        };
        if channel.kind != ChannelType::Text {
            bail!("channels.scoreboard must be a guild text channel");
        }
        if let Some(guild_id) = &self.guild_id
            && channel.guild_id.to_string() != *guild_id
        {
            bail!("channels.scoreboard must be in the configured guild");
        }
        self.check_permissions(ctx, &channel).await?;

        let stored = match storage::get(Key::LevelSystem).await? {
            Some(Value::Level(data)) => Some(data),
            _ => None,
        };
        let data = load_data(stored.as_ref(), &channel.guild_id.to_string(), &scoreboard)?;
        let saved = stored
            .as_ref()
            .and_then(|data| serde_json::to_string(data).ok())
            .unwrap_or_default();

        let pending_without_id = data.creation_pending && data.message_id.is_none();
        {
            let mut inner = self.lock();
            inner.guild = Some(channel.guild_id);
            inner.destination = Some(channel.id);
            inner.activity = Some(ActivityTotals::new(data));
            inner.saved = saved;
            inner.initialized = true;
        }
        if pending_without_id {
            root().scope("level_system").warn(RECOVERY);
        }

        ctx.app.subscribe(self.clone()).await;
        self.reconcile_all().await;
        self.tick().await;

        let ticker = {
            let service = self.clone();
            tokio::spawn(async move { service.ticker().await })
        };
        let notifier = {
            let service = self.clone();
            tokio::spawn(async move { service.notifier().await })
        };
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.push(ticker);
        tasks.push(notifier);
        Ok(())
    }

    async fn check_permissions(&self, ctx: &BotContext, channel: &GuildChannel) -> Result<()> {
        let bot_id = ctx.cache.current_user().id;
        // cache guards are not Send: extract owned data in a scope, never across an await.
        let cached_member = {
            let Some(guild) = ctx.cache.guild(channel.guild_id) else {
                root()
                    .scope("level_system")
                    .warn("Guild is not cached; skipping the scoreboard permission pre-check");
                return Ok(());
            };
            guild.members.get(&bot_id).cloned()
        };
        let member = match cached_member {
            Some(member) => member,
            None => tokio::time::timeout(
                discord::REST_DEADLINE,
                channel.guild_id.member(&ctx.http, bot_id),
            )
            .await
            .map_err(|_| anyhow!("member lookup timed out"))??,
        };
        let permissions = {
            let Some(guild) = ctx.cache.guild(channel.guild_id) else {
                return Ok(());
            };
            guild.user_permissions_in(channel, &member)
        };
        let required = Permissions::VIEW_CHANNEL
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::SEND_MESSAGES
            | Permissions::EMBED_LINKS;
        if !permissions.contains(required) {
            bail!(
                "Missing scoreboard permissions (view channel, read message history, send messages, embed links)"
            );
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        {
            let mut inner = self.lock();
            if inner.stopped {
                return;
            }
            inner.stopped = true;
            inner.notifications.clear();
        }
        self.stop.notify_waiters();
        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        for mut handle in handles {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut handle).await;
            handle.abort();
        }
        // wait for an in-flight tick so its transaction is not abandoned mid-flight.
        let _ = tokio::time::timeout(Duration::from_secs(5), self.tick_lock.lock()).await;
        if let Some(activity) = self.lock().activity.as_mut() {
            activity.stop(Instant::now());
        }
        self.save().await;
        self.lock().initialized = false;
    }

    pub fn profile(&self, guild_id: Option<GuildId>, user_id: UserId) -> Option<LevelProfile> {
        let mut inner = self.lock();
        if inner.stopped || !inner.initialized || guild_id != inner.guild {
            return None;
        }
        inner
            .activity
            .as_mut()
            .map(|activity| activity.profile(&user_id.to_string(), Instant::now()))
    }

    async fn save(&self) -> bool {
        let Some(data) = self
            .lock()
            .activity
            .as_ref()
            .map(|activity| activity.data.clone())
        else {
            return false;
        };
        let serialized = serde_json::to_string(&data).unwrap_or_default();
        if serialized == self.lock().saved {
            return true;
        }
        match storage::set(Key::LevelSystem, Value::Level(data)).await {
            Ok(true) => {
                self.lock().saved = serialized;
                true
            }
            Ok(false) => {
                root()
                    .scope("level_system")
                    .error("Could not save totals; retrying on next tick");
                false
            }
            Err(error) => {
                root()
                    .scope("level_system")
                    .error_with("Could not save totals; retrying on next tick", error);
                false
            }
        }
    }

    async fn scoreboard(&self) -> Result<()> {
        let (destination, data) = {
            let inner = self.lock();
            if inner.stopped {
                return Ok(());
            }
            let Some(destination) = inner.destination else {
                return Ok(());
            };
            let Some(data) = inner
                .activity
                .as_ref()
                .map(|activity| activity.data.clone())
            else {
                return Ok(());
            };
            (destination, data)
        };
        let http = self.http()?;
        let bot_id = self
            .bot_id
            .get()
            .copied()
            .ok_or_else(|| anyhow!("level_system is not initialized"))?;
        let embed = scoreboard_embed(&data.totals);

        if let Some(message_id) = &data.message_id {
            let message_id = message_id
                .parse::<u64>()
                .map_err(|_| anyhow!("level_system.messageId is not a snowflake"))?;
            let fetched = tokio::time::timeout(
                discord::REST_DEADLINE,
                destination.message(&http, MessageId::new(message_id)),
            )
            .await;
            match fetched {
                Ok(Ok(mut message)) => {
                    if self.stopped() {
                        return Ok(());
                    }
                    if message.author.id != bot_id {
                        bail!("Canonical scoreboard message is not owned by this bot");
                    }
                    tokio::time::timeout(
                        discord::REST_DEADLINE,
                        message.edit(&http, EditMessage::new().content("").embed(embed)),
                    )
                    .await
                    .map_err(|_| anyhow!("scoreboard edit timed out"))??;
                    return Ok(());
                }
                Ok(Err(error)) if is_unknown_message(&error) => {
                    if self.stopped() {
                        return Ok(());
                    }
                    self.clear_message_id();
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => return Err(anyhow!("scoreboard fetch timed out")),
            }
        }

        if self.stopped() || self.creation_pending() {
            return Ok(());
        }
        self.set_creation_pending(true);
        if !self.save().await {
            self.set_creation_pending(false);
            return Ok(());
        }
        if self.stopped() {
            return Ok(());
        }

        let sent = tokio::time::timeout(
            discord::REST_DEADLINE,
            destination.send_message(
                &http,
                CreateMessage::new()
                    .embed(embed)
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await;
        match sent {
            Ok(Ok(message)) => {
                if !self.stopped() {
                    if let Some(activity) = self.lock().activity.as_mut() {
                        activity.data.message_id = Some(message.id.to_string());
                    }
                    self.set_creation_pending(false);
                }
            }
            Ok(Err(error)) => {
                if !self.stopped() && rejected_creation(&error) {
                    self.set_creation_pending(false);
                }
                self.save().await;
                if !self.stopped() {
                    root().scope("level_system").warn(RECOVERY);
                }
                return Err(error.into());
            }
            Err(_) => {
                // the send may still land: keep the durable guard and say so.
                self.save().await;
                if !self.stopped() {
                    root().scope("level_system").warn(RECOVERY);
                }
                return Err(anyhow!("scoreboard creation timed out"));
            }
        }
        self.save().await;
        Ok(())
    }

    fn clear_message_id(&self) {
        if let Some(activity) = self.lock().activity.as_mut() {
            activity.data.message_id = None;
        }
    }

    /// Settles totals, persists them and refreshes the scoreboard. Serialized by a lock so
    /// concurrent callers cannot interleave writes.
    pub async fn tick(&self) {
        let _guard = self.tick_lock.lock().await;
        {
            let mut inner = self.lock();
            if inner.stopped || !inner.initialized {
                return;
            }
            if let Some(activity) = inner.activity.as_mut() {
                activity.settle_all(Instant::now());
            }
        }
        self.save().await;
        if self.stopped() {
            return;
        }
        if let Err(error) = self.scoreboard().await {
            root()
                .scope("level_system")
                .warn_with("Could not update scoreboard", &error);
        }
    }

    async fn ticker(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.stop.notified() => return,
                _ = tokio::time::sleep(TICK) => {
                    if self.stopped() { return }
                    self.reconcile_all().await;
                    self.tick().await;
                }
            }
        }
    }

    async fn notifier(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.stop.notified() => return,
                _ = self.work.notified() => {}
            }
            loop {
                let next = {
                    let mut inner = self.lock();
                    if inner.stopped {
                        return;
                    }
                    inner.notifications.pop_front()
                };
                let Some(notification) = next else {
                    break;
                };
                self.deliver(&notification).await;
            }
        }
    }

    async fn deliver(&self, notification: &Notification) {
        let Ok(http) = self.http() else {
            return;
        };
        let emoji = ReactionType::Custom {
            animated: false,
            id: EmojiId::new(LEVEL_UP_EMOJI),
            name: Some("level_up".into()),
        };
        match tokio::time::timeout(
            discord::REST_DEADLINE,
            notification.message.react(&http, emoji),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                if !self.stopped() {
                    root()
                        .scope("level_system")
                        .warn_with("Could not send level-up reaction", &error);
                }
            }
            Err(_) => {
                if !self.stopped() {
                    root()
                        .scope("level_system")
                        .warn("Could not send level-up reaction: deadline exceeded");
                }
            }
        }

        let text = format!("You leveled up to level {}!", notification.level);
        let dm = tokio::time::timeout(
            discord::REST_DEADLINE,
            notification.message.author.create_dm_channel(&http),
        )
        .await;
        let Ok(Ok(dm)) = dm else {
            if !self.stopped() {
                root()
                    .scope("level_system")
                    .debug("Could not open a level-up DM channel");
            }
            return;
        };
        match tokio::time::timeout(
            discord::REST_DEADLINE,
            dm.id
                .send_message(&http, CreateMessage::new().content(text)),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                if !self.stopped() {
                    root()
                        .scope("level_system")
                        .debug(format!("Could not send level-up DM: {error}"));
                }
            }
            Err(_) => {
                if !self.stopped() {
                    root()
                        .scope("level_system")
                        .debug("Could not send level-up DM: deadline exceeded");
                }
            }
        }
    }

    fn queue_notification(&self, notification: Notification) {
        {
            let mut inner = self.lock();
            if inner.stopped {
                return;
            }
            if inner.notifications.len() >= NOTIFICATION_QUEUE {
                root()
                    .scope("level_system")
                    .warn("Level-up notification queue full; dropping notification");
                return;
            }
            inner.notifications.push_back(notification);
        }
        self.work.notify_one();
    }

    async fn reconcile_all(&self) {
        let Some(cache) = self.cache.get().cloned() else {
            return;
        };
        let Some(guild) = self.lock().guild else {
            return;
        };
        let ids: Vec<UserId> = cache
            .guild(guild)
            .map(|cached| cached.voice_states.keys().copied().collect())
            .unwrap_or_default();
        for id in ids {
            self.reconcile(id).await;
        }
    }

    async fn reconcile(&self, user_id: UserId) {
        if self.stopped() {
            return;
        }
        let Some(cache) = self.cache.get().cloned() else {
            return;
        };
        let Some(guild) = self.lock().guild else {
            return;
        };
        let state = cache
            .guild(guild)
            .and_then(|cached| cached.voice_states.get(&user_id).cloned());
        let Some(state) = state else {
            self.set_voice(user_id, false);
            return;
        };
        if state.channel_id.is_none() {
            self.set_voice(user_id, false);
            return;
        }
        if let Some(member) = state.member.as_ref() {
            self.set_voice(user_id, !member.user.bot);
            return;
        }
        if let Some(member) = cache
            .guild(guild)
            .and_then(|cached| cached.members.get(&user_id).cloned())
        {
            self.set_voice(user_id, !member.user.bot);
            return;
        }

        // unknown identity: treat as absent until resolved, then re-check presence.
        self.set_voice(user_id, false);
        {
            let mut inner = self.lock();
            if !inner.resolving.insert(user_id) {
                return;
            }
        }
        let Ok(http) = self.http() else {
            self.lock().resolving.remove(&user_id);
            return;
        };
        let fetched =
            tokio::time::timeout(discord::REST_DEADLINE, guild.member(&http, user_id)).await;
        let still_present = cache
            .guild(guild)
            .and_then(|cached| {
                cached
                    .voice_states
                    .get(&user_id)
                    .map(|state| state.channel_id.is_some())
            })
            .unwrap_or(false);
        match fetched {
            Ok(Ok(member)) if still_present && !self.stopped() => {
                self.set_voice(user_id, !member.user.bot)
            }
            Ok(Err(error)) if !self.stopped() => {
                root()
                    .scope("level_system")
                    .warn_with(format!("Could not identify voice member {user_id}"), &error);
            }
            _ => {}
        }
        self.lock().resolving.remove(&user_id);
    }

    fn set_voice(&self, user_id: UserId, present: bool) {
        let mut inner = self.lock();
        if inner.stopped {
            return;
        }
        if let Some(activity) = inner.activity.as_mut() {
            activity.voice(&user_id.to_string(), present, Instant::now());
        }
    }
}

#[serenity::async_trait]
impl GatewayEvents for LevelSystem {
    async fn message(&self, message: &Message) {
        if self.stopped() || message.author.bot {
            return;
        }
        let guild = self.lock().guild;
        if message.guild_id.is_none() || message.guild_id != guild {
            return;
        }
        let level = {
            let mut inner = self.lock();
            let now = Instant::now();
            inner.activity.as_mut().and_then(|activity| {
                activity.message(
                    &message.author.id.to_string(),
                    message.content.encode_utf16().count(),
                    now,
                )
            })
        };
        if let Some(level) = level {
            self.queue_notification(Notification {
                message: message.clone(),
                level,
            });
        }
    }

    async fn voice_state_update(&self, _old: Option<&VoiceState>, new: &VoiceState) {
        if self.stopped() || new.guild_id != self.lock().guild {
            return;
        }
        self.reconcile(new.user_id).await;
    }
}

/// Module wrapper: registers the service on the event bus and exposes it to commands.
pub struct LevelModule {
    pub service: Arc<LevelSystem>,
}

#[serenity::async_trait]
impl Module for LevelModule {
    fn name(&self) -> &'static str {
        "level_system"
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
        self.service.initialize(ctx).await?;
        ctx.app.provide(self.service.clone()).await;
        Ok(())
    }

    async fn shutdown(&self, ctx: &BotContext) -> Result<()> {
        let hook: Arc<dyn GatewayEvents> = self.service.clone();
        ctx.app.unsubscribe(&hook).await;
        self.service.shutdown().await;
        Ok(())
    }
}

fn scoreboard_embed(totals: &BTreeMap<String, LevelTotals>) -> CreateEmbed {
    let [xp, voice] = render_scoreboard(totals);
    CreateEmbed::new()
        .color(0x000080u32)
        .title("Leaderboard")
        .field(xp.0, xp.1, false)
        .field(voice.0, voice.1, false)
        .footer(discord::owner_footer(activity_footer(Local::now())))
}

fn is_unknown_message(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(HttpError::UnsuccessfulRequest(response)) if response.error.code == 10008
    )
}

fn rejected_creation(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(HttpError::UnsuccessfulRequest(response))
            if response.status_code.is_client_error()
                && matches!(response.error.code, 50001 | 50013 | 50035 | 50006)
    )
}
