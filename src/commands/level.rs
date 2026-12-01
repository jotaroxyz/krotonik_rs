use std::sync::Arc;

use anyhow::Result;
use chrono::Local;
use serenity::all::{
    CommandInteraction, CreateAllowedMentions, CreateEmbed, CreateEmbedFooter,
    CreateInteractionResponse, CreateInteractionResponseMessage,
};
use serenity::client::Context;

use super::{Command, dispatch};
use crate::app::App;
use crate::modules::level_system::service::LevelSystem;
use crate::modules::level_system::state::{activity_footer, bounded};

pub fn command() -> Command {
    Command::new("level", "Show your live activity profile")
        .dm_permission(false)
        .run(|ctx, app, interaction| Box::pin(execute(ctx, app, interaction)))
}

async fn execute(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    let profile = match app.service::<LevelSystem>().await {
        Some(service) => service.profile(interaction.guild_id, interaction.user.id),
        None => None,
    };
    let Some(profile) = profile else {
        dispatch::reply_ephemeral(
            &ctx,
            &interaction,
            "Activity profile is unavailable in this server.",
        )
        .await;
        return Ok(());
    };

    let mut embed = CreateEmbed::new()
        .color(0x000080u32)
        .title("Your activity")
        .field("XP", bounded(&profile.xp), true)
        .field("Level", bounded(&profile.level), true)
        .field("XP to next level", bounded(&profile.remaining_xp), true)
        .field("Voice minutes", bounded(&profile.voice_minutes), true);
    if let Some(rank) = profile.xp_rank {
        embed = embed.field("XP rank", format!("#{rank}"), true);
    }
    if let Some(rank) = profile.voice_rank {
        embed = embed.field("Voice rank", format!("#{rank}"), true);
    }
    let mut footer = CreateEmbedFooter::new(activity_footer(Local::now()));
    if let Some(icon) = crate::config::owner_icon() {
        footer = footer.icon_url(icon);
    }
    embed = embed.footer(footer);

    interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(embed)
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await?;
    Ok(())
}
