//! `/rr` management command.
//!
//! Port of `src/commands/reaction_roles.ts`: a collector-driven wizard for creating
//! configurations, plus list/delete/add/remove with autocomplete. Component ids are session
//! scoped by the wizard, so stale buttons from earlier renders are ignored.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::Local;
use serenity::all::{
    ButtonStyle, Channel, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
    CreateActionRow, CreateButton, CreateCommandOption, CreateEmbed, CreateEmbedAuthor,
    CreateEmbedFooter, CreateInputText, CreateInteractionResponse,
    CreateInteractionResponseFollowup, CreateInteractionResponseMessage, CreateMessage,
    CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, EditInteractionResponse,
    EditMessage, Embed, EmojiId, GuildId, InputTextStyle, Message, MessageId, ModalInteraction,
    Permissions, ReactionType, RoleId,
};
use serenity::client::Context;

use super::{
    Autocomplete, Command, focused_value, option_bool, option_channel, option_role, option_string,
};
use crate::app::App;
use crate::config::owner_info;
use crate::logger::root;
use crate::modules::reaction_roles::emoji::{emojis_equal, parse_emoji};
use crate::modules::reaction_roles::messages::{
    add_message, generate_config_id, guild_messages, remove_message, update_message,
};
use crate::modules::reaction_roles::wizard::{EDIT_TIMEOUT, FLOW_TIMEOUT, Wizard, bounded_label};
use crate::storage::{ReactionRoleEntry, ReactionRoleMessage};

const MAX_ENTRIES: usize = 20;

pub fn command() -> Command {
    Command::new("rr", "Manage reaction roles")
        .owner_only()
        .dm_permission(false)
        .subcommands(vec![create(), list(), delete(), add_role(), remove_role()])
}

fn create() -> Command {
    Command::new("create", "Create a new reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Channel,
                "channel",
                "Channel to send / find the message in",
            )
            .channel_types(vec![ChannelType::Text])
            .required(true),
        ])
        .run(|ctx, app, interaction| Box::pin(create_execute(ctx, app, interaction)))
}

fn list() -> Command {
    Command::new("list", "List all reaction role messages in this server")
        .owner_only()
        .run(|ctx, app, interaction| Box::pin(list_execute(ctx, app, interaction)))
}

fn delete() -> Command {
    Command::new("delete", "Delete a reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role to delete",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Boolean,
                "delete_message",
                "Also delete the Discord message (default: false)",
            ),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(delete_execute(ctx, app, interaction)))
}

fn add_role() -> Command {
    Command::new("add", "Add a role to an existing reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role message",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "emoji",
                "Emoji to react with (unicode or custom <:name:id>)",
            )
            .required(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::Role,
                "role",
                "Role to assign",
            )
            .required(true),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(mutate_role(ctx, app, interaction, true)))
}

fn remove_role() -> Command {
    Command::new("remove", "Remove a role from a reaction role message")
        .owner_only()
        .options(vec![
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "config_id",
                "The config ID of the reaction role message",
            )
            .required(true)
            .set_autocomplete(true),
            CreateCommandOption::new(
                serenity::all::CommandOptionType::String,
                "emoji",
                "Emoji of the role to remove",
            )
            .required(true),
        ])
        .autocomplete(AUTOCOMPLETE)
        .run(|ctx, app, interaction| Box::pin(mutate_role(ctx, app, interaction, false)))
}

const AUTOCOMPLETE: Autocomplete = |ctx, app, interaction| {
    Box::pin(async move {
        let Some(guild_id) = interaction.guild_id else {
            return Ok(());
        };
        let focused = focused_value(&interaction)
            .unwrap_or_default()
            .to_lowercase();
        let choices = guild_messages(&guild_id.to_string())
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|message| {
                message.title.to_lowercase().contains(&focused)
                    || message.id.to_lowercase().contains(&focused)
            })
            .filter(|message| !message.id.is_empty() && message.id.len() <= 100)
            .take(25)
            .map(|message| {
                serenity::all::AutocompleteChoice::new(
                    bounded_label(&format!("{} ({})", message.title, message.id), 100),
                    message.id,
                )
            })
            .collect();
        let _ = interaction
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Autocomplete(
                    serenity::all::CreateAutocompleteResponse::new().set_choices(choices),
                ),
            )
            .await;
        let _ = app;
        Ok(())
    })
};

