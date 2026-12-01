//! Emoji parsing and comparison.
//!
//! Direct port of `src/modules/reaction_roles/emoji.ts`. Custom emoji ids are 17-20 digits,
//! matching Discord's `discord.js` regex.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEmoji {
    pub name: String,
    pub id: Option<String>,
    pub animated: bool,
}

impl std::fmt::Display for ParsedEmoji {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.id {
            Some(id) => write!(
                f,
                "<{}:{}:{id}>",
                if self.animated { "a" } else { "" },
                self.name
            ),
            None => f.write_str(&self.name),
        }
    }
}

impl ParsedEmoji {
    pub fn equals(&self, other: &ParsedEmoji) -> bool {
        match &self.id {
            Some(id) => other.id.as_deref() == Some(id.as_str()),
            None => other.id.is_none() && other.name == self.name,
        }
    }
}

/// Parses `<:name:id>` / `<a:name:id>` or treats the input as a unicode emoji.
pub fn parse_emoji(value: &str) -> ParsedEmoji {
    if let Some(inner) = value
        .strip_prefix("<a:")
        .and_then(|rest| rest.strip_suffix('>'))
        .or_else(|| {
            value
                .strip_prefix("<:")
                .and_then(|rest| rest.strip_suffix('>'))
        })
        && let Some((name, id)) = inner.split_once(':')
        && is_name(name)
        && is_id(id)
    {
        return ParsedEmoji {
            name: name.to_string(),
            id: Some(id.to_string()),
            animated: value.starts_with("<a:"),
        };
    }
    ParsedEmoji {
        name: value.to_string(),
        id: None,
        animated: false,
    }
}

pub fn is_custom_emoji(value: &str) -> bool {
    parse_emoji(value).id.is_some()
}

pub fn get_custom_emoji_id(value: &str) -> Option<String> {
    parse_emoji(value).id
}

pub fn get_custom_emoji_name(value: &str) -> Option<String> {
    parse_emoji(value).id.map(|_| parse_emoji(value).name)
}

pub fn is_animated_emoji(value: &str) -> bool {
    value.starts_with("<a:")
}

pub fn create_reaction_key(emoji: &ParsedEmoji) -> String {
    match &emoji.id {
        Some(id) => format!("{}:{id}", emoji.name),
        None => emoji.name.clone(),
    }
}

pub fn emojis_equal(left: &str, right: &str) -> bool {
    parse_emoji(left).equals(&parse_emoji(right))
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_id(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_custom_and_unicode_emojis() {
        let custom = parse_emoji("<:kek:123456789012345678>");
        assert_eq!(custom.name, "kek");
        assert_eq!(custom.id.as_deref(), Some("123456789012345678"));
        assert!(!custom.animated);

        let animated = parse_emoji("<a:spinning:123456789012345678>");
        assert!(animated.animated);

        let unicode = parse_emoji("😭");
        assert_eq!(unicode.name, "😭");
        assert_eq!(unicode.id, None);
    }

    #[test]
    fn rejects_malformed_custom_emoji() {
        for value in [
            "<:kek:123>",
            "<:kek:12345678901234567x>",
            "<:kek:>",
            "<:ke k:123456789012345678>",
        ] {
            assert_eq!(parse_emoji(value).id, None, "parsed {value}");
        }
    }

    #[test]
    fn equality_prefers_ids_for_custom_and_names_for_unicode() {
        assert!(emojis_equal(
            "<:kek:123456789012345678>",
            "<a:kek:123456789012345678>"
        ));
        assert!(!emojis_equal(
            "<:kek:123456789012345678>",
            "<:kek:123456789012345679>"
        ));
        assert!(emojis_equal("😭", "😭"));
        assert!(!emojis_equal("😭", "😢"));
    }

    #[test]
    fn round_trips_strings_and_keys() {
        let custom = parse_emoji("<a:spin:123456789012345678>");
        assert_eq!(custom.to_string(), "<a:spin:123456789012345678>");
        assert_eq!(create_reaction_key(&custom), "spin:123456789012345678");
        assert_eq!(create_reaction_key(&parse_emoji("😭")), "😭");
        assert_eq!(
            get_custom_emoji_id("<:kek:123456789012345678>").as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(
            get_custom_emoji_name("<:kek:123456789012345678>").as_deref(),
            Some("kek")
        );
    }
}
