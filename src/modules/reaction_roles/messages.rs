//! Persistence helpers for reaction role configurations.
//!
//! Mirrors `src/modules/reaction_roles/messages.ts`: duplicate message ids are rejected,
//! updates keep the immutable identity fields and refresh `updatedAt`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage::{self, Key, ReactionRoleMessage, Value};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// `rr_<epoch_ms>_<7 base36 chars>`, same shape as the TypeScript generator.
pub fn generate_config_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = now_ms().max(0) as u64;
    let mut value = COUNTER.fetch_add(1, Ordering::Relaxed)
        ^ millis
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
    // xorshift64 for a 7-char suffix
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut suffix = String::with_capacity(7);
    for _ in 0..7 {
        suffix.push(alphabet[(value % 36) as usize] as char);
        value /= 36;
    }
    format!("rr_{millis}_{suffix}")
}

fn messages_of(value: Option<&Value>) -> Vec<ReactionRoleMessage> {
    match value {
        Some(Value::ReactionRoles(messages)) => messages.clone(),
        _ => Vec::new(),
    }
}

/// Appends a configuration. Duplicated `id` or `messageId` is rejected.
pub async fn add_message(record: ReactionRoleMessage) -> Result<bool, String> {
    let mut duplicate = false;
    let stored = storage::update(Key::ReactionRoles, |current| {
        let mut messages = messages_of(current);
        if messages
            .iter()
            .any(|message| message.id == record.id || message.message_id == record.message_id)
        {
            duplicate = true;
            return Value::ReactionRoles(messages);
        }
        messages.push(record.clone());
        Value::ReactionRoles(messages)
    })
    .await
    .map_err(|error| error.to_string())?;
    if duplicate {
        return Err("Reaction role message already exists".into());
    }
    Ok(stored)
}

/// Applies `updater` to one configuration. Identity fields are restored and `updatedAt`
/// is refreshed. Returns `Ok(None)` when no matching configuration exists.
pub async fn update_message<F>(
    id: &str,
    guild_id: &str,
    updater: F,
) -> Result<Option<ReactionRoleMessage>, String>
where
    F: FnOnce(&ReactionRoleMessage) -> Result<ReactionRoleMessage, String>,
{
    let mut committed: Option<ReactionRoleMessage> = None;
    let mut failure: Option<String> = None;
    let stored = storage::update(Key::ReactionRoles, |current| {
        let mut messages = messages_of(current);
        let Some(index) = messages
            .iter()
            .position(|message| message.id == id && message.guild_id == guild_id)
        else {
            return Value::ReactionRoles(messages);
        };
        let existing = messages[index].clone();
        match updater(&existing) {
            Ok(mut updated) => {
                updated.id = existing.id;
                updated.guild_id = existing.guild_id;
                updated.channel_id = existing.channel_id;
                updated.message_id = existing.message_id;
                updated.created_at = existing.created_at;
                updated.created_by = existing.created_by;
                updated.updated_at = now_ms();
                committed = Some(updated.clone());
                messages[index] = updated;
            }
            Err(error) => failure = Some(error),
        }
        Value::ReactionRoles(messages)
    })
    .await
    .map_err(|error| error.to_string())?;
    if let Some(error) = failure {
        return Err(error);
    }
    if !stored {
        return Err(format!("Failed to update reaction role message: {id}"));
    }
    Ok(committed)
}

/// Removes one configuration and returns it.
pub async fn remove_message(
    id: &str,
    guild_id: &str,
) -> Result<Option<ReactionRoleMessage>, String> {
    let mut removed = None;
    let stored = storage::update(Key::ReactionRoles, |current| {
        let mut messages = messages_of(current);
        if let Some(index) = messages
            .iter()
            .position(|message| message.id == id && message.guild_id == guild_id)
        {
            removed = Some(messages.remove(index));
        }
        Value::ReactionRoles(messages)
    })
    .await
    .map_err(|error| error.to_string())?;
    if !stored {
        return Err(format!("Failed to delete reaction role: {id}"));
    }
    Ok(removed)
}

/// All configurations for a guild.
pub async fn guild_messages(guild_id: &str) -> Result<Vec<ReactionRoleMessage>, String> {
    match storage::get(Key::ReactionRoles)
        .await
        .map_err(|error| error.to_string())?
    {
        Some(Value::ReactionRoles(messages)) => Ok(messages
            .into_iter()
            .filter(|message| message.guild_id == guild_id)
            .collect()),
        _ => Ok(Vec::new()),
    }
}
