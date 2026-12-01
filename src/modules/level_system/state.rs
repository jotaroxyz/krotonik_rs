//! Level maths, totals and scoreboard rendering.
//!
//! Direct port of `src/modules/level_system/state.ts`. Values are `BigUint` because the
//! TypeScript implementation uses `BigInt` and the stored decimal strings are unbounded.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};

use crate::config::owner_info;
use crate::storage::{LevelSystemData, LevelTotals};

/// Discord ids are non-zero digit strings of at most 20 digits.
pub fn valid_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (b'1'..=b'9').contains(&first) && bytes.len() <= 19 && bytes.all(|byte| byte.is_ascii_digit())
}

pub fn decimal(value: &str) -> Option<BigUint> {
    if value == "0" {
        return Some(BigUint::zero());
    }
    if value.is_empty() || value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn totals_xp(totals: &LevelTotals) -> BigUint {
    decimal(&totals.xp).unwrap_or_else(BigUint::zero)
}

fn totals_minutes(totals: &LevelTotals) -> BigUint {
    decimal(&totals.voice_minutes).unwrap_or_else(BigUint::zero)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidLevelData(pub &'static str);

impl std::fmt::Display for InvalidLevelData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid level_system data: {}", self.0)
    }
}

impl std::error::Error for InvalidLevelData {}

/// Validates a stored dataset for the destination channel, preserving identity fields.
pub fn load_data(
    existing: Option<&LevelSystemData>,
    guild_id: &str,
    channel_id: &str,
) -> Result<LevelSystemData, InvalidLevelData> {
    let Some(data) = existing else {
        return Ok(LevelSystemData {
            guild_id: guild_id.to_string(),
            channel_id: channel_id.to_string(),
            message_id: None,
            creation_pending: false,
            totals: BTreeMap::new(),
        });
    };
    if data.guild_id != guild_id || data.channel_id != channel_id {
        return Err(InvalidLevelData(
            "identity does not match the scoreboard channel",
        ));
    }
    if let Some(message_id) = &data.message_id
        && !valid_id(message_id)
    {
        return Err(InvalidLevelData("messageId is not a snowflake"));
    }
    for (user_id, totals) in &data.totals {
        if !valid_id(user_id)
            || decimal(&totals.xp).is_none()
            || decimal(&totals.voice_minutes).is_none()
        {
            return Err(InvalidLevelData(
                "totals must be ids mapped to decimal strings",
            ));
        }
    }
    Ok(data.clone())
}

/// Integer square root of `xp / 100` with the same Newton iteration as the TypeScript bot.
pub fn level(xp: &BigUint) -> BigUint {
    let hundred = BigUint::from(100u32);
    let two = BigUint::from(2u32);
    let n = xp / &hundred;
    if n < two {
        return n;
    }
    let shift = n.bits().div_ceil(2);
    let mut x = BigUint::one() << shift;
    let mut next = (&x + &n / &x) / &two;
    while next < x {
        x = next;
        next = (&x + &n / &x) / &two;
    }
    x
}

/// Truncated display for embed fields: at most 24 characters of the decimal representation.
pub fn bounded(value: &BigUint) -> String {
    let text = value.to_str_radix(10);
    if text.len() <= 24 {
        return text;
    }
    format!("{}… ({} digits)", &text[..6], text.len())
}

pub type Ranked<'a> = Vec<(&'a str, BigUint)>;

/// Positive entries only, highest first, ties by id ascending, top ten.
pub fn top(totals: &BTreeMap<String, LevelTotals>, voice: bool) -> Ranked<'_> {
    let mut ranked: Vec<(&str, BigUint)> = totals
        .iter()
        .map(|(id, totals)| {
            let value = if voice {
                totals_minutes(totals)
            } else {
                totals_xp(totals)
            };
            (id.as_str(), value)
        })
        .filter(|(_, value)| !value.is_zero())
        .collect();
    ranked.sort_by(|(left_id, left), (right_id, right)| {
        right.cmp(left).then_with(|| left_id.cmp(right_id))
    });
    ranked.truncate(10);
    ranked
}

