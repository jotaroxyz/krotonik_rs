//! nickname word pools.

pub(super) const BRAINROT: &[&str] = &[
    "skibidi",
    "rizz",
    "sigma",
    "ohio",
    "gyatt",
    "based",
    "mewing",
    "looksmax",
    "looksmaxxing",
    "grindset",
    "aura",
    "fanum_tax",
    "slay",
    "pookie",
    "bussin",
    "cooked",
    "crashout",
    "feral",
    "goblin",
    "gremlin",
    "menace",
    "demon",
    "cursed",
    "unhinged",
    "quirky",
    "edging",
    "mogging",
    "goat",
    "szn",
    "era",
    "mode",
    "irl",
    "npc",
    "w",
    "l",
    "ratio",
    "cope",
    "seethe",
    "valid",
    "rent_free",
    "deadass",
    "lowkey",
    "highkey",
    "tbh",
    "fr",
    "nocap",
    "mainchar",
    "vibe",
    "aesthetic",
    "rot",
    "terror",
    "ghost",
    "boo",
    "bae",
    "bestie",
    "serving",
    "ate",
    "slay",
    "rizzlord",
    "edgelord",
    "demoncore",
    "goblinmode",
    "clown",
    "gober",
    "zesty",
    "schizo",
    "tweakin",
    "cracked",
    "rotten",
    "caked",
    "rawr",
    "chad",
    "thad",
    "gigachad",
    "smol",
    "bean",
    "cottage",
    "moot",
    "pog",
    "poggers",
    "cringe",
    "basedgod",
    "manipulator",
];

pub(super) const GAMER: &[&str] = &[
    "hax", "pwn", "rekt", "nub", "mlg", "noob", "tryhard", "sweat", "bot", "aimbot", "clip",
    "flick", "nerd", "gg", "ez", "carry", "pawn",
];

pub(super) const NUMBER_SUFFIXES: &[&str] = &[
    "69", "420", "99", "360", "1337", "666", "777", "101", "0", "1", "2k", "3k", "fr", "irl", "x",
    "szn", "era", "af", "tf",
];

pub(super) const SKULL: &[&str] = &["💀", "☠️", "🪦"];
pub(super) const FIRE: &[&str] = &["🔥", "🥵", "💥"];
pub(super) const GOATED: &[&str] = &["🐐", "👑", "🏆"];
pub(super) const CURSED: &[&str] = &["🗿", "🤡", "😈", "👹", "👺"];
pub(super) const AESTHETIC: &[&str] = &["✨", "💫", "🌸", "☁️", "🫧", "🦋", "🪷", "🧿"];
pub(super) const SOFT: &[&str] = &["♡", "💕", "💖", "🩷", "💗", "🥺", "🐾", "🌈"];
pub(super) const SIGMA: &[&str] = &["💪", "😤", "🤫", "🧏‍♂️", "⚡", "⛔", "⚠️"];
pub(super) const BRAIN: &[&str] = &["🧠", "🤯", "💊", "🧪", "👁️"];
pub(super) const WEIRD: &[&str] = &["🤪", "😜", "🫠", "🤮", "💩", "🎭", "🌀"];
pub(super) const GAMING: &[&str] = &["🎮", "🕹️", "👾", "🎯", "🗡️"];

pub(super) const AESTHETIC_PREFIXES: &[&str] = &[
    "˗ˏˋ", "✧", "★", "☆", "✦", "⊹", "·", "—", "♡", "☁", "⟡", "◎", "✿", "❀", "☽", "☾", "𖤐", "𓆩", "𓆪",
];

pub(super) const AESTHETIC_SUFFIXES: &[&str] = &[
    "ˎˊ˗", "✧", "★", "☆", "✦", "⊹", "·", "—", "♡", "☁", "⟡", "◎", "✿", "❀", "☽", "☾", "𖤐", "𓆩", "𓆪",
];

pub(super) const KAOMOJI: &[&str] = &[
    ":3", ":p", "x3", ">_<", "OwO", "UwU", ":33", ":DD", "nwn", ";3", "TwT", "XD", "xD", ";_;",
    "^w^", "~",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slur_is_not_in_the_word_pool() {
        assert!(
            !BRAINROT
                .iter()
                .any(|word| word.starts_with('n') && word.len() > 6)
        );
    }
}
