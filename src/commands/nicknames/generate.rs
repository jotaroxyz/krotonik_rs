//! nickname generator: pattern selection, emoji suffixes, utf-16 truncation.

use crate::rng::Rng;

use super::words::{
    AESTHETIC, AESTHETIC_PREFIXES, AESTHETIC_SUFFIXES, BRAIN, BRAINROT, CURSED, FIRE, GAMER,
    GAMING, GOATED, KAOMOJI, NUMBER_SUFFIXES, SIGMA, SKULL, SOFT, WEIRD,
};

fn all_emojis() -> &'static [&'static str] {
    static ALL: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        [
            SKULL, FIRE, GOATED, CURSED, AESTHETIC, SOFT, SIGMA, BRAIN, WEIRD, GAMING,
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect()
    })
}

fn pattern_count() -> usize {
    18
}

/// `generateNickname`: a pattern chosen from the username checksum plus randomness, with
/// optional trailing emoji/kaomoji, truncated to Discord's 32-character nickname limit.
pub(super) fn generate_nickname(rng: &mut Rng, username: &str) -> String {
    let seed: usize = username.encode_utf16().map(u32::from).sum::<u32>() as usize;
    let index = (seed + rng.below(pattern_count())) % pattern_count();
    let mut nick = pattern(rng, index);

    if rng.chance(0.3) {
        nick.push_str(rng.pick(all_emojis()));
    }
    if rng.chance(0.2) {
        nick.push_str(rng.pick(KAOMOJI));
    }

    truncate_utf16(&nick, 32)
}

fn pattern(rng: &mut Rng, index: usize) -> String {
    match index {
        0 => format!(
            "xX{}{}_Xx{}{}",
            rng.pick(BRAINROT),
            if rng.chance(0.4) {
                *rng.pick(NUMBER_SUFFIXES)
            } else {
                ""
            },
            rng.pick(CURSED),
            rng.pick(SIGMA)
        ),
        1 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(SKULL),
            rng.pick(FIRE)
        ),
        2 => format!(
            "{}{}{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC_SUFFIXES),
            rng.pick(AESTHETIC),
            rng.pick(SOFT)
        ),
        3 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(WEIRD),
            rng.pick(BRAIN)
        ),
        4 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(SKULL),
            rng.pick(CURSED)
        ),
        5 => format!(
            "{}{}{}{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC_SUFFIXES),
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(all_emojis())
        ),
        6 => format!(
            "{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(GAMER),
            rng.pick(GAMING),
            rng.pick(SIGMA)
        ),
        7 => format!(
            "{}_{}_{}{}{}",
            rng.pick(AESTHETIC_PREFIXES),
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(SOFT),
            rng.pick(AESTHETIC)
        ),
        8 => format!(
            "{}{}{}{}",
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(BRAINROT),
            rng.pick(SIGMA),
            rng.pick(FIRE)
        ),
        9 => format!(
            "{}.{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(WEIRD),
            rng.pick(SKULL)
        ),
        10 => format!(
            "~{}~{}{}",
            rng.pick(BRAINROT),
            rng.pick(AESTHETIC),
            rng.pick(SOFT)
        ),
        11 => format!(
            "{}{}{}{}{}{}",
            rng.pick(BRAINROT),
            if rng.chance(0.5) { "_" } else { "" },
            rng.pick(BRAINROT),
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(all_emojis())
        ),
        12 => format!(
            "{}_{}_{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(NUMBER_SUFFIXES),
            rng.pick(GOATED),
            rng.pick(FIRE)
        ),
        13 => format!(
            "{}{}{}{}",
            rng.pick(KAOMOJI),
            rng.pick(BRAINROT),
            rng.pick(KAOMOJI),
            rng.pick(AESTHETIC)
        ),
        14 => {
            let word = *rng.pick(BRAINROT);
            let mut chaotic = String::with_capacity(word.len());
            for character in word.chars() {
                if rng.chance(0.5) {
                    chaotic.extend(character.to_uppercase());
                } else {
                    chaotic.extend(character.to_lowercase());
                }
            }
            format!("{chaotic}{}{}", rng.pick(CURSED), rng.pick(BRAIN))
        }
        15 => format!(
            "{}{}{}{}",
            rng.pick(all_emojis()),
            rng.pick(all_emojis()),
            rng.pick(BRAINROT),
            rng.pick(all_emojis())
        ),
        16 => format!(
            "-{}-{}{}",
            rng.pick(BRAINROT),
            rng.pick(CURSED),
            rng.pick(SIGMA)
        ),
        _ => format!(
            "{}|{}{}{}",
            rng.pick(BRAINROT),
            rng.pick(BRAINROT),
            rng.pick(SKULL),
            rng.pick(WEIRD)
        ),
    }
}

pub(super) fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn truncate_utf16(value: &str, limit: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        end = index + character.len_utf8();
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_nicknames_fit_discord_limits() {
        let mut rng = Rng::seeded(7);
        for name in ["ren", "bartek", "😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭😭"]
        {
            for _ in 0..100 {
                let nickname = generate_nickname(&mut rng, name);
                assert!(!nickname.is_empty());
                assert!(utf16_len(&nickname) <= 32, "too long: {nickname:?}");
            }
        }
    }

    #[test]
    fn generation_is_deterministic_for_a_seed() {
        assert_eq!(
            generate_nickname(&mut Rng::seeded(42), "ren"),
            generate_nickname(&mut Rng::seeded(42), "ren")
        );
        assert_ne!(
            generate_nickname(&mut Rng::seeded(1), "ren"),
            generate_nickname(&mut Rng::seeded(2), "ren")
        );
    }

    #[test]
    fn username_seed_influences_pattern_selection() {
        // same rng state, different checksums -> patterns can differ; at least it must not panic
        let mut a = Rng::seeded(9);
        let mut b = Rng::seeded(9);
        let _ = generate_nickname(&mut a, "");
        let _ = generate_nickname(&mut b, "zzzzzzzzzzzzzzzzzzzz");
    }

    #[test]
    fn truncation_respects_utf16_units() {
        let cut = truncate_utf16(&"😭".repeat(20), 31);
        assert_eq!(utf16_len(&cut), 30);
    }
}
