//! Emoji parsing and comparison.
//!
//! Direct port of `src/modules/reaction_roles/emoji.ts`. Custom emoji ids are 17-20 digits,
//! matching Discord's `discord.js` regex.

use serenity::all::ReactionType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEmoji {
    pub name: String,
    pub id: Option<String>,
    pub animated: bool,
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
        && crate::discord::is_snowflake(id)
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

/// Renders a reaction back into `<a:name:id>` or unicode form.
pub fn reaction_string(emoji: &ReactionType) -> String {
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

pub fn emojis_equal(left: &str, right: &str) -> bool {
    parse_emoji(left).equals(&parse_emoji(right))
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::all::EmojiId;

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
    fn reaction_string_round_trips_parsed_emojis() {
        let custom = parse_emoji("<a:spin:123456789012345678>");
        assert_eq!(
            reaction_string(&ReactionType::Custom {
                animated: custom.animated,
                id: EmojiId::new(custom.id.as_deref().unwrap_or_default().parse().unwrap()),
                name: Some(custom.name.clone()),
            }),
            "<a:spin:123456789012345678>"
        );
        assert_eq!(
            reaction_string(&ReactionType::Unicode(parse_emoji("😭").name)),
            "😭"
        );
    }
}