#[derive(Clone)]
struct EmbedState {
    title: String,
    description: String,
    color: u32,
    author_name: String,
    author_icon_url: String,
    thumbnail_url: String,
    image_url: String,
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

fn build_embed(state: &EmbedState, entries: &[ReactionRoleEntry]) -> CreateEmbed {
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
    let mut footer = CreateEmbedFooter::new(footer_text());
    if let Some(icon) = crate::config::owner_icon() {
        footer = footer.icon_url(icon);
    }
    embed.footer(footer)
}

fn validate_embed(state: &EmbedState, entries: &[ReactionRoleEntry]) -> Result<()> {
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

fn list_pages(messages: &[ReactionRoleMessage]) -> Vec<CreateEmbed> {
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

fn button(wizard: &Wizard, action: &str, label: &str, style: ButtonStyle) -> CreateButton {
    CreateButton::new(wizard.id(action))
        .label(bounded_label(label, 80))
        .style(style)
}

fn button_state(
    wizard: &Wizard,
    action: &str,
    label: &str,
    style: ButtonStyle,
    disabled: bool,
) -> CreateButton {
    button(wizard, action, label, style).disabled(disabled)
}

fn input(
    custom_id: &str,
    label: &str,
    value: &str,
    max_length: u16,
    paragraph: bool,
) -> CreateActionRow {
    let mut field = CreateInputText::new(
        if paragraph {
            InputTextStyle::Paragraph
        } else {
            InputTextStyle::Short
        },
        bounded_label(label, 45),
        custom_id,
    )
    .required(false)
    .max_length(max_length);
    if !value.is_empty() {
        field = field.value(bounded_label(value, max_length as usize));
    }
    CreateActionRow::InputText(field)
}

fn modal_value(modal: &ModalInteraction, custom_id: &str) -> String {
    for row in &modal.data.components {
        for component in &row.components {
            if let serenity::all::ActionRowComponent::InputText(input) = component
                && input.custom_id == custom_id
            {
                return input.value.clone().unwrap_or_default();
            }
        }
    }
    String::new()
}

fn error_text(error: &anyhow::Error) -> String {
    bounded_label(&format!("{error:#}"), 1800)
}

/// Adds or removes one entry, mirroring `changeEntry` in the TypeScript wizard.
fn change_entry(
    current: &ReactionRoleMessage,
    emoji: &str,
    entry: Option<ReactionRoleEntry>,
) -> Result<ReactionRoleMessage> {
    let index = current
        .entries
        .iter()
        .position(|item| emojis_equal(&item.emoji, emoji));
    match (index, entry) {
        (Some(_), Some(_)) => bail!("This emoji is already used in this reaction role message!"),
        (Some(index), None) => {
            let mut next = current.clone();
            next.entries.remove(index);
            Ok(next)
        }
        (None, Some(entry)) => {
            let mut next = current.clone();
            next.entries.push(entry);
            Ok(next)
        }
        (None, None) => bail!("No role found with that emoji in this message!"),
    }
}

fn reaction_type(emoji: &str) -> ReactionType {
    let parsed = parse_emoji(emoji);
    match &parsed.id {
        Some(id) => ReactionType::Custom {
            animated: parsed.animated,
            id: EmojiId::new(id.parse().unwrap_or_default()),
            name: Some(parsed.name),
        },
        None => ReactionType::Unicode(parsed.name),
    }
}

async fn edit_content(ctx: &Context, interaction: &CommandInteraction, content: &str) {
    let _ = interaction
        .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
        .await;
}

async fn defer(ctx: &Context, interaction: &CommandInteraction) {
    let _ = interaction.defer_ephemeral(&ctx.http).await;
}

/// Bot permissions in a channel, read from the cache without holding guards across awaits.
fn bot_permissions(
    ctx: &Context,
    guild_id: GuildId,
    channel: &serenity::all::GuildChannel,
) -> Option<Permissions> {
    let cache = &ctx.cache;
    let guild = cache.guild(guild_id)?;
    let bot_id = cache.current_user().id;
    let member = guild.members.get(&bot_id)?;
    Some(guild.user_permissions_in(channel, member))
}

fn guild_emojis(ctx: &Context, guild_id: GuildId) -> HashSet<EmojiId> {
    ctx.cache
        .guild(guild_id)
        .map(|guild| guild.emojis.keys().copied().collect())
        .unwrap_or_default()
}

/// Whether the bot may assign the role: exists, unmanaged, not @everyone, below its top role.
fn assignable(ctx: &Context, guild_id: GuildId, role_id: RoleId) -> bool {
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return false;
    };
    let Some(role) = guild.roles.get(&role_id) else {
        return false;
    };
    let bot_id = ctx.cache.current_user().id;
    let Some(bot) = guild.members.get(&bot_id) else {
        return false;
    };
    let highest = bot
        .roles
        .iter()
        .filter_map(|role_id| guild.roles.get(role_id))
        .map(|role| role.position)
        .max()
        .unwrap_or(0);
    !role.managed && role.id != RoleId::new(guild_id.get()) && role.position < highest
}

async fn fetch_message(ctx: &Context, channel_id: ChannelId, message_id: &str) -> Option<Message> {
    let id = message_id.parse::<u64>().ok()?;
    tokio::time::timeout(
        Duration::from_secs(5),
        channel_id.message(&ctx.http, MessageId::new(id)),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

async fn apply_reactions(ctx: &Context, message: &Message, entries: &[ReactionRoleEntry]) -> bool {
    let mut synced = true;
    for entry in entries {
        match tokio::time::timeout(
            Duration::from_secs(5),
            message.react(&ctx.http, reaction_type(&entry.emoji)),
        )
        .await
        {
            Ok(Ok(_)) => {}
            _ => {
                synced = false;
                root().scope("rr create").warn(format!(
                    "Failed to add reaction {} to message {}",
                    entry.emoji, message.id
                ));
            }
        }
    }
    synced
}

async fn create_execute(
    ctx: Context,
    app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    defer(&ctx, &interaction).await;
    let _ = app;
    let Some(guild_id) = interaction.guild_id else {
        edit_content(&ctx, &interaction, "Bot not in this guild!").await;
        return Ok(());
    };
    let Some(channel_id) = option_channel(&interaction, "channel") else {
        edit_content(&ctx, &interaction, "Bot not in this guild!").await;
        return Ok(());
    };
    let channel = match channel_id.to_channel(&ctx.http).await {
        Ok(Channel::Guild(channel))
            if channel.kind == ChannelType::Text && channel.guild_id == guild_id =>
        {
            channel
        }
        _ => {
            edit_content(&ctx, &interaction, "Bot not in this guild!").await;
            return Ok(());
        }
    };
    let permissions = bot_permissions(&ctx, guild_id, &channel).unwrap_or_else(Permissions::empty);
    if !permissions.contains(Permissions::SEND_MESSAGES | Permissions::ADD_REACTIONS) {
        edit_content(
            &ctx,
            &interaction,
            "I need **Send Messages** and **Add Reactions** permissions in that channel!",
        )
        .await;
        return Ok(());
    }

    let wizard = Wizard::new(&interaction);
    let result = run_create(&ctx, &interaction, &wizard, guild_id, &channel).await;
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            root()
                .scope("rr create")
                .warn_with("Reaction role wizard stopped", &error);
            let _ = wizard.close(&ctx, &error_text(&error)).await;
            Ok(())
        }
    }
}

async fn run_create(
    ctx: &Context,
    interaction: &CommandInteraction,
    wizard: &Wizard,
    guild_id: GuildId,
    channel: &serenity::all::GuildChannel,
) -> Result<()> {
    wizard
        .render(
            ctx,
            vec![
                CreateEmbed::new()
                    .title("🎭 Create Reaction Roles")
                    .description(format!("**Channel:** <#{}>", channel.id)),
            ],
            vec![CreateActionRow::Buttons(vec![
                button(wizard, "embed", "Send New Embed", ButtonStyle::Primary),
                button(
                    wizard,
                    "existing",
                    "Use Existing Message",
                    ButtonStyle::Secondary,
                ),
                button(wizard, "cancel", "Cancel", ButtonStyle::Danger),
            ])],
        )
        .await?;

    let (method, action) = wizard.wait(ctx, FLOW_TIMEOUT).await?;
    if action == "cancel" {
        let _ = method.defer(&ctx.http).await;
        wizard.close(ctx, "❌ Cancelled.").await?;
        return Ok(());
    }

    let mut target: Option<Message> = None;
    if action == "existing" {
        let sub = wizard
            .modal(
                ctx,
                &method,
                "Use Existing Message",
                vec![input("message_id", "Message ID", "", 20, false)],
                FLOW_TIMEOUT,
            )
            .await?;
        let id = modal_value(&sub, "message_id").trim().to_string();
        let _ = sub.defer(&ctx.http).await;
        if !(17..=20).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!("Invalid message ID.");
        }
        let fetched = fetch_message(ctx, channel.id, &id)
            .await
            .ok_or_else(|| anyhow!("Message not found in that channel."))?;
        if guild_messages(&guild_id.to_string())
            .await?
            .iter()
            .any(|message| message.message_id == id)
        {
            bail!(
                "This message already has reaction roles configured. Use `/rr add` to add more roles."
            );
        }
        target = Some(fetched);
    } else {
        let _ = method.defer(&ctx.http).await;
    }

    let mut state = EmbedState::default();
    let mut entries: Vec<ReactionRoleEntry> = Vec::new();
    let emojis = guild_emojis(ctx, guild_id);

    loop {
        let embeds = preview(ctx, &state, &entries, target.as_ref(), channel.id)?;
        let mut controls = Vec::new();
        if target.is_none() {
            controls.push(CreateActionRow::Buttons(vec![
                button(
                    wizard,
                    "title",
                    "Title & Description",
                    ButtonStyle::Secondary,
                ),
                button(wizard, "color", "Color", ButtonStyle::Secondary),
                button(wizard, "author", "Author", ButtonStyle::Secondary),
                button(wizard, "images", "Images", ButtonStyle::Secondary),
            ]));
        }
        controls.push(CreateActionRow::Buttons(vec![
            button_state(
                wizard,
                "add",
                &format!("Add Role ({}/{MAX_ENTRIES})", entries.len()),
                ButtonStyle::Primary,
                entries.len() >= MAX_ENTRIES,
            ),
            button_state(
                wizard,
                "remove",
                "Remove Role",
                ButtonStyle::Secondary,
                entries.is_empty(),
            ),
        ]));
        controls.push(CreateActionRow::Buttons(vec![
            button_state(
                wizard,
                "save",
                if target.is_some() {
                    "Save & Apply"
                } else {
                    "Send & Create"
                },
                ButtonStyle::Success,
                entries.is_empty(),
            ),
            button(wizard, "cancel", "Cancel", ButtonStyle::Danger),
        ]));
        wizard.render(ctx, embeds, controls).await?;

        let (next, action) = wizard.wait(ctx, EDIT_TIMEOUT).await?;
        match action.as_str() {
            "cancel" => {
                let _ = next.defer(&ctx.http).await;
                wizard.close(ctx, "❌ Cancelled.").await?;
                return Ok(());
            }
            "add" | "remove" => {
                let _ = next.defer(&ctx.http).await;
                if action == "add" {
                    add_role_flow(ctx, &next, wizard, guild_id, &emojis, &state, &mut entries)
                        .await?;
                } else {
                    remove_role_flow(ctx, wizard, &mut entries).await?;
                }
                continue;
            }
            "save" => {
                let _ = next.defer(&ctx.http).await;
                if entries.is_empty() {
                    continue;
                }
                save(
                    ctx,
                    interaction,
                    wizard,
                    guild_id,
                    channel.id,
                    &state,
                    &entries,
                    target.as_ref(),
                )
                .await?;
                return Ok(());
            }
            _ => {}
        }

        let sub = match action.as_str() {
            "title" => {
                wizard
                    .modal(
                        ctx,
                        &next,
                        "Title & Description",
                        vec![
                            input("title", "Title", &state.title, 256, false),
                            input("description", "Description", &state.description, 4000, true),
                        ],
                        EDIT_TIMEOUT,
                    )
                    .await?
            }
            "color" => {
                wizard
                    .modal(
                        ctx,
                        &next,
                        "Embed Color",
                        vec![input(
                            "color",
                            "Hex Color (e.g. #5865f2)",
                            &format!("#{:06x}", state.color),
                            7,
                            false,
                        )],
                        EDIT_TIMEOUT,
                    )
                    .await?
            }
            "author" => {
                wizard
                    .modal(
                        ctx,
                        &next,
                        "Embed Author",
                        vec![
                            input("authorName", "Author Name", &state.author_name, 256, false),
                            input(
                                "authorIconURL",
                                "Author Icon URL",
                                &state.author_icon_url,
                                4000,
                                false,
                            ),
                        ],
                        EDIT_TIMEOUT,
                    )
                    .await?
            }
            "images" => {
                wizard
                    .modal(
                        ctx,
                        &next,
                        "Embed Images",
                        vec![
                            input(
                                "thumbnailURL",
                                "Thumbnail URL",
                                &state.thumbnail_url,
                                4000,
                                false,
                            ),
                            input("imageURL", "Image URL", &state.image_url, 4000, false),
                        ],
                        EDIT_TIMEOUT,
                    )
                    .await?
            }
            other => bail!("Unknown wizard step: {other}"),
        };

        let mut proposed = state.clone();
        let result = match action.as_str() {
            "title" => {
                proposed.title = modal_value(&sub, "title");
                proposed.description = modal_value(&sub, "description");
                validate_embed(&proposed, &entries)
            }
            "color" => {
                let value = modal_value(&sub, "color");
                match parse_hex_color(&value) {
                    Some(color) => {
                        proposed.color = color;
                        Ok(())
                    }
                    None => bail!("Invalid hex color. Use format like #5865f2."),
                }
            }
            "author" => {
                proposed.author_name = modal_value(&sub, "authorName");
                proposed.author_icon_url = modal_value(&sub, "authorIconURL");
                validate_embed(&proposed, &entries)
            }
            _ => {
                proposed.thumbnail_url = modal_value(&sub, "thumbnailURL");
                proposed.image_url = modal_value(&sub, "imageURL");
                validate_embed(&proposed, &entries)
            }
        };
        match result {
            Ok(()) => {
                state = proposed;
                let _ = sub.defer(&ctx.http).await;
            }
            Err(error) => {
                let _ = sub
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(error_text(&error))
                                .ephemeral(true),
                        ),
                    )
                    .await;
            }
        }
    }
}

