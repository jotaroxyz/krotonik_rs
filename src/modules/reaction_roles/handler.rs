//! Reaction add/remove handling.
//!
//! Port of `src/modules/reaction_roles/handler.ts`. Work is serialised per (guild, user) so
//! rapid reaction toggling cannot interleave role changes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serenity::all::{GuildId, Member, Permissions, Reaction, ReactionType, RoleId, UserId};
use serenity::cache::Cache;
use serenity::http::Http;
use tokio::sync::mpsc;

use super::emoji::parse_emoji;
use crate::logger::root;
use crate::modules::{BotContext, GatewayEvents, Module};
use crate::storage::{self, Key, ReactionRoleMessage, Value};

const DEADLINE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(30);

type QueueKey = (GuildId, UserId);

struct Job {
    reaction: Reaction,
    add: bool,
}

/// Reaction handling runs on per-(guild, user) workers: the gateway handler only enqueues, so a
/// role change never stalls other events, and jobs for one user keep their arrival order.
struct Inner {
    http: std::sync::OnceLock<Arc<Http>>,
    cache: std::sync::OnceLock<Arc<Cache>>,
    queues: Mutex<HashMap<QueueKey, mpsc::UnboundedSender<Job>>>,
}

pub struct ReactionRolesHandler {
    inner: Arc<Inner>,
}

#[derive(Clone, Copy)]
struct GuildFacts {
    role_position: u16,
    bot_highest: u16,
    bot_manages_roles: bool,
}

impl Default for ReactionRolesHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl ReactionRolesHandler {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                http: std::sync::OnceLock::new(),
                cache: std::sync::OnceLock::new(),
                queues: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn attach(&self, ctx: &BotContext) {
        let _ = self.inner.http.set(ctx.http.clone());
        let _ = self.inner.cache.set(ctx.cache.clone());
    }
}

impl Inner {
    fn http(&self) -> Option<Arc<Http>> {
        self.http.get().cloned()
    }

    fn cache(&self) -> Option<Arc<Cache>> {
        self.cache.get().cloned()
    }

    /// Enqueueing happens under the queue lock so a worker that retires cannot drop a job.
    fn enqueue(self: &Arc<Self>, reaction: &Reaction, add: bool) {
        let Some(user_id) = reaction.user_id else {
            return;
        };
        let Some(guild_id) = reaction.guild_id else {
            return;
        };
        let key: QueueKey = (guild_id, user_id);
        let mut queues = self
            .queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sender = match queues.get(&key) {
            Some(sender) => sender.clone(),
            None => {
                let (tx, rx) = mpsc::unbounded_channel();
                let worker = self.clone();
                let worker_tx = tx.clone();
                tokio::spawn(async move { worker.worker(key, rx, worker_tx).await });
                queues.insert(key, tx.clone());
                tx
            }
        };
        let _ = sender.send(Job {
            reaction: reaction.clone(),
            add,
        });
    }

    async fn worker(
        self: Arc<Self>,
        key: QueueKey,
        mut rx: mpsc::UnboundedReceiver<Job>,
        sender: mpsc::UnboundedSender<Job>,
    ) {
        loop {
            let job = match tokio::time::timeout(IDLE, rx.recv()).await {
                Ok(Some(job)) => job,
                Ok(None) => break,
                Err(_) => {
                    // retire, but re-dispatch a job that slipped in under the lock.
                    let mut queues = self
                        .queues
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if queues
                        .get(&key)
                        .is_some_and(|current| current.same_channel(&sender))
                    {
                        queues.remove(&key);
                    }
                    drop(queues);
                    if let Ok(job) = rx.try_recv() {
                        self.enqueue(&job.reaction, job.add);
                    }
                    return;
                }
            };
            if self.is_bot(key.1, &job.reaction).await {
                continue;
            }
            if let Err(error) = self.apply(&job.reaction, key.1, key.0, job.add).await {
                root().scope("reaction-roles").error_with(
                    format!("Failed to handle reaction role for {}", key.1),
                    &error,
                );
            }
        }
    }
}

