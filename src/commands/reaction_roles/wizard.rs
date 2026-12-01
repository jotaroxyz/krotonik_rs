use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use serenity::all::{
    ButtonStyle, Channel, ChannelId, ChannelType, CommandInteraction, ComponentInteraction,
    CreateActionRow, CreateButton, CreateEmbed, CreateInputText, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, CreateSelectMenu, CreateSelectMenuKind,
    CreateSelectMenuOption, EmojiId, GuildId, InputTextStyle, Message, ModalInteraction,
    Permissions,
};
use serenity::client::Context;

use super::MAX_ENTRIES;
use super::crud::{apply_reactions, assignable, bot_permissions, fetch_message, guild_emojis};
use super::embed::{EmbedState, build_embed, parse_hex_color, preview, validate_embed};
use crate::app::App;
use crate::commands::option_channel;
use crate::discord;
use crate::logger::root;
use crate::modules::reaction_roles::emoji::{emojis_equal, parse_emoji};
use crate::modules::reaction_roles::messages::{add_message, generate_config_id, guild_messages};
use crate::modules::reaction_roles::wizard::{EDIT_TIMEOUT, FLOW_TIMEOUT, Wizard, bounded_label};
use crate::storage::{ReactionRoleEntry, ReactionRoleMessage};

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

pub(super) async fn create_execute(
    ctx: Context,
    app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    discord::defer_ephemeral(&ctx, &interaction).await;
    let _ = app;
    let Some(guild_id) = interaction.guild_id else {
        discord::edit_response(&ctx, &interaction, "Bot not in this guild!").await;
        return Ok(());
    };
    let Some(channel_id) = option_channel(&interaction, "channel") else {
        discord::edit_response(&ctx, &interaction, "Bot not in this guild!").await;
        return Ok(());
    };
    let channel = match channel_id.to_channel(&ctx.http).await {
        Ok(Channel::Guild(channel))
            if channel.kind == ChannelType::Text && channel.guild_id == guild_id =>
        {
            channel
        }
        _ => {
            discord::edit_response(&ctx, &interaction, "Bot not in this guild!").await;
            return Ok(());
        }
    };
    let permissions = bot_permissions(&ctx, guild_id, &channel).unwrap_or_else(Permissions::empty);
    if !permissions.contains(Permissions::SEND_MESSAGES | Permissions::ADD_REACTIONS) {
        discord::edit_response(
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
        if !discord::is_snowflake(&id) {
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
