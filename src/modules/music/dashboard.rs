//! The dashboard and queue embeds plus their controls.
//!
//! Every custom id is prefixed with [`PREFIX`] so a restarted bot can sweep its stale
//! dashboard out of `channels.music` without touching other messages.

use chrono::Local;
use serenity::all::{
    ActionRowComponent, Button, ButtonKind, ButtonStyle, ChannelId, CreateActionRow, CreateButton,
    CreateEmbed, CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, GetMessages,
    Message, SelectMenu, UserId,
};
use serenity::http::Http;

use crate::discord;

pub const PREFIX: &str = "music:";
pub const PAUSE: &str = "music:pause";
pub const RESUME: &str = "music:resume";
pub const SKIP: &str = "music:skip";
pub const ADD: &str = "music:add";
pub const REMOVE: &str = "music:remove";
/// Custom id of the "add a track" modal.
pub const MODAL: &str = "music:add";

/// Upcoming entries rendered in the select menu (the Discord limit).
const REMOVE_OPTIONS: usize = 25;
/// Upper bound for one embed description; Discord rejects more than 4096 characters.
const DESCRIPTION_LIMIT: usize = 3900;

pub struct TrackView {
    pub title: String,
    pub duration: Option<u64>,
    pub thumbnail: Option<String>,
}

pub struct QueueView {
    pub id: u64,
    pub title: String,
    pub duration: Option<u64>,
}

pub struct View {
    pub current: Option<TrackView>,
    pub paused: bool,
    pub position: u64,
    /// At most [`REMOVE_OPTIONS`] entries, so the embed and the select menu agree.
    pub queue: Vec<QueueView>,
    /// Queue entries beyond the rendered ones.
    pub hidden: usize,
}

/// Removes the markdown Discord would interpret and caps the length of a YouTube title.
pub fn safe_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| match character {
            '@' | '`' | '*' | '_' | '~' | '|' | '<' | '>' | '\\' | '[' | ']' => ' ',
            // bidi overrides would let a title spoof the rest of the dashboard
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => ' ',
            character if character.is_control() => ' ',
            character => character,
        })
        .take(180)
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.is_empty() {
        "Untitled".to_string()
    } else {
        trimmed
    }
}

fn clip(value: &str, limit: usize) -> String {
    let mut clipped: String = value.chars().take(limit).collect();
    if value.chars().count() > limit {
        // the ellipsis replaces the last kept character, so the result still fits `limit`
        clipped.pop();
        clipped.push('…');
    }
    clipped
}

fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Elapsed time plus a ten-cell bar while the duration is known.
pub fn progress(position: u64, duration: Option<u64>) -> String {
    let Some(duration) = duration.filter(|duration| *duration > 0) else {
        return format!("`{}`", clock(position));
    };
    let elapsed = position.min(duration);
    let percent = elapsed * 100 / duration;
    let filled = (percent / 10) as usize;
    format!(
        "`{} / {}`\n{}{} {percent}% · {} left",
        clock(elapsed),
        clock(duration),
        "█".repeat(filled),
        "░".repeat(10 - filled),
        clock(duration - elapsed),
    )
}

/// Dashboard and queue, as two embeds and the control rows.
pub fn render(view: &View) -> (Vec<CreateEmbed>, Vec<CreateActionRow>) {
    let (title, color) = match (&view.current, view.paused) {
        (None, _) => ("Idle", 0x000080u32),
        (Some(_), true) => ("Paused", 0xff0000u32),
        (Some(_), false) => ("Now playing", 0x000080u32),
    };
    let date = Local::now().format("%H:%M - %d/%m/%y");
    let nickname = crate::config::owner_info().nickname.unwrap_or_default();
    let nickname = if nickname.trim().is_empty() {
        "owner".to_string()
    } else {
        safe_title(&nickname)
    };
    let footer = discord::owner_footer(format!("made by {nickname} • {date}"));

    let mut now = CreateEmbed::new().color(color).title(title).footer(footer);
    if let Some(current) = &view.current {
        now = now.description(format!("**{}**", current.title)).field(
            "Progress",
            progress(view.position, current.duration),
            false,
        );
        if let Some(thumbnail) = &current.thumbnail {
            now = now.thumbnail(thumbnail);
        }
    }

    let mut queue = CreateEmbed::new().color(color).title("Queue");
    if view.queue.is_empty() {
        queue = queue.description("Queue is empty");
    } else {
        let mut description = String::new();
        for item in &view.queue {
            let duration = item
                .duration
                .map(|duration| format!(" · {}", clock(duration)))
                .unwrap_or_default();
            let line = format!("`#{}` **{}{duration}**\n", item.id, item.title);
            if description.len() + line.len() > DESCRIPTION_LIMIT {
                description.push('…');
                break;
            }
            description.push_str(&line);
        }
        if view.hidden > 0 {
            description.push_str(&format!("\n…and {} more", view.hidden));
        }
        queue = queue.description(description);
    }

    (vec![now, queue], controls(view))
}