impl Inner {
    async fn is_bot(&self, user_id: UserId, reaction: &Reaction) -> bool {
        if let Some(member) = &reaction.member {
            return member.user.bot;
        }
        let Some(cache) = self.cache() else {
            return false;
        };
        if let Some(user) = cache.user(user_id) {
            return user.bot;
        }
        let Some(http) = self.http() else {
            return false;
        };
        tokio::time::timeout(DEADLINE, http.get_user(user_id))
            .await
            .ok()
            .and_then(Result::ok)
            .is_some_and(|user| user.bot)
    }

    async fn apply(
        &self,
        reaction: &Reaction,
        user_id: UserId,
        guild_id: GuildId,
        add: bool,
    ) -> Result<()> {
        let Some(http) = self.http() else {
            return Ok(());
        };
        let message_id = reaction.message_id.to_string();
        let configs = match storage::get(Key::ReactionRoles).await? {
            Some(Value::ReactionRoles(messages)) => messages,
            _ => return Ok(()),
        };
        let guild_key = guild_id.to_string();
        let Some(config) = find_config(&configs, &message_id, &guild_key) else {
            return Ok(());
        };
        let reacted = parse_emoji(&reaction_emoji_string(&reaction.emoji));
        let Some(entry) = config
            .entries
            .iter()
            .find(|entry| parse_emoji(&entry.emoji).equals(&reacted))
            .cloned()
        else {
            return Ok(());
        };
        let Ok(role_raw) = entry.role_id.parse::<u64>() else {
            root().scope("reaction-roles").warn(format!(
                "Reaction role id is not a snowflake: {}",
                entry.role_id
            ));
            return Ok(());
        };
        let role_id = RoleId::new(role_raw);

        // the gateway payload usually carries the member: skip a REST round trip.
        let member = match reaction.member.as_ref() {
            Some(member) if member.user.id == user_id => member.clone(),
            _ => self.member(guild_id, user_id).await?,
        };
        let Some(facts) = self.facts(guild_id, role_id) else {
            root().scope("reaction-roles").warn(format!(
                "Reaction role not found: {role_id} (message {message_id})"
            ));
            return Ok(());
        };
        if !facts.bot_manages_roles {
            root()
                .scope("reaction-roles")
                .warn(format!("Missing ManageRoles permission in {guild_id}"));
            return Ok(());
        }
        if facts.role_position >= facts.bot_highest {
            root()
                .scope("reaction-roles")
                .warn(format!("Role hierarchy too high: {role_id} in {guild_id}"));
            return Ok(());
        }

        if add {
            http.add_member_role(guild_id, member.user.id, role_id, Some("Reaction role"))
                .await?;
        } else {
            http.remove_member_role(
                guild_id,
                member.user.id,
                role_id,
                Some("Reaction role removed"),
            )
            .await?;
        }
        root().scope("reaction-roles").debug(format!(
            "{} reaction role {role_id} for {user_id} on {message_id}",
            if add { "Added" } else { "Removed" }
        ));
        Ok(())
    }

    async fn member(&self, guild_id: GuildId, user_id: UserId) -> Result<Member> {
        let cached = {
            let cache = self.cache();
            cache.and_then(|cache| {
                cache
                    .guild(guild_id)
                    .and_then(|guild| guild.members.get(&user_id).cloned())
            })
        };
        if let Some(member) = cached {
            return Ok(member);
        }
        let http = self
            .http()
            .ok_or_else(|| anyhow::anyhow!("reaction-roles is not initialized"))?;
        let member = tokio::time::timeout(DEADLINE, guild_id.member(&http, user_id))
            .await
            .map_err(|_| anyhow::anyhow!("member lookup timed out"))??;
        Ok(member)
    }