fn preview(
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

async fn add_role_flow(
    ctx: &Context,
    _interaction: &ComponentInteraction,
    wizard: &Wizard,
    guild_id: GuildId,
    emojis: &HashSet<EmojiId>,
    state: &EmbedState,
    entries: &mut Vec<ReactionRoleEntry>,
) -> Result<()> {
    if entries.len() >= MAX_ENTRIES {
        return Ok(());
    }
    let max = (MAX_ENTRIES - entries.len()) as u8;
    wizard
        .render(
            ctx,
            vec![CreateEmbed::new().title("➕ Select Roles")],
            vec![
                CreateActionRow::SelectMenu(
                    CreateSelectMenu::new(
                        wizard.id("roles"),
                        CreateSelectMenuKind::Role {
                            default_roles: None,
                        },
                    )
                    .placeholder("Select roles to add…")
                    .min_values(1)
                    .max_values(max),
                ),
                CreateActionRow::Buttons(vec![button(
                    wizard,
                    "cancel",
                    "Cancel",
                    ButtonStyle::Secondary,
                )]),
            ],
        )
        .await?;

    let (selection, action) = wizard.wait(ctx, FLOW_TIMEOUT).await?;
    let _ = selection.defer(&ctx.http).await;
    if action == "cancel" {
        return Ok(());
    }
    let serenity::all::ComponentInteractionDataKind::RoleSelect { values } = &selection.data.kind
    else {
        return Ok(());
    };
    for role_id in values.clone() {
        if !assignable(ctx, guild_id, role_id) {
            continue;
        }
        if entries
            .iter()
            .any(|entry| entry.role_id == role_id.to_string())
        {
            continue;
        }
        let role_name = ctx
            .cache
            .guild(guild_id)
            .and_then(|guild| guild.roles.get(&role_id).map(|role| role.name.clone()))
            .unwrap_or_else(|| role_id.to_string());
        wizard
            .render(
                ctx,
                vec![
                    CreateEmbed::new()
                        .title(bounded_label(
                            &format!("🏷️ Assign Emoji to @{role_name}"),
                            256,
                        ))
                        .description(format!("Role: <@&{role_id}>")),
                ],
                vec![CreateActionRow::Buttons(vec![
                    button(
                        wizard,
                        "emoji",
                        &format!("Set Emoji for @{role_name}"),
                        ButtonStyle::Primary,
                    ),
                    button(wizard, "skip", "Skip This Role", ButtonStyle::Secondary),
                ])],
            )
            .await?;
        let (next, action) = wizard.wait(ctx, FLOW_TIMEOUT).await?;
        if action == "skip" {
            let _ = next.defer(&ctx.http).await;
            continue;
        }
        let sub = wizard
            .modal(
                ctx,
                &next,
                &format!("Emoji for @{role_name}"),
                vec![input(
                    "emoji",
                    "Emoji (unicode or <:name:id>)",
                    "",
                    100,
                    false,
                )],
                FLOW_TIMEOUT,
            )
            .await?;
        let emoji = modal_value(&sub, "emoji").trim().to_string();
        let result = (|| -> Result<()> {
            if emoji.is_empty() {
                bail!("Enter an emoji.");
            }
            let parsed = parse_emoji(&emoji);
            if let Some(id) = &parsed.id
                && !emojis.contains(&EmojiId::new(id.parse().unwrap_or_default()))
            {
                bail!("Custom emoji not found in this server!");
            }
            if entries
                .iter()
                .any(|entry| emojis_equal(&entry.emoji, &emoji))
            {
                bail!("That emoji is already used!");
            }
            let mut proposed = entries.clone();
            proposed.push(ReactionRoleEntry {
                emoji: emoji.clone(),
                role_id: role_id.to_string(),
                emoji_id: None,
                emoji_name: None,
                emoji_animated: None,
            });
            validate_embed(state, &proposed)
        })();
        match result {
            Ok(()) => {
                entries.push(ReactionRoleEntry {
                    emoji,
                    role_id: role_id.to_string(),
                    emoji_id: None,
                    emoji_name: None,
                    emoji_animated: None,
                });
                let _ = sub.defer(&ctx.http).await;
            }
            Err(error) => {
                let _ = sub
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(error_text(&error))
                                .ephemeral(true),
                        ),
                    )
                    .await;
            }
        }
    }
    Ok(())
}

