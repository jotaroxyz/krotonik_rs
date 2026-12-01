//! Discord log forwarding.
//!
//! Port of `src/modules/logger/index.ts`: batches go to `channels.logs` through the logger's
//! queue. An unconfigured or unsendable destination disables mirroring and leaves console
//! logging untouched.

use std::sync::Arc;

use anyhow::{Result, bail};
use serenity::all::{Channel, ChannelId, ChannelType, CreateAllowedMentions, CreateMessage};
use serenity::async_trait;

use super::{BotContext, Module};
use crate::logger::{self, root};
use crate::storage::{self, Key, Value};

pub struct LoggerModule;

#[async_trait]
impl Module for LoggerModule {
    fn name(&self) -> &'static str {
        "logger"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["storage"]
    }

    fn post_ready(&self) -> bool {
        true
    }

    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        let diagnostic = root().scope("logger");
        let channels = match storage::get(Key::Channels).await? {
            Some(Value::Map(channels)) => channels,
            _ => Default::default(),
        };
        let Some(logs) = channels.get("logs").cloned() else {
            diagnostic.warn("No valid channels.logs configured; Discord logging disabled");
            logger::disable_log_sink();
            return Ok(());
        };
        if channels.get("music") == Some(&logs) {
            diagnostic.warn("channels.logs equals channels.music; Discord logging disabled");
            logger::disable_log_sink();
            return Ok(());
        }
        if !(17..=20).contains(&logs.len()) || !logs.bytes().all(|byte| byte.is_ascii_digit()) {
            diagnostic.warn("No valid channels.logs configured; Discord logging disabled");
            logger::disable_log_sink();
            return Ok(());
        }
        let channel_id = ChannelId::new(logs.parse().unwrap_or_default());
        let channel = match channel_id.to_channel(&ctx.http).await {
            Ok(channel) => channel,
            Err(error) => {
                diagnostic.error(format!("Discord logging unavailable: {error}"));
                logger::disable_log_sink();
                return Ok(());
            }
        };
        let Channel::Guild(channel) = &channel else {
            bail!("Log channel is not sendable");
        };
        if !matches!(
            channel.kind,
            ChannelType::Text
                | ChannelType::News
                | ChannelType::PublicThread
                | ChannelType::PrivateThread
        ) {
            bail!("Log channel is not sendable");
        }

        let http = ctx.http.clone();
        logger::install_log_sink(Arc::new(move |content: String| {
            let http = http.clone();
            Box::pin(async move {
                let _ = channel_id
                    .send_message(
                        &http,
                        CreateMessage::new()
                            .content(content)
                            .allowed_mentions(CreateAllowedMentions::new()),
                    )
                    .await;
            })
        }));
        Ok(())
    }

    async fn shutdown(&self, _ctx: &BotContext) -> Result<()> {
        logger::close_log_sink(std::time::Duration::from_secs(2)).await;
        Ok(())
    }
}
