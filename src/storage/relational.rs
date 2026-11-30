//! Row mapping for the shared schema (`src/prisma/schema.prisma` in the TypeScript bot).
//!
//! `StorageKey` owns every dataset; children cascade on delete, which is why replacement
//! deletes the key row before reinserting.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use sqlx::{MySql, Row, Transaction};

use super::model::{
    Key, LevelSystemData, LevelTotals, ReactionRoleEntry, ReactionRoleMessage, Value,
};

type Tx<'a> = Transaction<'a, MySql>;

fn map_read_sql(key: Key) -> &'static str {
    match key {
        Key::Channels => {
            "SELECT `name`, `value` FROM `ChannelConfig` WHERE `key` = ? ORDER BY `position` ASC"
        }
        Key::Roles => {
            "SELECT `name`, `value` FROM `RoleConfig` WHERE `key` = ? ORDER BY `position` ASC"
        }
        Key::Google => {
            "SELECT `name`, `value` FROM `GoogleFolder` WHERE `key` = ? ORDER BY `position` ASC"
        }
        _ => unreachable!("not a map dataset"),
    }
}

fn map_insert_sql(key: Key) -> &'static str {
    match key {
        Key::Channels => {
            "INSERT INTO `ChannelConfig` (`key`, `position`, `name`, `value`) VALUES (?, ?, ?, ?)"
        }
        Key::Roles => {
            "INSERT INTO `RoleConfig` (`key`, `position`, `name`, `value`) VALUES (?, ?, ?, ?)"
        }
        Key::Google => {
            "INSERT INTO `GoogleFolder` (`key`, `position`, `name`, `value`) VALUES (?, ?, ?, ?)"
        }
        _ => unreachable!("not a map dataset"),
    }
}