pub fn render_scoreboard(totals: &BTreeMap<String, LevelTotals>) -> [(&'static str, String); 2] {
    let xp = top(totals, false)
        .into_iter()
        .enumerate()
        .map(|(index, (id, value))| {
            format!(
                "{}. <@{id}> · **{}** XP · level {}",
                index + 1,
                bounded(&value),
                bounded(&level(&value))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let voice = top(totals, true)
        .into_iter()
        .enumerate()
        .map(|(index, (id, value))| {
            format!("{}. <@{id}> · **{}** minutes", index + 1, bounded(&value))
        })
        .collect::<Vec<_>>()
        .join("\n");
    [
        ("XP", if xp.is_empty() { "—".into() } else { xp }),
        (
            "Voice",
            if voice.is_empty() {
                "—".into()
            } else {
                voice
            },
        ),
    ]
}

/// Embed footer: owner credit plus local time. The owner name is reduced to plain text.
pub fn activity_footer(now: DateTime<Local>) -> String {
    let owner = owner_info().nickname.unwrap_or_default();
    let owner = sanitize_owner(&owner);
    let owner = if owner.is_empty() {
        "owner".to_string()
    } else {
        owner
    };
    format!("made by {owner} • {}", now.format("%H:%M - %d/%m/%y"))
}

fn sanitize_owner(name: &str) -> String {
    let mut trimmed: String = name.chars().take(256).collect();
    trimmed = trimmed
        .chars()
        .map(|character| {
            let code = character as u32;
            let stripped = character.is_control()
                || (0x202a..=0x202e).contains(&code)
                || (0x2066..=0x2069).contains(&code)
                || matches!(
                    character,
                    '@' | '`' | '*' | '_' | '~' | '|' | '<' | '>' | '\\' | '[' | ']'
                );
            if stripped { ' ' } else { character }
        })
        .collect();
    trimmed.trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelProfile {
    pub xp: BigUint,
    pub level: BigUint,
    pub remaining_xp: BigUint,
    pub voice_minutes: BigUint,
    pub xp_rank: Option<usize>,
    pub voice_rank: Option<usize>,
}

/// Live totals: message XP with a rolling one-second window and voice sessions that keep
/// sub-minute remainders in memory until they complete.
pub struct ActivityTotals {
    pub data: LevelSystemData,
    sessions: BTreeMap<String, Instant>,
    remainders: BTreeMap<String, u64>,
    messages: BTreeMap<String, Vec<Instant>>,
}

impl ActivityTotals {
    pub fn new(data: LevelSystemData) -> Self {
        Self {
            data,
            sessions: BTreeMap::new(),
            remainders: BTreeMap::new(),
            messages: BTreeMap::new(),
        }
    }

    fn total(&mut self, id: &str) -> &mut LevelTotals {
        self.data
            .totals
            .entry(id.to_string())
            .or_insert_with(|| LevelTotals {
                xp: "0".into(),
                voice_minutes: "0".into(),
            })
    }

    /// Awards XP for a message and returns the new level when it increased.
    pub fn message(&mut self, id: &str, content_length: usize, now: Instant) -> Option<BigUint> {
        let window = Duration::from_millis(1000);
        let recent = self.messages.entry(id.to_string()).or_default();
        recent.retain(|time| now.duration_since(*time) < window);
        let eligible = recent.len() < 2;
        recent.push(now);
        if recent.len() > 2 {
            let excess = recent.len() - 2;
            recent.drain(..excess);
        }

        let total = self.total(id);
        let xp = totals_xp(total);
        let before = level(&xp);
        let bonus = if eligible {
            BigUint::from(content_length) * (BigUint::from(100u32) + &before)
                / BigUint::from(10000u32)
        } else {
            BigUint::zero()
        };
        let after_xp = xp + BigUint::one() + bonus;
        total.xp = after_xp.to_str_radix(10);
        let after = level(&after_xp);
        (after > before).then_some(after)
    }

    pub fn voice(&mut self, id: &str, present: bool, now: Instant) {
        if present {
            self.sessions.entry(id.to_string()).or_insert(now);
        } else {
            self.settle(id, now);
            self.sessions.remove(id);
        }
    }

    fn settle(&mut self, id: &str, now: Instant) {
        let Some(start) = self.sessions.get(id).copied() else {
            return;
        };
        let elapsed = now.saturating_duration_since(start).as_millis() as u64;
        if elapsed == 0 {
            return;
        }
        let remainder = self.remainders.get(id).copied().unwrap_or(0);
        let total = self.total(id);
        let milliseconds = u64_to_biguint(elapsed) + u64_to_biguint(remainder);
        let minutes = &milliseconds / BigUint::from(60_000u32);
        let minutes_total = totals_minutes(total) + minutes;
        total.voice_minutes = minutes_total.to_str_radix(10);
        self.remainders.insert(
            id.to_string(),
            (&milliseconds % BigUint::from(60_000u32))
                .to_u64()
                .unwrap_or(0),
        );
        self.sessions
            .insert(id.to_string(), start + Duration::from_millis(elapsed));
    }

    pub fn settle_all(&mut self, now: Instant) {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            self.settle(&id, now);
        }
    }

    pub fn profile(&mut self, id: &str, now: Instant) -> LevelProfile {
        self.settle_all(now);
        let total = self.data.totals.get(id);
        let xp = total.map(totals_xp).unwrap_or_else(BigUint::zero);
        let current_level = level(&xp);
        let xp_rank = top(&self.data.totals, false)
            .iter()
            .position(|(user_id, _)| *user_id == id)
            .map(|index| index + 1);
        let voice_rank = top(&self.data.totals, true)
            .iter()
            .position(|(user_id, _)| *user_id == id)
            .map(|index| index + 1);
        let next = &current_level + BigUint::one();
        let threshold = BigUint::from(100u32) * &next * &next;
        LevelProfile {
            remaining_xp: threshold - &xp,
            voice_minutes: total.map(totals_minutes).unwrap_or_else(BigUint::zero),
            xp,
            level: current_level,
            xp_rank,
            voice_rank,
        }
    }

    /// Settles open sessions; used before persisting on shutdown.
    pub fn stop(&mut self, now: Instant) {
        self.settle_all(now);
        self.sessions.clear();
        self.remainders.clear();
        self.messages.clear();
    }
}

fn u64_to_biguint(value: u64) -> BigUint {
    BigUint::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn data(totals: &[(&str, &str, &str)]) -> LevelSystemData {
        LevelSystemData {
            guild_id: "1".into(),
            channel_id: "2".into(),
            message_id: Some("8".into()),
            creation_pending: false,
            totals: totals
                .iter()
                .map(|(id, xp, minutes)| {
                    (
                        (*id).to_string(),
                        LevelTotals {
                            xp: (*xp).to_string(),
                            voice_minutes: (*minutes).to_string(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn xp(value: u64) -> BigUint {
        BigUint::from(value)
    }

    #[test]
    fn level_thresholds_are_quadratic() {
        for l in [1u64, 2, 100, 9_007_199_254_740_993] {
            let hundred = xp(100);
            let square = &hundred * &xp(l) * &xp(l);
            assert_eq!(level(&(&square - BigUint::one())), xp(l - 1));
            assert_eq!(level(&square), xp(l));
            assert_eq!(level(&(&square + BigUint::one())), xp(l));
        }
        assert_eq!(level(&BigUint::zero()), xp(0));
        assert_eq!(level(&xp(99)), xp(0));
    }

    #[test]
    fn message_bonuses_use_the_pre_award_level() {
        for l in [0u64, 50, 100] {
            for length in [0usize, 9, 10, 99, 100, 199, 200, 1000] {
                let start = xp(100) * xp(l) * xp(l);
                let mut activity =
                    ActivityTotals::new(data(&[("4", &start.to_str_radix(10), "0")]));
                let base = Instant::now();
                activity.message("4", length, at(base, 0));
                let first =
                    &start + BigUint::one() + xp(length as u64) * (xp(100) + xp(l)) / xp(10000);
                assert_eq!(activity.data.totals["4"].xp, first.to_str_radix(10));
                activity.message("4", length, at(base, 1000));
                let second = &first
                    + BigUint::one()
                    + xp(length as u64) * (xp(100) + level(&first)) / xp(10000);
                assert_eq!(activity.data.totals["4"].xp, second.to_str_radix(10));
            }
        }

        let mut crossing = ActivityTotals::new(data(&[("4", "999999", "0")]));
        crossing.message("4", 1000, Instant::now());
        assert_eq!(crossing.data.totals["4"].xp, "1000019");
    }

    #[test]
    fn rolling_window_counts_denied_messages_and_is_per_user() {
        let base = Instant::now();
        let mut activity = ActivityTotals::new(data(&[]));
        activity.message("4", 0, at(base, 0));
        activity.message("4", 100, at(base, 0));
        activity.message("4", 100, at(base, 999));
        activity.message("5", 100, at(base, 999));
        assert_eq!(activity.data.totals["4"].xp, "4");
        assert_eq!(activity.data.totals["5"].xp, "2");
        activity.message("4", 100, at(base, 1000));
        assert_eq!(activity.data.totals["4"].xp, "6");
        activity.message("4", 100, at(base, 1001));
        assert_eq!(activity.data.totals["4"].xp, "7");

        activity.stop(at(base, 1001));
        activity.message("4", 100, at(base, 1002));
        assert_eq!(activity.data.totals["4"].xp, "9");
    }

    #[test]
    fn message_returns_only_the_final_level() {
        let base = Instant::now();
        let mut activity = ActivityTotals::new(data(&[("4", "97", "0")]));
        assert_eq!(activity.message("4", 0, base), None);
        assert_eq!(activity.message("4", 0, at(base, 1)), None);
        assert_eq!(activity.message("4", 10000, at(base, 2)), Some(xp(1)));
        assert_eq!(activity.data.totals["4"].xp, "100");

        let mut jump = ActivityTotals::new(data(&[]));
        assert_eq!(jump.message("4", 1_000_000, base), Some(xp(10)));
        assert_eq!(jump.data.totals["4"].xp, "10001");
    }

    #[test]
    fn voice_keeps_remainders_and_survives_repeated_presence() {
        let base = Instant::now();
        let mut activity = ActivityTotals::new(data(&[]));
        activity.voice("4", true, at(base, 0));
        activity.settle_all(at(base, 10_000));
        activity.voice("4", true, at(base, 10_000));
        activity.voice("4", false, at(base, 30_000));
        activity.voice("4", false, at(base, 30_000));
        activity.settle_all(at(base, 59_999));
        assert_eq!(activity.data.totals["4"].voice_minutes, "0");
        activity.voice("4", true, at(base, 60_000));
        activity.voice("4", false, at(base, 120_000));
        assert_eq!(activity.data.totals["4"].voice_minutes, "1");
        activity.stop(at(base, 180_000));
        assert_eq!(activity.data.totals["4"].voice_minutes, "1");
    }

    #[test]
    fn profiles_report_ranks_and_exact_remaining_xp() {
        let totals: Vec<(String, LevelTotals)> = (1..=12)
            .map(|i| {
                (
                    i.to_string(),
                    LevelTotals {
                        xp: "100".into(),
                        voice_minutes: i.to_string(),
                    },
                )
            })
            .collect();
        let mut activity = ActivityTotals::new(LevelSystemData {
            guild_id: "1".into(),
            channel_id: "2".into(),
            message_id: None,
            creation_pending: false,
            totals: totals.into_iter().collect(),
        });
        let now = Instant::now();
        assert_eq!(activity.profile("10", now).xp_rank, Some(2));
        assert_eq!(activity.profile("7", now).xp_rank, Some(10));
        assert_eq!(activity.profile("8", now).xp_rank, None);
        assert_eq!(activity.profile("3", now).voice_rank, Some(10));
        assert_eq!(activity.profile("2", now).voice_rank, None);

        let profile = activity.profile("missing", now);
        assert_eq!(profile.xp, xp(0));
        assert_eq!(profile.remaining_xp, xp(100));
        assert!(!activity.data.totals.contains_key("missing"));
    }

    #[test]
    fn scoreboard_has_two_independent_top_tens() {
        let mut totals = BTreeMap::new();
        for i in 1..=12u64 {
            totals.insert(
                i.to_string(),
                LevelTotals {
                    xp: "100".into(),
                    voice_minutes: i.to_string(),
                },
            );
        }
        totals.insert(
            "99".into(),
            LevelTotals {
                xp: "12345678901234567890123456".into(),
                voice_minutes: "0".into(),
            },
        );
        totals.insert(
            "98".into(),
            LevelTotals {
                xp: "0".into(),
                voice_minutes: "0".into(),
            },
        );

        let [xp_field, voice_field] = render_scoreboard(&totals);
        assert_eq!(xp_field.0, "XP");
        assert_eq!(voice_field.0, "Voice");
        assert_eq!(xp_field.1.lines().count(), 10);
        assert_eq!(voice_field.1.lines().count(), 10);
        assert!(xp_field.1.starts_with("1. <@99>"));
        assert!(xp_field.1.contains("**100** XP · level 1"));
        assert!(voice_field.1.starts_with("1. <@12> · **12** minutes"));
        assert!(!voice_field.1.contains("<@99>"));
        assert!(!xp_field.1.contains("<@98>"));
        let huge = BigUint::from(10u32).pow(40);
        assert!(bounded(&huge).len() < 40);
        assert!(bounded(&huge).ends_with("(41 digits)"));

        assert_eq!(render_scoreboard(&BTreeMap::new())[0].1, "—");
        assert_eq!(render_scoreboard(&BTreeMap::new())[1].1, "—");
    }

    #[test]
    fn validation_rejects_mismatched_or_malformed_data() {
        assert!(load_data(None, "1", "2").is_ok());
        let good = data(&[("4", "0", "123")]);
        assert_eq!(
            load_data(Some(&good), "1", "2").expect("valid").totals["4"].voice_minutes,
            "123"
        );

        let mut bad = good.clone();
        bad.guild_id = "3".into();
        assert!(load_data(Some(&bad), "1", "2").is_err());

        let mut bad = good.clone();
        bad.message_id = Some("bad".into());
        assert!(load_data(Some(&bad), "1", "2").is_err());

        let mut bad = good.clone();
        bad.totals.insert(
            "4".into(),
            LevelTotals {
                xp: "01".into(),
                voice_minutes: "0".into(),
            },
        );
        assert!(load_data(Some(&bad), "1", "2").is_err());

        let mut bad = good;
        bad.totals.insert(
            "bad".into(),
            LevelTotals {
                xp: "0".into(),
                voice_minutes: "0".into(),
            },
        );
        assert!(load_data(Some(&bad), "1", "2").is_err());
    }
}
