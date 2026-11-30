//! Console logger with best-effort Discord mirroring.
//!
//! Records are colourised, queued and drained in batches to a sink that the Discord
//! log channel installs. The console remains authoritative; mirroring never blocks
//! logging and a failed delivery is reported to stderr only.

use std::collections::VecDeque;
use std::fmt::{Debug, Display};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    fn as_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Debug,
            2 => Self::Warn,
            3 => Self::Error,
            _ => Self::Info,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Self::Debug => "\x1b[36m",
            Self::Info => "\x1b[32m",
            Self::Warn => "\x1b[33m",
            Self::Error => "\x1b[31m",
        }
    }
}

pub type DeliverFuture = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
/// Delivers one already-formatted Discord message body.
pub type LogSink = Arc<dyn Fn(String) -> DeliverFuture + Send + Sync>;

const MAX_ENTRIES: usize = 200;
const MAX_BYTES: usize = 256 * 1024;
const PREFIX: &str = "```ansi\n";
const SUFFIX: &str = "\n```";
const RESET: &str = "\x1b[0m";
/// Discord counts UTF-16 code units against this limit.
const MAX_CONTENT: usize = 2000 - PREFIX.len() - SUFFIX.len();
const DEBOUNCE: Duration = Duration::from_millis(3000);
const TRUNCATED: &str = "… [truncated]";

struct Queue {
    items: VecDeque<String>,
    bytes: usize,
    sink: Option<LogSink>,
    closed: bool,
    draining: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    work: Notify,
}

fn shared() -> &'static Arc<Shared> {
    static SHARED: LazyLock<Arc<Shared>> = LazyLock::new(|| {
        Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                sink: None,
                closed: false,
                draining: false,
            }),
            work: Notify::new(),
        })
    });
    &SHARED
}

/// Logging is synchronous, so a short blocking lock is correct and never held across an await.
fn lock_queue() -> MutexGuard<'static, Queue> {
    shared()
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

static CONSUMER_STARTED: AtomicBool = AtomicBool::new(false);

/// Installs the mirror sink and starts the delivery loop on first use.
pub fn install_log_sink(sink: LogSink) {
    {
        let mut queue = lock_queue();
        if queue.closed || queue.draining {
            return;
        }
        queue.sink = Some(sink);
    }
    if !CONSUMER_STARTED.swap(true, Ordering::SeqCst) {
        tokio::spawn(delivery_loop());
    }
    shared().work.notify_one();
}

/// Null sink: drops buffered records and stops forwarding.
pub fn disable_log_sink() {
    finish();
}

/// Stops accepting records, drains within `deadline`, then discards the rest.
pub async fn close_log_sink(deadline: Duration) {
    lock_queue().draining = true;
    let drain = async { while send_batch().await {} };
    let _ = tokio::time::timeout(deadline, drain).await;
    finish();
}

fn finish() {
    let mut queue = lock_queue();
    queue.closed = true;
    queue.sink = None;
    queue.items.clear();
    queue.bytes = 0;
}

async fn delivery_loop() {
    loop {
        shared().work.notified().await;
        loop {
            tokio::time::sleep(DEBOUNCE).await;
            if !send_batch().await || lock_queue().closed {
                break;
            }
        }
    }
}

/// Sends at most one Discord message. Returns whether anything was taken from the queue.
async fn send_batch() -> bool {
    let (sink, content) = {
        let mut queue = lock_queue();
        if queue.closed {
            return false;
        }
        let Some(sink) = queue.sink.clone() else {
            return false;
        };
        let mut content = String::new();
        let mut units = 0;
        while let Some(next) = queue.items.front() {
            let width = utf16_len(next);
            let extra = width + usize::from(!content.is_empty());
            if units + extra > MAX_CONTENT {
                break;
            }
            if !content.is_empty() {
                content.push('\n');
                units += 1;
            }
            content.push_str(next);
            units += width;
            queue.bytes = queue.bytes.saturating_sub(next.len());
            queue.items.pop_front();
        }
        (sink, content)
    };
    if content.is_empty() {
        return false;
    }
    sink(format!("{PREFIX}{content}{SUFFIX}")).await;
    true
}

/// Enqueues a colourised line for mirroring. Bounded and lossy by design.
fn forward(line: &str, level: LogLevel) {
    let color = level.color();
    let limit = MAX_CONTENT - color.len() - RESET.len();

    let mut text = sanitize(line);
    if utf16_len(&text) > limit {
        text = truncate_utf16(&text, limit - utf16_len(TRUNCATED));
        text.push_str(TRUNCATED);
    }
    let text = format!("{color}{text}{RESET}");
    let size = text.len();

    let mut queue = lock_queue();
    if queue.closed || queue.draining {
        return;
    }
    while !queue.items.is_empty()
        && (queue.items.len() >= MAX_ENTRIES || queue.bytes + size > MAX_BYTES)
    {
        if let Some(dropped) = queue.items.pop_front() {
            queue.bytes = queue.bytes.saturating_sub(dropped.len());
        }
    }
    queue.items.push_back(text);
    queue.bytes += size;
    drop(queue);
    shared().work.notify_one();
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Cuts at a char boundary so the result is at most `limit` UTF-16 code units.
fn truncate_utf16(value: &str, limit: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        end = index + character.len_utf8();
    }
    value[..end].to_string()
}

