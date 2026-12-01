//! Shared Discord interaction plumbing: ephemeral replies, REST deadlines and embed footers.

use std::time::Duration;

use serenity::all::{
    CommandInteraction, CreateAllowedMentions, CreateEmbedFooter, CreateInteractionResponse,
    CreateInteractionResponseFollowup, CreateInteractionResponseMessage, EditInteractionResponse,
};
use serenity::client::Context;

/// Ceiling for a single REST round trip before the caller gives up.
pub const REST_DEADLINE: Duration = Duration::from_secs(5);

/// Whether the value is a discord snowflake: 17 to 20 ASCII digits.
pub fn is_snowflake(value: &str) -> bool {
    (17..=20).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// Ephemeral reply that falls back to a follow-up when the interaction is already acknowledged.
pub async fn reply_ephemeral(ctx: &Context, interaction: &CommandInteraction, content: &str) {
    let response = interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true),
            ),
        )
        .await;
    if response.is_err() {
        let _ = interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content(content)
                    .ephemeral(true),
            )
            .await;
    }
}

/// Acknowledges the interaction with a deferred ephemeral response.
pub async fn defer_ephemeral(ctx: &Context, interaction: &CommandInteraction) {
    let _ = interaction.defer_ephemeral(&ctx.http).await;
}

/// Replaces the deferred response text with mentions suppressed.
pub async fn edit_response(ctx: &Context, interaction: &CommandInteraction, content: &str) {
    let _ = interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(content)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await;
}

/// Embed footer carrying the configured owner icon.
pub fn owner_footer(text: String) -> CreateEmbedFooter {
    let mut footer = CreateEmbedFooter::new(text);
    if let Some(icon) = crate::config::owner_icon() {
        footer = footer.icon_url(icon);
    }
    footer
}
