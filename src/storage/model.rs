use std::collections::BTreeMap;
use std::fmt;

use indexmap::IndexMap;

/// Storage datasets. The keys and the MariaDB schema are shared with the TypeScript bot,
/// so both implementations can run against the same database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Channels,
    Roles,
    Google,
    ReactionRoles,
    LevelSystem,
}

impl Key {
    pub const ALL: [Self; 5] = [
        Self::Channels,
        Self::Roles,
        Self::Google,
        Self::ReactionRoles,
        Self::LevelSystem,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Channels => "channels",
            Self::Roles => "roles",
            Self::Google => "google",
            Self::ReactionRoles => "reaction_roles",
            Self::LevelSystem => "level_system",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionRoleEntry {
    pub emoji: String,
    pub role_id: String,
    pub emoji_id: Option<String>,
    pub emoji_name: Option<String>,
    pub emoji_animated: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionRoleMessage {
    pub id: String,
    pub message_id: String,
    pub channel_id: String,
    pub guild_id: String,
    pub title: String,
    pub entries: Vec<ReactionRoleEntry>,
    pub created_at: i64,
    pub updated_at: i64,
    pub created_by: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LevelTotals {
    pub xp: String,
    pub voice_minutes: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LevelSystemData {
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: Option<String>,
    pub creation_pending: bool,
    /// Discord user id -> totals. Kept as decimal strings to preserve arbitrary precision
    /// and the existing on-disk representation.
    pub totals: BTreeMap<String, LevelTotals>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// `channels`, `roles` and `google`: name -> id, in stored `position` order.
    Map(IndexMap<String, String>),
    ReactionRoles(Vec<ReactionRoleMessage>),
    Level(LevelSystemData),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidData;

impl fmt::Display for InvalidData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invalid storage data")
    }
}

impl std::error::Error for InvalidData {}

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

pub fn is_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (b'1'..=b'9').contains(&first) && bytes.len() <= 19 && bytes.all(|byte| byte.is_ascii_digit())
}

pub fn is_decimal(value: &str) -> bool {
    value == "0"
        || (!value.is_empty()
            && value.as_bytes()[0].is_ascii_digit()
            && !value.starts_with('0')
            && value.bytes().all(|byte| byte.is_ascii_digit()))
}

impl Value {
    /// Mirrors the TypeScript validation rules. Structure is checked by the type system;
    /// dynamic constraints (snowflake shape, decimal strings, reserved role keys) are not.
    pub fn validate_for(&self, key: Key) -> Result<(), InvalidData> {
        match (key, self) {
            (Key::Channels | Key::Roles | Key::Google, Self::Map(map)) => {
                if key == Key::Roles && map.contains_key("add_funny_command") {
                    return Err(InvalidData);
                }
                Ok(())
            }
            (Key::ReactionRoles, Self::ReactionRoles(messages)) => {
                // Text fields are type-checked already; the TypeScript layer requires
                // `Number.isSafeInteger` timestamps, which i64 alone does not imply.
                for message in messages {
                    for timestamp in [message.created_at, message.updated_at] {
                        if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&timestamp) {
                            return Err(InvalidData);
                        }
                    }
                }
                Ok(())
            }
            (Key::LevelSystem, Self::Level(level)) => {
                if !is_id(&level.guild_id) || !is_id(&level.channel_id) {
                    return Err(InvalidData);
                }
                if level.message_id.as_deref().is_some_and(|id| !is_id(id)) {
                    return Err(InvalidData);
                }
                for (user, totals) in &level.totals {
                    if !is_id(user) || !is_decimal(&totals.xp) || !is_decimal(&totals.voice_minutes)
                    {
                        return Err(InvalidData);
                    }
                }
                Ok(())
            }
            _ => Err(InvalidData),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect(),
        )
    }

    fn message(created_at: i64) -> ReactionRoleMessage {
        ReactionRoleMessage {
            id: "rr_1".into(),
            message_id: "1".into(),
            channel_id: "2".into(),
            guild_id: "3".into(),
            title: String::new(),
            entries: vec![ReactionRoleEntry {
                emoji: String::new(),
                role_id: "4".into(),
                emoji_id: None,
                emoji_name: None,
                emoji_animated: None,
            }],
            created_at,
            updated_at: created_at,
            created_by: "5".into(),
        }
    }

    #[test]
    fn reaction_roles_accept_what_the_typescript_layer_accepts() {
        // empty text is valid: the TypeScript validator only checks the type.
        let value = Value::ReactionRoles(vec![message(1_784_733_919_035)]);
        assert_eq!(value.validate_for(Key::ReactionRoles), Ok(()));
    }

    #[test]
    fn reaction_roles_reject_unsafe_timestamps() {
        let value = Value::ReactionRoles(vec![message(MAX_SAFE_INTEGER + 1)]);
        assert_eq!(value.validate_for(Key::ReactionRoles), Err(InvalidData));
    }

    #[test]
    fn keys_round_trip() {
        for key in Key::ALL {
            assert_eq!(Key::parse(key.as_str()), Some(key));
        }
        assert_eq!(Key::parse("unknown"), None);
    }

    #[test]
    fn roles_reject_reserved_key() {
        assert_eq!(map(&[("welcome", "1")]).validate_for(Key::Roles), Ok(()));
        assert_eq!(
            map(&[("add_funny_command", "1")]).validate_for(Key::Roles),
            Err(InvalidData)
        );
    }

    #[test]
    fn value_kind_must_match_key() {
        assert_eq!(map(&[("a", "b")]).validate_for(Key::Channels), Ok(()));
        assert_eq!(
            map(&[("a", "b")]).validate_for(Key::ReactionRoles),
            Err(InvalidData)
        );
    }

    #[test]
    fn level_ids_and_decimals_are_checked() {
        let mut level = LevelSystemData {
            guild_id: "1434822446879473809".into(),
            channel_id: "1569454040683909300".into(),
            message_id: None,
            creation_pending: false,
            totals: BTreeMap::new(),
        };
        assert_eq!(
            Value::Level(level.clone()).validate_for(Key::LevelSystem),
            Ok(())
        );

        level.totals.insert(
            "263700502229942272".into(),
            LevelTotals {
                xp: "0".into(),
                voice_minutes: "20".into(),
            },
        );
        assert_eq!(
            Value::Level(level.clone()).validate_for(Key::LevelSystem),
            Ok(())
        );

        level.guild_id = "01434822446879473809".into();
        assert_eq!(
            Value::Level(level.clone()).validate_for(Key::LevelSystem),
            Err(InvalidData)
        );

        level.guild_id = "1434822446879473809".into();
        level.totals.insert(
            "263700502229942273".into(),
            LevelTotals {
                xp: "007".into(),
                voice_minutes: "1".into(),
            },
        );
        assert_eq!(
            Value::Level(level).validate_for(Key::LevelSystem),
            Err(InvalidData)
        );
    }
}