async fn exists(tx: &mut Tx<'_>, key: Key) -> Result<bool, sqlx::Error> {
    let row = sqlx::query("SELECT 1 FROM `StorageKey` WHERE `name` = ? LIMIT 1")
        .bind(key.as_str())
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

pub async fn read(tx: &mut Tx<'_>, key: Key) -> Result<Option<Value>, sqlx::Error> {
    if !exists(tx, key).await? {
        return Ok(None);
    }
    Ok(Some(match key {
        Key::Channels | Key::Roles | Key::Google => {
            let rows = sqlx::query(map_read_sql(key))
                .bind(key.as_str())
                .fetch_all(&mut **tx)
                .await?;
            let mut map = IndexMap::new();
            for row in rows {
                map.insert(
                    row.try_get::<String, _>("name")?,
                    row.try_get::<String, _>("value")?,
                );
            }
            Value::Map(map)
        }
        Key::ReactionRoles => {
            let rows = sqlx::query(
                "SELECT `position`, `id`, `messageId`, `channelId`, `guildId`, `title`, `createdAt`, `updatedAt`, `createdBy` \
                 FROM `ReactionMessage` WHERE `key` = ? ORDER BY `position` ASC",
            )
            .bind(key.as_str())
            .fetch_all(&mut **tx)
            .await?;

            let mut messages = Vec::with_capacity(rows.len());
            for row in rows {
                let position = row.try_get::<i32, _>("position")?;
                let entries = sqlx::query(
                    "SELECT `emoji`, `roleId`, `emojiId`, `emojiName`, `emojiAnimated` \
                     FROM `ReactionEntry` WHERE `key` = ? AND `messagePosition` = ? ORDER BY `position` ASC",
                )
                .bind(key.as_str())
                .bind(position)
                .fetch_all(&mut **tx)
                .await?;
                let entries = entries
                    .into_iter()
                    .map(|entry| {
                        Ok(ReactionRoleEntry {
                            emoji: entry.try_get("emoji")?,
                            role_id: entry.try_get("roleId")?,
                            emoji_id: entry.try_get("emojiId")?,
                            emoji_name: entry.try_get("emojiName")?,
                            emoji_animated: entry.try_get("emojiAnimated")?,
                        })
                    })
                    .collect::<Result<Vec<_>, sqlx::Error>>()?;

                messages.push(ReactionRoleMessage {
                    id: row.try_get("id")?,
                    message_id: row.try_get("messageId")?,
                    channel_id: row.try_get("channelId")?,
                    guild_id: row.try_get("guildId")?,
                    title: row.try_get("title")?,
                    created_at: row.try_get("createdAt")?,
                    updated_at: row.try_get("updatedAt")?,
                    created_by: row.try_get("createdBy")?,
                    entries,
                });
            }
            Value::ReactionRoles(messages)
        }
        Key::LevelSystem => {
            let identity = sqlx::query(
                "SELECT `guildId`, `channelId`, `messageId`, `creationPending` \
                 FROM `LevelIdentity` WHERE `key` = ? LIMIT 1",
            )
            .bind(key.as_str())
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

            let users = sqlx::query(
                "SELECT `userId`, `xp`, `voiceMinutes` FROM `LevelUser` WHERE `key` = ?",
            )
            .bind(key.as_str())
            .fetch_all(&mut **tx)
            .await?;

            let mut totals = BTreeMap::new();
            for user in users {
                totals.insert(
                    user.try_get::<String, _>("userId")?,
                    LevelTotals {
                        xp: user.try_get("xp")?,
                        voice_minutes: user.try_get("voiceMinutes")?,
                    },
                );
            }

            Value::Level(LevelSystemData {
                guild_id: identity.try_get("guildId")?,
                channel_id: identity.try_get("channelId")?,
                message_id: identity.try_get("messageId")?,
                creation_pending: identity
                    .try_get::<Option<bool>, _>("creationPending")?
                    .unwrap_or(false),
                totals,
            })
        }
    }))
}

pub async fn erase(tx: &mut Tx<'_>, key: Key) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM `StorageKey` WHERE `name` = ?")
        .bind(key.as_str())
        .execute(&mut **tx)
        .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn replace(tx: &mut Tx<'_>, key: Key, value: &Value) -> Result<(), sqlx::Error> {
    erase(tx, key).await?;
    sqlx::query("INSERT INTO `StorageKey` (`name`) VALUES (?)")
        .bind(key.as_str())
        .execute(&mut **tx)
        .await?;

    match value {
        Value::Map(map) => {
            for (position, (name, value)) in map.iter().enumerate() {
                sqlx::query(map_insert_sql(key))
                    .bind(key.as_str())
                    .bind(position as i32)
                    .bind(name)
                    .bind(value)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        Value::ReactionRoles(messages) => {
            for (position, message) in messages.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO `ReactionMessage` \
                     (`key`, `position`, `id`, `messageId`, `channelId`, `guildId`, `title`, `createdAt`, `updatedAt`, `createdBy`) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(key.as_str())
                .bind(position as i32)
                .bind(&message.id)
                .bind(&message.message_id)
                .bind(&message.channel_id)
                .bind(&message.guild_id)
                .bind(&message.title)
                .bind(message.created_at)
                .bind(message.updated_at)
                .bind(&message.created_by)
                .execute(&mut **tx)
                .await?;

                for (entry_position, entry) in message.entries.iter().enumerate() {
                    sqlx::query(
                        "INSERT INTO `ReactionEntry` \
                         (`key`, `messagePosition`, `position`, `emoji`, `roleId`, `emojiId`, `emojiName`, `emojiAnimated`) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(key.as_str())
                    .bind(position as i32)
                    .bind(entry_position as i32)
                    .bind(&entry.emoji)
                    .bind(&entry.role_id)
                    .bind(&entry.emoji_id)
                    .bind(&entry.emoji_name)
                    .bind(entry.emoji_animated)
                    .execute(&mut **tx)
                    .await?;
                }
            }
        }
        Value::Level(level) => {
            sqlx::query(
                "INSERT INTO `LevelIdentity` (`key`, `guildId`, `channelId`, `messageId`, `creationPending`) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(key.as_str())
            .bind(&level.guild_id)
            .bind(&level.channel_id)
            .bind(&level.message_id)
            .bind(level.creation_pending.then_some(true))
            .execute(&mut **tx)
            .await?;

            for (user_id, totals) in &level.totals {
                sqlx::query(
                    "INSERT INTO `LevelUser` (`key`, `userId`, `xp`, `voiceMinutes`) VALUES (?, ?, ?, ?)",
                )
                .bind(key.as_str())
                .bind(user_id)
                .bind(&totals.xp)
                .bind(&totals.voice_minutes)
                .execute(&mut **tx)
                .await?;
            }
        }
    }
    Ok(())
}