fn controls(view: &View) -> Vec<CreateActionRow> {
    let playing = view.current.is_some();
    let mut rows = vec![CreateActionRow::Buttons(vec![
        CreateButton::new(RESUME)
            .style(ButtonStyle::Success)
            .label("Resume")
            .disabled(!playing || !view.paused),
        CreateButton::new(PAUSE)
            .style(ButtonStyle::Secondary)
            .label("Pause")
            .disabled(!playing || view.paused),
        CreateButton::new(SKIP)
            .style(ButtonStyle::Danger)
            .label("Skip")
            .disabled(!playing),
        CreateButton::new(ADD)
            .style(ButtonStyle::Primary)
            .label("Add"),
    ])];
    if !view.queue.is_empty() {
        let options = view
            .queue
            .iter()
            .take(REMOVE_OPTIONS)
            .map(|item| {
                CreateSelectMenuOption::new(
                    clip(&format!("#{} {}", item.id, item.title), 100),
                    item.id.to_string(),
                )
            })
            .collect();
        rows.push(CreateActionRow::SelectMenu(
            CreateSelectMenu::new(REMOVE, CreateSelectMenuKind::String { options })
                .placeholder("Remove a track from the queue"),
        ));
    }
    rows
}

/// Deletes dashboards left behind by a previous run: bot messages carrying our controls.
pub async fn sweep(http: &Http, channel: ChannelId, bot: UserId) {
    let mut before = None;
    // Bounded paging: enough to reach a dashboard left by an earlier run, not the whole channel.
    for _ in 0..5 {
        let mut request = GetMessages::new().limit(100);
        if let Some(id) = before {
            request = request.before(id);
        }
        let Ok(messages) = channel.messages(http, request).await else {
            return;
        };
        let full = messages.len() == 100;
        before = messages.last().map(|message| message.id);
        for message in messages {
            if message.author.id == bot && is_dashboard(&message) {
                let _ = message.delete(http).await;
            }
        }
        if !full || before.is_none() {
            return;
        }
    }
}

fn is_dashboard(message: &Message) -> bool {
    message.components.iter().any(|row| {
        row.components.iter().any(|component| match component {
            ActionRowComponent::Button(Button {
                data: ButtonKind::NonLink { custom_id, .. },
                ..
            }) => custom_id.starts_with(PREFIX),
            ActionRowComponent::SelectMenu(SelectMenu { custom_id, .. }) => custom_id
                .as_deref()
                .is_some_and(|custom_id| custom_id.starts_with(PREFIX)),
            _ => false,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(current: Option<TrackView>, paused: bool, position: u64) -> View {
        View {
            current,
            paused,
            position,
            queue: Vec::new(),
            hidden: 0,
        }
    }

    fn track() -> TrackView {
        TrackView {
            title: "A song".into(),
            duration: Some(200),
            thumbnail: None,
        }
    }

    fn json(value: &impl serde::Serialize) -> serde_json::Value {
        serde_json::to_value(value).expect("serializable builder")
    }

    #[test]
    fn titles_lose_markdown_and_control_characters() {
        assert_eq!(safe_title("  **hi**  @everyone\u{7} "), "hi everyone");
        assert_eq!(safe_title("a\u{202e}b"), "a b");
        assert_eq!(safe_title("   "), "Untitled");
        assert_eq!(safe_title(&"x".repeat(300)).chars().count(), 180);
    }

    #[test]
    fn progress_bar_uses_the_duration() {
        let text = progress(50, Some(200));
        assert!(text.contains("`0:50 / 3:20`"), "{text}");
        assert!(text.contains("25%"), "{text}");
        assert!(text.contains("2:30 left"), "{text}");
        assert_eq!(progress(65, None), "`1:05`");
        assert_eq!(progress(999, Some(200)), progress(200, Some(200)));
    }

    #[test]
    fn dashboard_states_drive_the_title_and_controls() {
        let (embeds, rows) = render(&view(Some(track()), false, 10));
        assert_eq!(json(&embeds[0])["title"], "Now playing");
        assert_eq!(json(&embeds[1])["title"], "Queue");
        // one row: queue is empty, so no select menu.
        assert_eq!(rows.len(), 1);

        let (embeds, _) = render(&view(Some(track()), true, 10));
        assert_eq!(json(&embeds[0])["title"], "Paused");

        let (embeds, rows) = render(&view(None, false, 0));
        assert_eq!(json(&embeds[0])["title"], "Idle");
        assert_eq!(json(&embeds[1])["description"], "Queue is empty");
        // idle keeps the Add button so a track can be queued from the dashboard.
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn queue_renders_ids_and_adds_the_select_menu() {
        let mut view = view(Some(track()), false, 10);
        view.queue = vec![QueueView {
            id: 7,
            title: "Next".into(),
            duration: Some(61),
        }];
        let (embeds, rows) = render(&view);
        let description = json(&embeds[1])["description"]
            .as_str()
            .expect("queue description")
            .to_string();
        assert!(description.contains("`#7`"), "{description}");
        assert!(description.contains("1:01"), "{description}");
        assert_eq!(rows.len(), 2);
        assert_eq!(json(&rows[1])["components"][0]["custom_id"], REMOVE);

        view.hidden = 3;
        let (embeds, _) = render(&view);
        let description = json(&embeds[1])["description"]
            .as_str()
            .expect("queue description")
            .to_string();
        assert!(description.contains("and 3 more"), "{description}");
    }

    #[test]
    fn clips_long_labels() {
        assert_eq!(clip("abc", 2), "a…");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip(&"x".repeat(300), 100).chars().count(), 100);
    }
}