async fn remove_role_flow(
    ctx: &Context,
    wizard: &Wizard,
    entries: &mut Vec<ReactionRoleEntry>,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let options: Vec<CreateSelectMenuOption> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            CreateSelectMenuOption::new(
                bounded_label(&format!("{} → Role {}", entry.emoji, entry.role_id), 100),
                index.to_string(),
            )
        })
        .collect();
    wizard
        .render(
            ctx,
            vec![CreateEmbed::new().title("➖ Remove Roles")],
            vec![
                CreateActionRow::SelectMenu(
                    CreateSelectMenu::new(
                        wizard.id("remove"),
                        CreateSelectMenuKind::String { options },
                    )
                    .placeholder("Select roles to remove…")
                    .min_values(1)
                    .max_values(entries.len() as u8),
                ),
                CreateActionRow::Buttons(vec![button(
                    wizard,
                    "cancel",
                    "Cancel",
                    ButtonStyle::Secondary,
                )]),
            ],
        )
        .await?;
    let (response, action) = wizard.wait(ctx, FLOW_TIMEOUT).await?;
    let _ = response.defer(&ctx.http).await;
    if action == "cancel" {
        return Ok(());
    }
    let serenity::all::ComponentInteractionDataKind::StringSelect { values } = &response.data.kind
    else {
        return Ok(());
    };
    let indices: HashSet<usize> = values
        .iter()
        .filter_map(|value| value.parse().ok())
        .collect();
    let mut index = 0;
    entries.retain(|_| {
        let keep = !indices.contains(&index);
        index += 1;
        keep
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn save(
    ctx: &Context,
    interaction: &CommandInteraction,
    wizard: &Wizard,
    guild_id: GuildId,
    channel_id: ChannelId,
    state: &EmbedState,
    entries: &[ReactionRoleEntry],
    target: Option<&Message>,
) -> Result<()> {
    validate_embed(state, entries)?;
    let message = match target {
        Some(target) => target.clone(),
        None => {
            channel_id
                .send_message(
                    &ctx.http,
                    CreateMessage::new().embed(build_embed(state, entries)),
                )
                .await?
        }
    };
    let now = chrono::Utc::now().timestamp_millis();
    let record = ReactionRoleMessage {
        id: generate_config_id(),
        message_id: message.id.to_string(),
        channel_id: channel_id.to_string(),
        guild_id: guild_id.to_string(),
        title: if target.is_some() {
            format!("Existing Message ({})", message.id)
        } else if state.title.is_empty() {
            "Reaction Roles".to_string()
        } else {
            state.title.clone()
        },
        entries: entries.to_vec(),
        created_at: now,
        updated_at: now,
        created_by: interaction.user.id.to_string(),
    };

    match add_message(record.clone()).await {
        Ok(true) => {
            let synced = apply_reactions(ctx, &message, entries).await;
            let content = if synced {
                format!("✅ Saved reaction roles.\nConfig ID: `{}`", record.id)
            } else {
                format!(
                    "⚠️ Config saved, but some reactions failed to sync.\nConfig ID: `{}`",
                    record.id
                )
            };
            wizard.close(ctx, &content).await?;
        }
        Ok(false) | Err(_) => {
            let mut cleaned = target.is_some();
            if target.is_none() {
                cleaned = message.delete(&ctx.http).await.is_ok();
            }
            let content = if cleaned {
                "❌ Config failed to save. No reactions were added."
            } else {
                "⚠️ Config failed to save. The new message could not be deleted; no reactions were added."
            };
            wizard.close(ctx, content).await?;
        }
    }
    Ok(())
}

async fn list_execute(ctx: Context, _app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    defer(&ctx, &interaction).await;
    let Some(guild_id) = interaction.guild_id else {
        edit_content(
            &ctx,
            &interaction,
            "No reaction role messages configured in this server.",
        )
        .await;
        return Ok(());
    };
    let pages = list_pages(&guild_messages(&guild_id.to_string()).await?);
    let Some((first, rest)) = pages.split_first() else {
        edit_content(
            &ctx,
            &interaction,
            "No reaction role messages configured in this server.",
        )
        .await;
        return Ok(());
    };
    let _ = interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new().embeds(vec![first.clone()]),
        )
        .await;
    for page in rest {
        let _ = interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .embed(page.clone())
                    .ephemeral(true),
            )
            .await;
    }
    Ok(())
}

