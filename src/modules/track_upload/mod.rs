//! YouTube track download and upload.
//!
//! Port of `src/utils/trackUpload.ts` without the audio migration helper. yt-dlp and ffmpeg are
//! discovered on `PATH` (or `YTDLP_PATH` / `FFMPEG_PATH`); the original shipped a static ffmpeg.
//! Same limits, same download arguments, same mkv muxing and the same outcome split between
//! "nothing uploaded" and "upload unconfirmed".

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::logger::root;
use crate::modules::google::Google;
use crate::modules::{BotContext, Module};

pub const LIMITS: Limits = Limits {
    concurrency: 2,
    deadline: Duration::from_secs(10 * 60),
    file_bytes: 256 * 1024 * 1024,
    temp_bytes: 512 * 1024 * 1024,
    poll: Duration::from_millis(250),
};
const DIAGNOSTIC_BYTES: usize = 8192;
const INFO_LIMIT: u64 = 4 * 1024 * 1024;
const ARTWORK_LIMIT: u64 = 8 * 1024 * 1024;
const COVER_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Copy)]
pub struct Limits {
    pub concurrency: usize,
    pub deadline: Duration,
    pub file_bytes: u64,
    pub temp_bytes: u64,
    pub poll: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    NotUploaded,
    Ambiguous,
}

#[derive(Debug, Clone)]
pub struct TrackUploadError {
    pub outcome: Outcome,
    pub cause: String,
}

impl TrackUploadError {
    fn new(outcome: Outcome, cause: impl std::fmt::Display) -> Self {
        Self {
            outcome,
            cause: cause.to_string(),
        }
    }
}

impl std::fmt::Display for TrackUploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.outcome {
            Outcome::Ambiguous => "Upload could not be confirmed; check the pool before retrying",
            Outcome::NotUploaded => "Track download failed or was interrupted; nothing uploaded",
        })
    }
}

impl std::error::Error for TrackUploadError {}

fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn id_from_path(path: &str, kind: &str) -> Option<String> {
    let rest = path.strip_prefix(kind)?.strip_prefix('/')?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    is_video_id(rest).then(|| rest.to_string())
}

