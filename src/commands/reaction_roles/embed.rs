use anyhow::{Result, bail};
use chrono::Local;
use serenity::all::{ChannelId, CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, Embed, Message};
use serenity::client::Context;

use crate::config::owner_info;
use crate::discord;
use crate::modules::reaction_roles::wizard::bounded_label;
use crate::storage::{ReactionRoleEntry, ReactionRoleMessage};

#[derive(Clone)]
pub(super) struct EmbedState {
    pub(super) title: String,
    pub(super) description: String,
    pub(super) color: u32,
    pub(super) author_name: String,
    pub(super) author_icon_url: String,
    pub(super) thumbnail_url: String,
    pub(super) image_url: String,
}

impl Default for EmbedState {
    fn default() -> Self {
        Self {
            title: String::new(),
            description: "React to get your roles!".into(),
            color: 0x5865f2,
            author_name: String::new(),
            author_icon_url: String::new(),
            thumbnail_url: String::new(),
            image_url: String::new(),
        }
    }
}

fn roles_description(description: &str, entries: &[ReactionRoleEntry]) -> String {
    if entries.is_empty() {
        return description.to_string();
    }
    format!(
        "{description}\n\n**Roles:**\n{}",
        entries
            .iter()
            .map(|entry| format!("{} → <@&{}>", entry.emoji, entry.role_id))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

fn footer_text() -> String {
    let owner = owner_info().nickname.unwrap_or_default();
    let owner = if owner.trim().is_empty() {
        "owner".to_string()
    } else {
        owner
    };
    bounded_label(
        &format!("Made by {owner} | {}", Local::now().format("%d/%m/%Y")),
        2048,
    )
}

pub(super) fn build_embed(state: &EmbedState, entries: &[ReactionRoleEntry]) -> CreateEmbed {
    let description = roles_description(&state.description, entries);
    let mut embed = CreateEmbed::new().color(state.color);
    if !state.title.is_empty() {
        embed = embed.title(&state.title);
    }
    if !description.is_empty() {
        embed = embed.description(&description);
    }
    if !state.author_name.is_empty() {
        let mut author = CreateEmbedAuthor::new(&state.author_name);
        if !state.author_icon_url.is_empty() {
            author = author.icon_url(&state.author_icon_url);
        }
        embed = embed.author(author);
    }
    if !state.thumbnail_url.is_empty() {
        embed = embed.thumbnail(&state.thumbnail_url);
    }
    if !state.image_url.is_empty() {
        embed = embed.image(&state.image_url);
    }
    embed.footer(discord::owner_footer(footer_text()))
}

pub(super) fn validate_embed(state: &EmbedState, entries: &[ReactionRoleEntry]) -> Result<()> {
    let description = roles_description(&state.description, entries);
    let total = state.title.chars().count()
        + description.chars().count()
        + state.author_name.chars().count()
        + footer_text().chars().count();
    if state.title.chars().count() > 256 {
        bail!("Embed title exceeds 256 characters.");
    }
    if description.chars().count() > 4096 {
        bail!("Embed text exceeds 4096 characters.");
    }
    if state.author_name.chars().count() > 256 {
        bail!("Embed author exceeds 256 characters.");
    }
    if total > 6000 {
        bail!("Embeds exceed 6000 characters in this message.");
    }
    Ok(())
}

fn embed_to_create(embed: &Embed) -> CreateEmbed {
    let mut create = CreateEmbed::new();
    if let Some(colour) = embed.colour {
        create = create.color(colour.0);
    }
    if let Some(title) = &embed.title {
        create = create.title(title);
    }
    if let Some(description) = &embed.description {
        create = create.description(description);
    }
    if let Some(author) = &embed.author {
        let mut builder = CreateEmbedAuthor::new(&author.name);
        if let Some(icon) = &author.icon_url {
            builder = builder.icon_url(icon);
        }
        create = create.author(builder);
    }
    if let Some(thumbnail) = &embed.thumbnail {
        create = create.thumbnail(&thumbnail.url);
    }
    if let Some(image) = &embed.image {
        create = create.image(&image.url);
    }
    if let Some(footer) = &embed.footer {
        let mut builder = CreateEmbedFooter::new(&footer.text);
        if let Some(icon) = &footer.icon_url {
            builder = builder.icon_url(icon);
        }
        create = create.footer(builder);
    }
    for field in &embed.fields {
        create = create.field(&field.name, &field.value, field.inline);
    }
    create
}

pub(super) fn list_pages(messages: &[ReactionRoleMessage]) -> Vec<CreateEmbed> {
    let mut pages: Vec<CreateEmbed> = Vec::new();
    let mut page = CreateEmbed::new()
        .title("📋 Reaction Role Messages")
        .color(0x5865f2);
    let mut fields: Vec<(String, String, bool)> = Vec::new();
    for message in messages {
        let mut text = format!(
            "{}\nChannel: <#{}>\nMessage ID: {}\nConfig ID: {}\nRoles ({}):\n{}",
            message.title,
            message.channel_id,
            message.message_id,
            message.id,
            message.entries.len(),
            if message.entries.is_empty() {
                "No roles".to_string()
            } else {
                message
                    .entries
                    .iter()
                    .map(|entry| format!("{} → <@&{}>", entry.emoji, entry.role_id))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        );
        while !text.is_empty() {
            let mut end = 1024.min(text.chars().count());
            let prefix: String = text.chars().take(end).collect();
            if let Some(newline) = prefix.rfind('\n') {
                end = newline + 1;
            }
            let (chunk, rest) = split_chars(&text, end);
            text = rest;
            let name = if fields.is_empty() {
                "Configuration"
            } else {
                "Continued"
            };
            fields.push((name.to_string(), chunk, false));
            if fields.len() == 25 {
                page = page.fields(std::mem::take(&mut fields));
                pages.push(page);
                page = CreateEmbed::new()
                    .title("📋 Reaction Role Messages")
                    .color(0x5865f2);
            }
        }
    }
    if !fields.is_empty() {
        page = page.fields(fields);
        pages.push(page);
    }
    pages
}

/// Splits at a character offset, returning (head, tail).
fn split_chars(value: &str, at: usize) -> (String, String) {
    let head: String = value.chars().take(at).collect();
    let tail: String = value.chars().skip(at).collect();
    (head, tail)
}

pub(super) fn preview(
    _ctx: &Context,
    state: &EmbedState,
    entries: &[ReactionRoleEntry],
    target: Option<&Message>,
    channel_id: ChannelId,
) -> Result<Vec<CreateEmbed>> {
    if let Some(target) = target {
        let text = if entries.is_empty() {
            "No roles".to_string()
        } else {
            entries
                .iter()
                .map(|entry| format!("{} → <@&{}>", entry.emoji, entry.role_id))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let description = format!(
            "Channel: <#{channel_id}>\nMessage ID: {}\n\n{text}",
            target.id
        );
        if description.chars().count() > 4096 {
            bail!("Embed text exceeds 4096 characters.");
        }
        return Ok(vec![
            CreateEmbed::new()
                .title("📌 Attach Roles to Existing Message")
                .description(description),
        ]);
    }
    validate_embed(state, entries)?;
    Ok(vec![
        CreateEmbed::new().title("📝 Embed Creator — Preview"),
        build_embed(state, entries),
    ])
}

pub(super) fn render_updated_embeds(
    message: &Message,
    base_description: &str,
    previous_entries: &[ReactionRoleEntry],
    entries: &[ReactionRoleEntry],
) -> Result<Vec<CreateEmbed>> {
    let suffix = roles_description("", previous_entries);
    let base = if !suffix.is_empty() && base_description.ends_with(&suffix) {
        base_description[..base_description.len() - suffix.len()].to_string()
    } else {
        base_description.to_string()
    };
    let description = roles_description(&base, entries);
    if description.chars().count() > 4096 {
        bail!("Embed text exceeds 4096 characters.");
    }
    let mut embeds: Vec<CreateEmbed> = message.embeds.iter().map(embed_to_create).collect();
    if let Some(first) = embeds.first_mut() {
        *first = first.clone().description(description);
    }
    if embeds.len() > 10 {
        bail!("Too many embeds.");
    }
    Ok(embeds)
}

pub(super) fn parse_hex_color(value: &str) -> Option<u32> {
    let value = value.strip_prefix('#').unwrap_or(value);
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(value, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_parse_only_six_hex_digits() {
        assert_eq!(parse_hex_color("#5865f2"), Some(0x5865f2));
        assert_eq!(parse_hex_color("5865F2"), Some(0x5865f2));
        assert_eq!(parse_hex_color("#fff"), None);
        assert_eq!(parse_hex_color("#gggggg"), None);
    }

    #[test]
    fn roles_description_appends_only_when_entries_exist() {
        let entries = vec![ReactionRoleEntry {
            emoji: "😭".into(),
            role_id: "1".into(),
            emoji_id: None,
            emoji_name: None,
            emoji_animated: None,
        }];
        assert_eq!(roles_description("base", &[]), "base");
        assert_eq!(
            roles_description("base", &entries),
            "base\n\n**Roles:**\n😭 → <@&1>"
        );
    }

    #[test]
    fn embed_validation_rejects_oversized_descriptions() {
        let state = EmbedState {
            description: "x".repeat(4090),
            ..EmbedState::default()
        };
        assert!(validate_embed(&state, &[]).is_ok());
        let entries = vec![ReactionRoleEntry {
            emoji: "😭".into(),
            role_id: "123456789012345678".into(),
            emoji_id: None,
            emoji_name: None,
            emoji_animated: None,
        }];
        assert!(validate_embed(&state, &entries).is_err());
    }

    #[test]
    fn list_pages_chunk_fields() {
        let message = ReactionRoleMessage {
            id: "rr_1".into(),
            message_id: "8".into(),
            channel_id: "2".into(),
            guild_id: "1".into(),
            title: "t".into(),
            entries: Vec::new(),
            created_at: 0,
            updated_at: 0,
            created_by: "9".into(),
        };
        let pages = list_pages(&[message]);
        assert_eq!(pages.len(), 1);
    }

    #[test]
    fn split_respects_char_boundaries() {
        let (head, tail) = split_chars("😭abc", 2);
        assert_eq!(head, "😭a");
        assert_eq!(tail, "bc");
    }
}