    /// Extracts everything needed from the cache in one scoped borrow: cache guards are not
    /// `Send` and must not live across an await.
    fn facts(&self, guild_id: GuildId, role_id: RoleId) -> Option<GuildFacts> {
        let cache = self.cache()?;
        let bot_id = cache.current_user().id;
        let guild = cache.guild(guild_id)?;
        let role = guild.roles.get(&role_id)?;
        let bot = guild.members.get(&bot_id)?;
        let bot_manages_roles = manages_roles(&guild, bot);
        let bot_highest = bot
            .roles
            .iter()
            .filter_map(|role_id| guild.roles.get(role_id))
            .map(|role| role.position)
            .max()
            .unwrap_or(0);
        Some(GuildFacts {
            role_position: role.position,
            bot_highest,
            bot_manages_roles,
        })
    }
}

fn manages_roles(guild: &serenity::all::Guild, member: &Member) -> bool {
    if guild.owner_id == member.user.id {
        return true;
    }
    let everyone = guild.roles.get(&RoleId::new(guild.id.get()));
    let member_roles = member
        .roles
        .iter()
        .filter_map(|role_id| guild.roles.get(role_id));
    everyone.into_iter().chain(member_roles).any(|role| {
        role.permissions.contains(Permissions::MANAGE_ROLES)
            || role.permissions.contains(Permissions::ADMINISTRATOR)
    })
}

fn find_config<'a>(
    configs: &'a [ReactionRoleMessage],
    message_id: &str,
    guild_id: &str,
) -> Option<&'a ReactionRoleMessage> {
    configs
        .iter()
        .find(|config| config.message_id == message_id && config.guild_id == guild_id)
}

fn reaction_emoji_string(emoji: &ReactionType) -> String {
    match emoji {
        ReactionType::Unicode(value) => value.clone(),
        ReactionType::Custom { animated, id, name } => format!(
            "<{}:{}:{id}>",
            if *animated { "a" } else { "" },
            name.clone().unwrap_or_default()
        ),
        _ => String::new(),
    }
}

#[serenity::async_trait]
impl GatewayEvents for ReactionRolesHandler {
    async fn reaction_add(&self, reaction: &Reaction) {
        self.inner.enqueue(reaction, true);
    }

    async fn reaction_remove(&self, reaction: &Reaction) {
        self.inner.enqueue(reaction, false);
    }
}

/// Module wrapper: subscribes the handler to gateway reaction events.
pub struct ReactionRolesModule {
    pub handler: Arc<ReactionRolesHandler>,
}

#[serenity::async_trait]
impl Module for ReactionRolesModule {
    fn name(&self) -> &'static str {
        "reaction-roles"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["storage"]
    }

    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        self.handler.attach(ctx);
        ctx.app.subscribe(self.handler.clone()).await;
        root()
            .scope("reaction-roles")
            .info("Reaction roles module initialized");
        Ok(())
    }

    async fn shutdown(&self, ctx: &BotContext) -> Result<()> {
        let hook: Arc<dyn GatewayEvents> = self.handler.clone();
        ctx.app.unsubscribe(&hook).await;
        root()
            .scope("reaction-roles")
            .info("Reaction roles module shut down");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_configuration_by_message_and_guild() {
        let config = ReactionRoleMessage {
            id: "rr_1".into(),
            message_id: "8".into(),
            channel_id: "2".into(),
            guild_id: "1".into(),
            title: "title".into(),
            entries: Vec::new(),
            created_at: 0,
            updated_at: 0,
            created_by: "9".into(),
        };
        let configs = vec![config];
        assert!(find_config(&configs, "8", "1").is_some());
        assert!(find_config(&configs, "8", "2").is_none());
        assert!(find_config(&configs, "9", "1").is_none());
    }

    #[test]
    fn emoji_strings_round_trip() {
        assert_eq!(
            reaction_emoji_string(&ReactionType::Unicode("😭".into())),
            "😭"
        );
        assert_eq!(
            reaction_emoji_string(&ReactionType::Custom {
                animated: true,
                id: serenity::all::EmojiId::new(123456789012345678),
                name: Some("spin".into()),
            }),
            "<a:spin:123456789012345678>"
        );
    }
}