/// Canonicalises a single YouTube video URL, rejecting anything that is not exactly one video.
pub fn youtube_video_url(input: &str) -> Result<String> {
    if input.contains('\\') {
        bail!("Use an HTTPS YouTube video URL");
    }
    let url = Url::parse(input).map_err(|_| anyhow!("Use an HTTPS YouTube video URL"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        bail!("Use an HTTPS YouTube video URL");
    }
    let host = url.host_str().unwrap_or_default();
    let id = if host == "youtu.be" {
        let rest = url.path().strip_prefix('/').unwrap_or_default();
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        (is_video_id(rest)).then(|| rest.to_string())
    } else if [
        "youtube.com",
        "www.youtube.com",
        "m.youtube.com",
        "music.youtube.com",
    ]
    .contains(&host)
    {
        if url.path() == "/watch" {
            let values: Vec<String> = url
                .query_pairs()
                .filter(|(key, _)| key == "v")
                .map(|(_, value)| value.to_string())
                .collect();
            if values.len() == 1 && is_video_id(&values[0]) {
                Some(values[0].clone())
            } else {
                None
            }
        } else {
            id_from_path(url.path(), "/shorts")
                .or_else(|| id_from_path(url.path(), "/live"))
                .or_else(|| id_from_path(url.path(), "/embed"))
        }
    } else {
        None
    };
    let id = id.ok_or_else(|| anyhow!("Use a single YouTube video URL"))?;
    if !is_video_id(&id) {
        bail!("Use a single YouTube video URL");
    }
    Ok(format!("https://www.youtube.com/watch?v={id}"))
}

fn ytdlp() -> String {
    std::env::var("YTDLP_PATH").unwrap_or_else(|_| "yt-dlp".into())
}

fn ffmpeg() -> String {
    std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".into())
}

fn track_download_args(url: &str, directory: &Path) -> Vec<String> {
    [
        "--ignore-config",
        "--no-playlist",
        "--no-cache-dir",
        "--no-progress",
        "--no-warnings",
        "--format",
        "bestaudio",
        "--max-filesize",
        &LIMITS.file_bytes.to_string(),
        "--fixup",
        "never",
        "--write-thumbnail",
        "--write-info-json",
        "--socket-timeout",
        "20",
        "--retries",
        "2",
        "--fragment-retries",
        "2",
        "--paths",
        &directory.to_string_lossy(),
        "--output",
        "raw.%(ext)s",
        "--",
        url,
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
}

/// Runs yt-dlp/ffmpeg in its own process; cancellation kills it before its directory is removed.
pub async fn run_process(
    executable: &str,
    args: &[String],
    directory: &Path,
    cancel: &CancellationToken,
) -> Result<()> {
    if cancel.is_cancelled() {
        bail!("Track transfer cancelled");
    }
    let mut child = Command::new(executable)
        .args(args)
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| anyhow!("Could not start {executable}: {error}"))?;

    let diagnostics = Arc::new(Mutex::new(String::new()));
    let stderr = child.stderr.take();
    let stderr_task = stderr.map(|mut stderr| {
        let diagnostics = diagnostics.clone();
        tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > DIAGNOSTIC_BYTES {
                    let excess = buffer.len() - DIAGNOSTIC_BYTES;
                    buffer.drain(..excess);
                }
            }
            if let Ok(mut guard) = diagnostics.lock() {
                *guard = String::from_utf8_lossy(&buffer).to_string();
            }
        })
    });

    let status = tokio::select! {
        _ = cancel.cancelled() => {
            kill_process(&mut child).await;
            bail!("Track transfer cancelled");
        }
        status = child.wait() => status.map_err(|error| anyhow!("Process wait failed: {error}"))?,
    };
    if let Some(task) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
    }
    if !status.success() {
        let diagnostics = diagnostics
            .lock()
            .map(|guard| guard.trim().to_string())
            .unwrap_or_default();
        bail!(
            "Media process failed ({}): {diagnostics}",
            status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

async fn kill_process(child: &mut Child) {
    #[cfg(windows)]
    {
        if let Some(pid) = child.id() {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status(),
            )
            .await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    }
    #[cfg(not(windows))]
    {
        // shortcut: kills the direct child only; yt-dlp does not spawn helpers for bestaudio.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    }
}

/// Rejects unexpected files and enforces the per-file and total temp-directory bounds.
pub async fn check_track_directory(
    directory: &Path,
    file_bytes: u64,
    total_bytes: u64,
) -> Result<()> {
    let mut total = 0u64;
    let mut entries = tokio::fs::read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        let file_type = match entry.file_type().await {
            Ok(file_type) => file_type,
            // yt-dlp renames completed fragments while the monitor runs.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !file_type.is_file() {
            bail!("Unexpected temporary output");
        }
        let metadata = entry.metadata().await?;
        total = total.saturating_add(metadata.len());
        if metadata.len() > file_bytes || total > total_bytes {
            bail!("Track exceeds transfer size limit");
        }
    }
    Ok(())
}

async fn size_of(path: &Path) -> Result<u64> {
    let metadata = tokio::fs::symlink_metadata(path).await?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!("Invalid track file");
    }
    Ok(metadata.len())
}

pub async fn download_track(
    url: &str,
    directory: &Path,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String)> {
    run_process(
        &ytdlp(),
        &track_download_args(url, directory),
        directory,
        cancel,
    )
    .await?;
    if cancel.is_cancelled() {
        bail!("Track transfer cancelled");
    }
    check_track_directory(directory, LIMITS.file_bytes, LIMITS.temp_bytes).await?;

    let mut audio = Vec::new();
    let mut artwork = Vec::new();
    let mut entries = tokio::fs::read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_audio(&name) {
            audio.push(name);
        } else if is_artwork(&name) {
            artwork.push(name);
        }
    }
    if audio.len() != 1 || artwork.len() > 1 {
        bail!("Invalid downloaded audio or artwork");
    }

    let info_path = directory.join("raw.info.json");
    let info_size = size_of(&info_path).await?;
    if info_size == 0 || info_size > INFO_LIMIT {
        bail!("Invalid track metadata");
    }
    let info: Value = serde_json::from_slice(&tokio::fs::read(&info_path).await?)?;
    let fields = info
        .as_object()
        .ok_or_else(|| anyhow!("Invalid track metadata"))?;
    let tag = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(value) = fields.get(*key).and_then(Value::as_str) {
                let clean: String = value
                    .chars()
                    .take(1024)
                    .map(|character| {
                        if character.is_control() {
                            ' '
                        } else {
                            character
                        }
                    })
                    .collect();
                let clean = clean.trim().to_string();
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
        None
    };
    let title = tag(&["track", "title"]).unwrap_or_else(|| "YouTube track".into());
    let tags: [(&str, Option<String>); 6] = [
        ("title", Some(title.clone())),
        ("artist", tag(&["artist", "creator", "uploader"])),
        ("album", tag(&["album"])),
        ("date", tag(&["release_date", "upload_date"])),
        ("genre", tag(&["genre"])),
        ("comment", Some(youtube_video_url(url)?)),
    ];

    let output = directory.join("track.mkv");
    let mut args: Vec<String> = [
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-n",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "matroska,webm,mov,ogg,mp3,aac,flac,wav",
        "-i",
        &directory.join(&audio[0]).to_string_lossy(),
        "-map",
        "0:a:0",
        "-c:a",
        "copy",
        "-map_metadata",
        "-1",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();

    if let Some(artwork) = artwork.first() {
        let source = directory.join(artwork);
        if size_of(&source).await? > ARTWORK_LIMIT {
            bail!("Track artwork exceeds size limit");
        }
        let cover = directory.join("cover.jpg");
        let cover_args: Vec<String> = [
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-n",
            "-protocol_whitelist",
            "file",
            "-f",
            "image2",
            "-pattern_type",
            "none",
            "-max_pixels",
            "16777216",
            "-i",
            &source.to_string_lossy(),
            "-frames:v",
            "1",
            "-vf",
            "scale=512:512:force_original_aspect_ratio=decrease",
            "-c:v",
            "mjpeg",
            "-q:v",
            "4",
            "-update",
            "1",
            &cover.to_string_lossy(),
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();
        run_process(&ffmpeg(), &cover_args, directory, cancel).await?;
        let cover_size = size_of(&cover).await?;
        if cover_size == 0 || cover_size > COVER_LIMIT {
            bail!("Invalid converted artwork");
        }
        args.extend([
            "-attach".into(),
            cover.to_string_lossy().to_string(),
            "-metadata:s:t:0".into(),
            "mimetype=image/jpeg".into(),
            "-metadata:s:t:0".into(),
            "filename=cover.jpg".into(),
        ]);
    }
    for (key, value) in tags {
        if let Some(value) = value {
            args.push("-metadata".into());
            args.push(format!("{key}={value}"));
        }
    }
    args.push(output.to_string_lossy().to_string());

    if cancel.is_cancelled() {
        bail!("Track transfer cancelled");
    }
    run_process(&ffmpeg(), &args, directory, cancel).await?;
    if cancel.is_cancelled() {
        bail!("Track transfer cancelled");
    }
    let size = size_of(&output).await?;
    if size == 0 || size > LIMITS.file_bytes {
        bail!("No completed audio file");
    }
    // Decode one frame to reject empty, corrupt or video-only output.
    run_process(
        &ffmpeg(),
        &[
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output",
            "-i",
            &output.to_string_lossy(),
            "-map",
            "0:a:0",
            "-frames:a",
            "1",
            "-f",
            "null",
            "-",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>(),
        directory,
        cancel,
    )
    .await?;

    let name: String = title
        .chars()
        .map(|character| {
            if character.is_control() || "/\\:*?\"<>|".contains(character) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(160)
        .collect();
    let name = if name.is_empty() {
        "YouTube track".to_string()
    } else {
        name
    };
    Ok((output, format!("{name}.mkv")))
}

fn is_audio(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("raw.") else {
        return false;
    };
    matches!(
        rest,
        "webm" | "m4a" | "mp4" | "opus" | "ogg" | "mp3" | "aac" | "flac" | "wav"
    )
}

fn is_artwork(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("raw.") else {
        return false;
    };
    matches!(rest, "jpg" | "jpeg" | "png" | "webp" | "avif")
}

#[derive(Default)]
pub struct TrackUploads {
    closed: AtomicBool,
    active: AtomicUsize,
    root: Mutex<CancellationToken>,
}

impl TrackUploads {
    pub fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            root: Mutex::new(CancellationToken::new()),
        }
    }

    pub fn start(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("Track uploads are unavailable");
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel();
    }

    fn token(&self) -> CancellationToken {
        self.root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .child_token()
    }

    /// Downloads and uploads one track. Callers await the whole transfer.
    pub async fn upload(
        &self,
        google: &Google,
        input: &str,
        folder: &str,
    ) -> Result<(String, String), TrackUploadError> {
        let url = youtube_video_url(input)
            .map_err(|error| TrackUploadError::new(Outcome::NotUploaded, format!("{error:#}")))?;
        self.start()
            .map_err(|error| TrackUploadError::new(Outcome::NotUploaded, format!("{error:#}")))?;
        if self.active.load(Ordering::SeqCst) >= LIMITS.concurrency {
            return Err(TrackUploadError::new(
                Outcome::NotUploaded,
                "Track transfers busy; try later",
            ));
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let cancel = self.token();
        let upload =
            tokio::time::timeout(LIMITS.deadline, upload_track(google, &url, folder, &cancel))
                .await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        match upload {
            Ok(result) => result,
            Err(_) => {
                cancel.cancel();
                Err(TrackUploadError::new(
                    Outcome::NotUploaded,
                    "Track transfer deadline exceeded",
                ))
            }
        }
    }
}

async fn upload_track(
    google: &Google,
    url: &str,
    folder: &str,
    cancel: &CancellationToken,
) -> Result<(String, String), TrackUploadError> {
    let directory = temp_directory();
    create_directory(&directory)
        .await
        .map_err(|error| TrackUploadError::new(Outcome::NotUploaded, error))?;
    let result = upload_track_in(google, url, folder, cancel, &directory).await;
    if let Err(error) = tokio::fs::remove_dir_all(&directory).await {
        root().scope("track_upload").warn(format!(
            "Could not remove track temporary directory {}: {error}",
            directory.display()
        ));
    }
    result
}

async fn upload_track_in(
    google: &Google,
    url: &str,
    folder: &str,
    cancel: &CancellationToken,
    directory: &Path,
) -> Result<(String, String), TrackUploadError> {
    let monitor = {
        let directory = directory.to_path_buf();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(LIMITS.poll).await;
                if cancel.is_cancelled() {
                    return;
                }
                if check_track_directory(&directory, LIMITS.file_bytes, LIMITS.temp_bytes)
                    .await
                    .is_err()
                {
                    cancel.cancel();
                    return;
                }
            }
        })
    };

    let outcome: Result<(String, String), TrackUploadError> = async {
        let (path, name) = download_track(url, directory, cancel)
            .await
            .map_err(|error| TrackUploadError::new(Outcome::NotUploaded, format!("{error:#}")))?;
        if cancel.is_cancelled() {
            return Err(TrackUploadError::new(Outcome::NotUploaded, "cancelled"));
        }
        let size = size_of(&path)
            .await
            .map_err(|error| TrackUploadError::new(Outcome::NotUploaded, format!("{error:#}")))?;
        if size == 0 || size > LIMITS.file_bytes {
            return Err(TrackUploadError::new(
                Outcome::NotUploaded,
                "Invalid completed audio file",
            ));
        }
        let id = google
            .upload_file(&path, &name, "audio/x-matroska", folder)
            .await
            .map_err(|error| TrackUploadError::new(Outcome::Ambiguous, format!("{error:#}")))?;
        Ok((id, name))
    }
    .await;

    monitor.abort();
    if outcome.is_ok() {
        // confirmed creation must refresh discovery even if the interaction ended.
        if let Err(error) = google.refresh_files().await {
            root()
                .scope("track_upload")
                .warn(format!("Track saved; discovery refresh failed: {error:#}"));
        }
    }
    outcome
}

fn temp_directory() -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("bot-track-{nonce:x}"))
}

