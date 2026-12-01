//! Interaction wizard used by `/rr create`.
//!
//! The TypeScript wizard awaits one component or modal at a time with a timeout. serenity's
//! collectors provide the same primitive; custom ids carry the session, step and action so a
//! stale button from an earlier render is ignored.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use serenity::all::{
    CommandInteraction, ComponentInteraction, ComponentInteractionCollector, CreateActionRow,
    CreateEmbed, CreateInteractionResponse, CreateModal, EditInteractionResponse, ModalInteraction,
    ModalInteractionCollector, UserId,
};
use serenity::client::Context;

pub const FLOW_TIMEOUT: Duration = Duration::from_secs(120);
pub const EDIT_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Wizard {
    session: String,
    counter: AtomicU64,
    ids: Mutex<HashMap<String, String>>,
    closed: AtomicBool,
    user: UserId,
    interaction: CommandInteraction,
}

impl Wizard {
    pub fn new(interaction: &CommandInteraction) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        Self {
            session: format!("{nanos:x}"),
            counter: AtomicU64::new(0),
            ids: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            user: interaction.user.id,
            interaction: interaction.clone(),
        }
    }

    /// Allocates a fresh custom id for an action and remembers it for `wait`.
    pub fn id(&self, action: &str) -> String {
        let step = self.counter.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}:{step}:{}", self.session, bounded_label(action, 32));
        self.ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.clone(), action.to_string());
        id
    }

    pub async fn render(
        &self,
        ctx: &Context,
        embeds: Vec<CreateEmbed>,
        components: Vec<CreateActionRow>,
    ) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("Wizard is closed.");
        }
        self.interaction
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .embeds(embeds)
                    .components(components),
            )
            .await?;
        Ok(())
    }

    pub async fn wait(
        &self,
        ctx: &Context,
        timeout: Duration,
    ) -> Result<(ComponentInteraction, String)> {
        let expected: HashMap<String, String> = self
            .ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let user = self.user;
        let filter = move |interaction: &ComponentInteraction| {
            interaction.user.id == user && expected.contains_key(&interaction.data.custom_id)
        };
        let response = ComponentInteractionCollector::new(ctx.shard.clone())
            .timeout(timeout)
            .filter(filter)
            .next()
            .await;
        let Some(response) = response else {
            self.close(ctx, "⏰ Timed out.").await?;
            bail!("wizard timed out");
        };
        let action = self
            .ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&response.data.custom_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown wizard action"))?;
        self.ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        Ok((response, action))
    }

    /// Shows a modal and waits for its submission.
    pub async fn modal(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
        title: &str,
        fields: Vec<CreateActionRow>,
        timeout: Duration,
    ) -> Result<ModalInteraction> {
        let id = self.id("modal");
        component
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Modal(
                    CreateModal::new(id.clone(), bounded_label(title, 45)).components(fields),
                ),
            )
            .await?;
        let user = self.user;
        let filter = move |interaction: &ModalInteraction| {
            interaction.data.custom_id == id && interaction.user.id == user
        };
        let response = ModalInteractionCollector::new(ctx.shard.clone())
            .timeout(timeout)
            .filter(filter)
            .next()
            .await;
        let Some(response) = response else {
            self.close(ctx, "⏰ Timed out.").await?;
            bail!("wizard modal timed out");
        };
        Ok(response)
    }

    pub async fn close(&self, ctx: &Context, content: &str) -> Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.interaction
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .content(content)
                    .embeds(Vec::new())
                    .components(Vec::new()),
            )
            .await?;
        Ok(())
    }
}

/// Discord limits: 45 characters for modal titles, 100 for select options, 80 for buttons.
pub fn bounded_label(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let end = limit.saturating_sub(1);
    let mut truncated: String = value.chars().take(end).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_labels_keep_short_values() {
        assert_eq!(bounded_label("short", 80), "short");
        assert_eq!(bounded_label("😭😭😭😭", 80), "😭😭😭😭");
    }

    #[test]
    fn bounded_labels_truncate_at_character_boundaries() {
        let label = bounded_label(&"😭".repeat(50), 10);
        assert_eq!(label.chars().count(), 10);
        assert!(label.ends_with('…'));
    }
}