/// Removes terminal escape sequences, control characters and code-fence breakers.
fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if next.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            _ => out.push(c),
        }
    }
    // Escape every backtick that starts a fence, including runs of four or more.
    while out.contains("```") {
        out = out.replacen("```", "`\u{200b}``", 1);
    }
    out
}

static ROOT_LEVEL: AtomicU8 = AtomicU8::new(1); // LogLevel::Info

/// Changes the level used by `root()` and every scope created from it.
pub fn set_root_level(level: LogLevel) {
    ROOT_LEVEL.store(level.as_u8(), Ordering::Relaxed);
}

fn root_level() -> LogLevel {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let level = std::env::var("LOG_LEVEL")
            .ok()
            .and_then(|value| LogLevel::parse(&value))
            .unwrap_or(LogLevel::Info);
        ROOT_LEVEL.store(level.as_u8(), Ordering::Relaxed);
    });
    LogLevel::from_u8(ROOT_LEVEL.load(Ordering::Relaxed))
}

#[derive(Clone)]
pub struct Logger {
    /// None follows the root level.
    level: Option<LogLevel>,
    scope: String,
    mirror: bool,
}

impl Logger {
    pub fn new(level: LogLevel) -> Self {
        Self {
            level: Some(level),
            scope: "app".into(),
            mirror: true,
        }
    }

    pub fn scope(&self, name: &str) -> Self {
        Self {
            scope: name.into(),
            ..self.clone()
        }
    }

    /// A scope whose records are never mirrored to Discord (avoids feedback loops).
    pub fn quiet_scope(&self, name: &str) -> Self {
        Self {
            scope: name.into(),
            mirror: false,
            ..self.clone()
        }
    }

    pub fn level(&self) -> LogLevel {
        self.level.unwrap_or_else(root_level)
    }

    pub fn set_level(&mut self, level: LogLevel) {
        self.level = Some(level);
    }

    pub fn debug(&self, message: impl Display) {
        self.emit(LogLevel::Debug, message, None);
    }

    pub fn info(&self, message: impl Display) {
        self.emit(LogLevel::Info, message, None);
    }

    pub fn warn(&self, message: impl Display) {
        self.emit(LogLevel::Warn, message, None);
    }

    pub fn error(&self, message: impl Display) {
        self.emit(LogLevel::Error, message, None);
    }

    pub fn debug_with(&self, message: impl Display, meta: impl Debug) {
        self.emit(LogLevel::Debug, message, Some(format!("{meta:?}")));
    }

    pub fn info_with(&self, message: impl Display, meta: impl Debug) {
        self.emit(LogLevel::Info, message, Some(format!("{meta:?}")));
    }

    pub fn warn_with(&self, message: impl Display, meta: impl Debug) {
        self.emit(LogLevel::Warn, message, Some(format!("{meta:?}")));
    }

    pub fn error_with(&self, message: impl Display, meta: impl Debug) {
        self.emit(LogLevel::Error, message, Some(format!("{meta:?}")));
    }

    fn emit(&self, level: LogLevel, message: impl Display, meta: Option<String>) {
        if level < self.level() {
            return;
        }
        let timestamp = chrono::Local::now().format("%d/%m/%Y, %H:%M:%S");
        let detail = meta.map(|meta| format!(" {meta}")).unwrap_or_default();
        let line = format!(
            "[{timestamp}] [{}] [{}] {message}{detail}",
            level.label(),
            self.scope
        );
        let colored = format!("{}{}{RESET}", level.color(), line);
        match level {
            LogLevel::Debug | LogLevel::Info => println!("{colored}"),
            LogLevel::Warn | LogLevel::Error => eprintln!("{colored}"),
        }
        if self.mirror {
            forward(&line, level);
        }
    }
}

/// Root logger; reads `LOG_LEVEL` once at first use.
pub fn root() -> Logger {
    Logger {
        level: None,
        scope: "app".into(),
        mirror: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_and_control_chars() {
        assert_eq!(sanitize("\x1b[32mok\x1b[0m\x07"), "ok");
        assert_eq!(sanitize("keep\ttabs\nnewlines"), "keep\ttabs\nnewlines");
    }

    #[test]
    fn sanitize_escapes_every_fence() {
        assert_eq!(sanitize("a```b"), "a`\u{200b}``b");
        for input in ["```", "````", "`````", "``````"] {
            assert!(
                !sanitize(input).contains("```"),
                "fence survived sanitising: {input:?}"
            );
        }
    }

    #[test]
    fn truncation_respects_utf16_units() {
        let text = "😭".repeat(10);
        assert_eq!(utf16_len(&text), 20);
        let cut = truncate_utf16(&text, 9);
        assert_eq!(utf16_len(&cut), 8);
        assert!(text.starts_with(&cut));
    }

    #[test]
    fn level_ordering_filters() {
        assert!(LogLevel::Debug < LogLevel::Info);
        assert_eq!(LogLevel::parse("warn"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("nope"), None);
    }
}
