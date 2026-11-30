use anyhow::Result;
use serenity::async_trait;

use super::{BotContext, Module};
use crate::storage::{self, DatabaseUrl};

pub struct Storage {
    spec: DatabaseUrl,
}

impl Storage {
    pub fn new(spec: DatabaseUrl) -> Self {
        Self { spec }
    }
}

#[async_trait]
impl Module for Storage {
    fn name(&self) -> &'static str {
        "storage"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    async fn initialize(&self, _ctx: &BotContext) -> Result<()> {
        storage::init(&self.spec).await?;
        Ok(())
    }

    async fn shutdown(&self, _ctx: &BotContext) -> Result<()> {
        storage::close().await;
        Ok(())
    }
}