async fn create_directory(directory: &Path) -> Result<()> {
    tokio::fs::create_dir_all(directory).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}

pub struct TrackUploadModule {
    pub service: Arc<TrackUploads>,
}

#[serenity::async_trait]
impl Module for TrackUploadModule {
    fn name(&self) -> &'static str {
        "track_upload"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["google"]
    }

    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        self.service.start()?;
        ctx.app.provide(self.service.clone()).await;
        Ok(())
    }

    async fn shutdown(&self, _ctx: &BotContext) -> Result<()> {
        self.service.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: &str = "abcdefgh_-1";

    #[test]
    fn canonicalises_supported_video_urls() {
        let expected = format!("https://www.youtube.com/watch?v={VIDEO}");
        for input in [
            format!("https://www.youtube.com/watch?v={VIDEO}"),
            format!("https://youtu.be/{VIDEO}?list=anything"),
            format!("https://music.youtube.com/watch?v={VIDEO}&list=anything"),
            format!("https://m.youtube.com/shorts/{VIDEO}"),
            format!("https://youtube.com/live/{VIDEO}"),
            format!("https://youtube.com/embed/{VIDEO}"),
        ] {
            assert_eq!(youtube_video_url(&input).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn rejects_everything_that_is_not_one_video() {
        for input in [
            "http://youtu.be/abcdefgh_-1",
            "https://youtube.com.evil/watch?v=abcdefgh_-1",
            "https://evil.com",
            "https://user@youtube.com/watch?v=abcdefgh_-1",
            "https://youtube.com:444/watch?v=abcdefgh_-1",
            "file:///tmp/a",
            "https://youtube.com/playlist?list=abc",
            "https://youtu.be/abc",
            "https://youtube.com/watch?v=abcdefgh_-1&v=abcdefgh_-1",
            "https://youtube.com/watch?v=--exec",
            "https://youtube.com\\@evil.com/watch?v=abcdefgh_-1",
        ] {
            assert!(youtube_video_url(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn download_args_are_fixed_and_shell_free() {
        let args = track_download_args(
            "https://www.youtube.com/watch?v=abcdefgh_-1",
            Path::new("/tmp/dir"),
        );
        assert_eq!(args.first().map(String::as_str), Some("--ignore-config"));
        assert!(args.iter().any(|arg| arg == "--no-playlist"));
        assert!(args.iter().any(|arg| arg == "--paths"));
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://www.youtube.com/watch?v=abcdefgh_-1")
        );
        assert!(!args.iter().any(|arg| arg == "--exec"));
    }

    #[test]
    fn recognises_downloaded_audio_and_artwork() {
        assert!(is_audio("raw.webm"));
        assert!(is_audio("raw.m4a"));
        assert!(!is_audio("raw.png"));
        assert!(!is_audio("raw.info.json"));
        assert!(is_artwork("raw.jpg"));
        assert!(is_artwork("raw.avif"));
        assert!(!is_artwork("raw.mkv"));
    }
}