async fn delete_execute(
    ctx: Context,
    _app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    defer(&ctx, &interaction).await;
    let Some(guild_id) = interaction.guild_id else {
        edit_content(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let Some(id) = option_string(&interaction, "config_id") else {
        edit_content(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let removed = match remove_message(id, &guild_id.to_string()).await {
        Ok(removed) => removed,
        Err(_) => {
            edit_content(&ctx, &interaction, "Failed to delete reaction role.").await;
            return Ok(());
        }
    };
    let Some(record) = removed else {
        edit_content(&ctx, &interaction, "Reaction role not found!").await;
        return Ok(());
    };
    let mut synced = true;
    if option_bool(&interaction, "delete_message").unwrap_or(false) {
        let channel = record.channel_id.parse::<u64>().ok().map(ChannelId::new);
        let message = record.message_id.parse::<u64>().ok().map(MessageId::new);
        match (channel, message) {
            (Some(channel), Some(message)) => {
                if let Err(error) = channel.delete_message(&ctx.http, message).await {
                    synced = false;
                    root()
                        .scope("rr delete")
                        .warn_with("Failed to delete Discord message", &error);
                }
            }
            _ => synced = false,
        }
    }
    edit_content(
        &ctx,
        &interaction,
        if synced {
            "✅ Deleted reaction role config."
        } else {
            "⚠️ Config deleted, but the Discord message could not be deleted."
        },
    )
    .await;
    Ok(())
}

async fn mutate_role(
    ctx: Context,
    _app: Arc<App>,
    interaction: CommandInteraction,
    adding: bool,
) -> Result<()> {
    defer(&ctx, &interaction).await;
    let scope = if adding { "rr add" } else { "rr remove" };
    let Some(guild_id) = interaction.guild_id else {
        edit_content(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };
    let Some(id) = option_string(&interaction, "config_id") else {
        edit_content(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };
    let emoji = option_string(&interaction, "emoji")
        .unwrap_or_default()
        .trim()
        .to_string();
    let role_id = option_role(&interaction, "role");

    if adding {
        let parsed = parse_emoji(&emoji);
        if emoji.is_empty()
            || (parsed.id.is_some()
                && !guild_emojis(&ctx, guild_id).contains(&EmojiId::new(
                    parsed
                        .id
                        .as_deref()
                        .unwrap_or_default()
                        .parse()
                        .unwrap_or_default(),
                )))
        {
            edit_content(&ctx, &interaction, "Custom emoji not found in this server!").await;
            return Ok(());
        }
        match role_id {
            Some(role) if assignable(&ctx, guild_id, role) => {}
            _ => {
                edit_content(
                    &ctx,
                    &interaction,
                    "I cannot assign that role (managed role or hierarchy too high)!",
                )
                .await;
                return Ok(());
            }
        }
    }

    let guild_key = guild_id.to_string();
    let Some(snapshot) = guild_messages(&guild_key)
        .await?
        .into_iter()
        .find(|message| message.id == id)
    else {
        edit_content(&ctx, &interaction, "Reaction role message not found!").await;
        return Ok(());
    };

    // fetching is best-effort; failures only skip the Discord-side sync.
    let (channel_id, message_id) = match snapshot.channel_id.parse::<u64>() {
        Ok(channel_id) => (ChannelId::new(channel_id), snapshot.message_id.clone()),
        Err(_) => {
            edit_content(&ctx, &interaction, "Reaction role message not found!").await;
            return Ok(());
        }
    };
    let fetched = fetch_message(&ctx, channel_id, &message_id).await;
    let bot_id = ctx.cache.current_user().id;
    let owned = fetched
        .as_ref()
        .is_some_and(|message| message.author.id == bot_id);
    let previous_entries = snapshot.entries.clone();
    let base_description = fetched
        .as_ref()
        .and_then(|message| message.embeds.first())
        .and_then(|embed| embed.description.clone())
        .unwrap_or_default();

    let mut rendered: Option<Vec<CreateEmbed>> = None;
    let updated = update_message(id, &guild_key, |current| {
        let proposed = change_entry(
            current,
            &emoji,
            if adding {
                role_id.map(|role| ReactionRoleEntry {
                    emoji: emoji.clone(),
                    role_id: role.to_string(),
                    emoji_id: None,
                    emoji_name: None,
                    emoji_animated: None,
                })
            } else {
                None
            },
        )?;
        if let (true, Some(message)) = (owned, &fetched) {
            let embeds = render_updated_embeds(
                message,
                &base_description,
                &previous_entries,
                &proposed.entries,
            )?;
            rendered = Some(embeds);
        }
        Ok(proposed)
    })
    .await;

    let updated = match updated {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            edit_content(&ctx, &interaction, "Reaction role message not found!").await;
            return Ok(());
        }
        Err(error) => {
            edit_content(
                &ctx,
                &interaction,
                &format!("❌ Config not changed: {error}"),
            )
            .await;
            return Ok(());
        }
    };

    let mut synced = fetched.is_some();
    if let Some(mut message) = fetched.clone() {
        let reaction = reaction_type(&emoji);
        if adding {
            if message.react(&ctx.http, reaction).await.is_err() {
                synced = false;
                root()
                    .scope(scope)
                    .warn(format!("Failed to sync reaction on {}", updated.message_id));
            }
        } else if message
            .reactions
            .iter()
            .any(|item| emojis_equal(&reaction_string(&item.reaction_type), &emoji))
            && message
                .delete_reaction(&ctx.http, Some(bot_id), reaction)
                .await
                .is_err()
        {
            synced = false;
            root().scope(scope).warn(format!(
                "Failed to remove reaction from {}",
                updated.message_id
            ));
        }
        if let Some(embeds) = rendered.take()
            && message
                .edit(&ctx.http, EditMessage::new().embeds(embeds))
                .await
                .is_err()
        {
            synced = false;
            root()
                .scope(scope)
                .warn(format!("Failed to sync embed on {}", updated.message_id));
        }
    }

    edit_content(
        &ctx,
        &interaction,
        if synced {
            if adding {
                "✅ Role added to config and message synced."
            } else {
                "✅ Role removed from config and message synced."
            }
        } else {
            "⚠️ Config saved, but the Discord message did not fully sync."
        },
    )
    .await;
    Ok(())
}

fn render_updated_embeds(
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

fn reaction_string(emoji: &ReactionType) -> String {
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

fn parse_hex_color(value: &str) -> Option<u32> {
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

    fn entry(emoji: &str, role: &str) -> ReactionRoleEntry {
        ReactionRoleEntry {
            emoji: emoji.into(),
            role_id: role.into(),
            emoji_id: None,
            emoji_name: None,
            emoji_animated: None,
        }
    }

    fn config(entries: Vec<ReactionRoleEntry>) -> ReactionRoleMessage {
        ReactionRoleMessage {
            id: "rr_1".into(),
            message_id: "8".into(),
            channel_id: "2".into(),
            guild_id: "1".into(),
            title: "title".into(),
            entries,
            created_at: 0,
            updated_at: 0,
            created_by: "9".into(),
        }
    }

    #[test]
    fn change_entry_adds_removes_and_rejects_conflicts() {
        let base = config(vec![entry("😭", "1")]);
        let added = change_entry(&base, "🤙", Some(entry("🤙", "2"))).expect("added");
        assert_eq!(added.entries.len(), 2);

        assert!(change_entry(&base, "😭", Some(entry("😭", "2"))).is_err());
        assert!(change_entry(&base, "🤙", None).is_err());

        let removed = change_entry(&base, "😭", None).expect("removed");
        assert!(removed.entries.is_empty());

        let custom = config(vec![entry("<:kek:123456789012345678>", "1")]);
        assert!(
            change_entry(
                &custom,
                "<a:kek:123456789012345678>",
                Some(entry("<a:kek:123456789012345678>", "2"))
            )
            .is_err()
        );
    }

    #[test]
    fn split_respects_char_boundaries() {
        let (head, tail) = split_chars("😭abc", 2);
        assert_eq!(head, "😭a");
        assert_eq!(tail, "bc");
    }
}
