//! yt-dlp and ffmpeg plumbing: track metadata for the queue and the decoded audio stream.
//!
//! Playback is `yt-dlp <url> | ffmpeg -f f32le 48k stereo`. Both binaries must be on `PATH`.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

use crate::logger::root;

pub(super) const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_FORMAT: &str = "bestaudio";
const MAX_SOUNDCLOUD_REDIRECTS: usize = 5;
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const MAX_DIAGNOSTIC_LINE_BYTES: usize = 1024;
const MAX_DIAGNOSTIC_LINES: usize = 4;

/// A track the queue can play. `duration` and `thumbnail` are optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackInfo {
    pub url: String,
    pub title: String,
    pub duration: Option<u64>,
    pub thumbnail: Option<String>,
}

#[derive(Deserialize)]
struct Dump {
    title: Option<String>,
    duration: Option<f64>,
    thumbnail: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Source {
    Youtube(String),
    SoundCloud(String),
    SoundCloudShort(Url),
    Spotify(String),
}

impl Source {
    fn parse(value: &str) -> Option<Self> {
        let url = Url::parse(value).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let path = url.path().strip_prefix('/')?;
        let path = path.strip_suffix('/').unwrap_or(path);
        match url.host_str()? {
            "youtu.be" | "www.youtu.be" => video_url(path).map(Self::Youtube),
            "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com" => {
                let mut parts = path.split('/');
                match parts.next()? {
                    "watch" | "watch_popup" if parts.next().is_none() => {
                        let mut ids = url.query_pairs().filter(|(key, _)| key == "v");
                        let (_, id) = ids.next()?;
                        if ids.next().is_some() {
                            return None;
                        }
                        video_url(&id).map(Self::Youtube)
                    }
                    "shorts" | "live" | "embed" => video_url(parts.next()?)
                        .filter(|_| parts.next().is_none())
                        .map(Self::Youtube),
                    _ => None,
                }
            }
            "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" => {
                let (artist, track) = path.split_once('/')?;
                if matches!(artist, "charts" | "discover" | "stations")
                    || matches!(
                        track,
                        "tracks"
                            | "albums"
                            | "sets"
                            | "reposts"
                            | "likes"
                            | "spotlight"
                            | "comments"
                            | "followers"
                            | "following"
                            | "popular-tracks"
                    )
                    || [artist, track].iter().any(|slug| !valid_slug(slug))
                {
                    return None;
                }
                Some(Self::SoundCloud(format!("https://soundcloud.com/{path}")))
            }
            "on.soundcloud.com" if valid_slug(path) => Some(Self::SoundCloudShort(url)),
            "open.spotify.com" => {
                let path = match path.split_once('/') {
                    Some((locale, rest))
                        if locale.strip_prefix("intl-").is_some_and(|code| {
                            code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_lowercase())
                        }) =>
                    {
                        rest
                    }
                    _ => path,
                };
                let id = path.strip_prefix("track/")?;
                (id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
                    .then(|| Self::Spotify(id.to_owned()))
            }
            _ => None,
        }
    }

    fn playback(self) -> Option<(&'static str, &'static str, String)> {
        match self {
            Self::Youtube(url) => Some(("youtube", "Youtube", url)),
            Self::SoundCloud(url) => Some(("soundcloud", "Soundcloud", url)),
            Self::SoundCloudShort(_) | Self::Spotify(_) => None,
        }
    }
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn video_url(id: &str) -> Option<String> {
    (id.len() == 11 && valid_slug(id)).then(|| format!("https://www.youtube.com/watch?v={id}"))
}

/// Resolves metadata before the track is queued.
pub async fn resolve(url: &str) -> Result<TrackInfo> {
    let source = match Source::parse(url)
        .context("use a single YouTube, SoundCloud or Spotify track link (not a collection)")?
    {
        Source::Spotify(id) => return super::spotify::resolve(&id).await,
        Source::SoundCloudShort(url) => {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| anyhow!("could not create SoundCloud short-link client"))?;
            Source::SoundCloud(expand_soundcloud(&client, url, METADATA_TIMEOUT).await?)
        }
        source => source,
    };
    let (extractor, extractor_key, url) =
        source.playback().context("unsupported playback source")?;
    let dump = metadata(extractor, &["--no-playlist", "--flat-playlist"], &url).await?;
    single_track(&dump, extractor_key, url)
}

async fn expand_soundcloud(
    client: &reqwest::Client,
    mut url: Url,
    timeout: Duration,
) -> Result<String> {
    tokio::time::timeout(timeout, async {
        let mut visited = Vec::new();
        loop {
            url.set_fragment(None);
            match Source::parse(url.as_str()) {
                Some(Source::SoundCloud(canonical)) => return Ok(canonical),
                Some(Source::SoundCloudShort(_)) => {}
                _ => bail!("SoundCloud short link did not lead to a single SoundCloud track"),
            }
            ensure!(
                !visited.contains(&url),
                "SoundCloud short-link redirect loop"
            );
            ensure!(
                visited.len() < MAX_SOUNDCLOUD_REDIRECTS,
                "SoundCloud short link has too many redirects"
            );
            visited.push(url.clone());
            let response = client
                .get(url.clone())
                .send()
                .await
                .map_err(|_| anyhow!("SoundCloud short-link request failed"))?;
            ensure!(
                matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308),
                "SoundCloud short link returned HTTP {} instead of a track redirect",
                response.status().as_u16()
            );
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.trim().is_empty())
                .context("SoundCloud short-link redirect has no valid Location")?;
            url = url
                .join(location)
                .map_err(|_| anyhow!("SoundCloud short-link redirect has an invalid URL"))?;
        }
    })
    .await
    .context("SoundCloud short-link lookup timed out")?
}

fn extractor_selector(extractor: &str) -> String {
    format!(r"-all,^(?:{extractor})(?:\+.+)?$")
}

fn ytdlp_command(extractor: &str) -> Command {
    let mut command = Command::new("yt-dlp");
    command
        .args(["--use-extractors", &extractor_selector(extractor)])
        .args(["--no-colors", "--no-progress"])
        .stdin(Stdio::null());
    command
}

pub(super) async fn metadata(extractor: &str, flags: &[&str], target: &str) -> Result<Value> {
    let mut child = tokio::process::Command::from(ytdlp_command(extractor))
        .kill_on_drop(true)
        .args(["--dump-single-json", "--simulate"])
        .args(flags)
        .args(["--", target])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run yt-dlp; is it installed?")?;
    let stdout = child
        .stdout
        .take()
        .context("yt-dlp stdout is unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("yt-dlp stderr is unavailable")?;
    let mut diagnostics = Diagnostics::new("yt-dlp");
    let output = tokio::time::timeout(METADATA_TIMEOUT, async {
        tokio::try_join!(
            read_metadata_output(stdout),
            read_diagnostics(stderr, &mut diagnostics),
            child.wait()
        )
    })
    .await;
    diagnostics.finish_line();
    diagnostics.log("metadata");
    let (stdout, (), status) = match output {
        Err(_) => {
            root().scope("music").warn("yt-dlp metadata timed out");
            bail!("yt-dlp metadata lookup timed out");
        }
        Ok(Err(error)) => {
            root()
                .scope("music")
                .warn("could not read yt-dlp metadata output");
            return Err(error).context("could not read yt-dlp metadata output");
        }
        Ok(Ok(output)) => output,
    };
    if !status.success() {
        root()
            .scope("music")
            .warn(format!("yt-dlp metadata failed ({status})"));
        bail!("yt-dlp could not resolve the track ({status}); see music diagnostics");
    }
    match serde_json::from_slice(&stdout) {
        Ok(value) => {
            root().scope("music").debug("yt-dlp metadata completed");
            Ok(value)
        }
        Err(_) => {
            root()
                .scope("music")
                .warn("yt-dlp metadata was not valid JSON");
            bail!("yt-dlp returned unexpected metadata");
        }
    }
}

async fn read_metadata_output(mut reader: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let size = reader.read(&mut chunk).await?;
        if size == 0 {
            return Ok(output);
        }
        if size > MAX_METADATA_BYTES - output.len() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "yt-dlp metadata exceeded the output limit",
            ));
        }
        output.extend_from_slice(&chunk[..size]);
    }
}

async fn read_diagnostics(
    mut reader: impl AsyncRead + Unpin,
    diagnostics: &mut Diagnostics,
) -> io::Result<()> {
    let mut chunk = [0; 8192];
    loop {
        let size = reader.read(&mut chunk).await?;
        if size == 0 {
            return Ok(());
        }
        diagnostics.push(&chunk[..size]);
    }
}

pub(super) async fn verify_youtube_audio(url: String) -> Result<TrackInfo> {
    let dump = metadata(
        "youtube",
        &["--no-playlist", "--no-flat-playlist", "-f", AUDIO_FORMAT],
        &url,
    )
    .await
    .context("could not verify playable audio for the selected YouTube match")?;
    verified_youtube_track(&dump, url)
}

fn verified_youtube_track(value: &Value, url: String) -> Result<TrackInfo> {
    ensure!(
        value["id"].as_str().and_then(video_url).as_deref() == Some(url.as_str()),
        "yt-dlp did not return the selected YouTube video"
    );
    ensure!(
        value["acodec"]
            .as_str()
            .is_some_and(|codec| !codec.trim().is_empty() && codec != "none")
            && value["vcodec"] == "none"
            && value["url"]
                .as_str()
                .is_some_and(|media_url| !media_url.trim().is_empty()),
        "the selected YouTube match has no playable audio-only format"
    );
    single_track(value, "Youtube", url)
}

fn single_track(value: &Value, extractor_key: &str, url: String) -> Result<TrackInfo> {
    ensure!(
        value.get("entries").is_none()
            && value.get("_type").is_none_or(|kind| kind == "video")
            && value["extractor_key"] == extractor_key,
        "yt-dlp did not return a single track from the expected source"
    );
    let dump = Dump::deserialize(value)
        .map_err(|_| anyhow!("yt-dlp returned unexpected track metadata"))?;
    Ok(TrackInfo {
        url,
        title: super::dashboard::safe_title(dump.title.as_deref().unwrap_or("Untitled")),
        duration: dump
            .duration
            .filter(|duration| *duration > 0.0)
            .map(|duration| duration.ceil() as u64),
        thumbnail: dump.thumbnail.filter(|thumbnail| {
            thumbnail.starts_with("https://")
                && Url::parse(thumbnail).is_ok_and(|url| url.host_str().is_some())
        }),
    })
}

/// ffmpeg's stdout plus both child processes, to be killed when the track ends.
pub struct Pipeline {
    pub audio: ChildStdout,
    pub children: Vec<Child>,
}

/// Starts `yt-dlp | ffmpeg` for `url`. The returned stream is raw f32 PCM, 48 kHz, stereo.
pub fn spawn(url: &str) -> Result<Pipeline> {
    // Never replay a URL supplied by metadata or dispatch through a generic extractor.
    let (extractor, _, canonical_url) = Source::parse(url)
        .and_then(Source::playback)
        .filter(|(_, _, canonical)| canonical == url)
        .context("invalid playback URL")?;
    let mut downloader = ytdlp_command(extractor)
        .args(["--no-playlist", "--quiet", "-f", AUDIO_FORMAT, "-o", "-"])
        .args(["--", &canonical_url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to launch yt-dlp")?;
    let Some(downloader_out) = downloader.stdout.take() else {
        dispose(vec![downloader]);
        bail!("yt-dlp stdout is unavailable");
    };
    if let Some(stderr) = downloader.stderr.take() {
        log_stderr(stderr, "yt-dlp");
    }

    let mut decoder = match Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-i",
            "pipe:0",
            "-vn",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::from(downloader_out))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(decoder) => decoder,
        Err(error) => {
            dispose(vec![downloader]);
            return Err(error).context("failed to launch ffmpeg; is it installed?");
        }
    };
    let Some(audio) = decoder.stdout.take() else {
        dispose(vec![downloader, decoder]);
        bail!("ffmpeg stdout is unavailable");
    };
    if let Some(stderr) = decoder.stderr.take() {
        log_stderr(stderr, "ffmpeg");
    }
    Ok(Pipeline {
        audio,
        children: vec![downloader, decoder],
    })
}

/// Kills the pipeline off the runtime; `wait` reaps it on a worker thread.
pub fn dispose(children: Vec<Child>) {
    for mut child in children {
        std::thread::spawn(move || {
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

struct Diagnostics {
    program: &'static str,
    line: Vec<u8>,
    truncated: bool,
    warnings: Vec<String>,
    tail: VecDeque<String>,
    omitted: bool,
}

impl Diagnostics {
    fn new(program: &'static str) -> Self {
        Self {
            program,
            line: Vec::new(),
            truncated: false,
            warnings: Vec::new(),
            tail: VecDeque::new(),
            omitted: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if matches!(byte, b'\n' | b'\r') {
                self.finish_line();
            } else if self.line.len() < MAX_DIAGNOSTIC_LINE_BYTES {
                self.line.push(byte);
            } else {
                self.truncated = true;
            }
        }
    }

    fn finish_line(&mut self) {
        let text = String::from_utf8_lossy(&self.line);
        let text = text.trim();
        let warning = text.starts_with("WARNING:");
        if !text.is_empty() && (self.program != "yt-dlp" || warning || text.starts_with("ERROR:")) {
            let mut message = sanitize_diagnostic(text);
            if self.truncated {
                message.push_str(" [truncated]");
            }
            if warning && self.warnings.len() < MAX_DIAGNOSTIC_LINES {
                self.warnings.push(message);
            } else {
                if self.tail.len() == MAX_DIAGNOSTIC_LINES {
                    self.tail.pop_front();
                    self.omitted = true;
                }
                self.tail.push_back(message);
            }
        }
        self.line.clear();
        self.truncated = false;
    }

    fn log(&self, phase: &str) {
        let logger = root().scope("music");
        for line in self.warnings.iter().chain(&self.tail) {
            logger.warn(format!("{} {phase}: {line}", self.program));
        }
        if self.omitted {
            logger.warn(format!(
                "{} {phase}: additional diagnostics omitted",
                self.program
            ));
        }
    }
}

fn sanitize_diagnostic(text: &str) -> String {
    let lowercase = text.to_ascii_lowercase();
    for sensitive in [
        "cookie",
        "token",
        "password",
        "authorization",
        "secret",
        "signature",
        "proxy",
        "config",
    ] {
        if lowercase.contains(sensitive) {
            let level = if text.starts_with("WARNING:") {
                "WARNING"
            } else {
                "ERROR"
            };
            return format!("{level}: diagnostic mentioning {sensitive} omitted");
        }
    }
    text.split_whitespace()
        .map(|word| {
            if word.contains("://") || word.starts_with("//") {
                "[URL]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_DIAGNOSTIC_LINE_BYTES)
        .collect()
}

fn log_stderr(mut stderr: ChildStderr, program: &'static str) {
    std::thread::spawn(move || {
        let mut diagnostics = Diagnostics::new(program);
        let mut chunk = [0; 8192];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(size) => diagnostics.push(&chunk[..size]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    root()
                        .scope("music")
                        .warn(format!("could not read {program} playback diagnostics"));
                    break;
                }
            }
        }
        diagnostics.finish_line();
        diagnostics.log("playback");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_single_youtube_videos_only() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch_popup?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ",
            "http://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?feature=share",
        ] {
            assert_eq!(
                Source::parse(url),
                video_url("dQw4w9WgXcQ").map(Source::Youtube)
            );
        }
        for url in [
            "https://www.youtube.com/playlist?list=PL123&v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?list=PL123",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&v=aaaaaaaaaaa",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch_popup?v=dQw4w9WgXcQ&v=aaaaaaaaaaa",
            "https://www.youtube.com/watch_popup?v=short",
            "https://www.youtube.com/redirect?v=dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ/another",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/c/channel",
            "https://www.youtube.com/",
            "https://youtu.be/",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://other.example@youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:8080/watch?v=dQw4w9WgXcQ",
            "not a url",
            "",
        ] {
            assert_eq!(Source::parse(url), None, "accepted {url}");
        }
    }

    #[test]
    fn accepts_only_canonical_soundcloud_and_spotify_track_paths() {
        assert_eq!(
            Source::parse(
                "http://m.soundcloud.com/monstercat/pegboard-nerds-disconnected/?utm_source=share#t=10"
            ),
            Some(Source::SoundCloud(
                "https://soundcloud.com/monstercat/pegboard-nerds-disconnected".into()
            ))
        );
        for path in ["track", "intl-de/track"] {
            assert_eq!(
                Source::parse(&format!(
                    "https://open.spotify.com/{path}/1JSTJqkT5qHq8MDJnJbRE1?si=share"
                )),
                Some(Source::Spotify("1JSTJqkT5qHq8MDJnJbRE1".into()))
            );
        }
        for url in [
            "https://soundcloud.com/a",
            "https://soundcloud.com/a/sets",
            "https://soundcloud.com/a/sets/b",
            "https://soundcloud.com/a/reposts",
            "https://soundcloud.com/charts/top",
            "https://soundcloud.com/stations/track/a/b",
            "https://soundcloud.com/a/b%2Fc",
            "https://soundcloud.com.evil.example/a/b",
            "https://open.spotify.com/playlist/1JSTJqkT5qHq8MDJnJbRE1",
            "https://open.spotify.com/intl-de/album/1JSTJqkT5qHq8MDJnJbRE1",
            "https://open.spotify.com/embed/track/1JSTJqkT5qHq8MDJnJbRE1",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE_",
            "https://open.spotify.com/track/short",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE1/other",
            "https://open.spotify.com.evil.example/track/1JSTJqkT5qHq8MDJnJbRE1",
        ] {
            assert_eq!(Source::parse(url), None, "accepted {url}");
        }
    }

    #[test]
    fn rejects_collection_and_wrong_extractor_metadata() {
        let url = "https://soundcloud.com/a/b";
        let mut dump = serde_json::json!({
            "extractor": "soundcloud",
            "extractor_key": "Soundcloud",
            "title": "Track",
            "webpage_url": "https://example.test/"
        });
        assert_eq!(
            single_track(&dump, "Soundcloud", url.into()).unwrap().url,
            url
        );
        dump["extractor_key"] = "Youtube".into();
        assert!(single_track(&dump, "Soundcloud", url.into()).is_err());
        dump["extractor_key"] = "Soundcloud".into();
        dump["_type"] = "playlist".into();
        assert!(single_track(&dump, "Soundcloud", url.into()).is_err());
        dump["_type"] = "video".into();
        dump["entries"] = serde_json::json!([]);
        assert!(single_track(&dump, "Soundcloud", url.into()).is_err());
        for invalid in [
            "https://on.soundcloud.com/shortlink",
            "http://soundcloud.com/a/b",
            "https://m.soundcloud.com/a/b",
            "https://soundcloud.com/a/b?si=share",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://example.test/",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE1",
        ] {
            assert!(spawn(invalid).is_err());
        }
    }

    #[test]
    fn youtube_verification_requires_selected_audio_and_preserves_canonical_url() {
        let canonical = video_url("6cucosmPj-A").unwrap();
        let thumbnail = "https://i.ytimg.com/vi/6cucosmPj-A/hqdefault.jpg";
        let media = "https://media.example.test/playback?signature=example";
        let mut dump = serde_json::json!({
            "id": "6cucosmPj-A",
            "extractor": "youtube+example",
            "extractor_key": "Youtube",
            "title": "Track",
            "thumbnail": thumbnail,
            "formats": [{"acodec": "opus", "vcodec": "none", "url": media}]
        });
        let parse = |dump: &Value| verified_youtube_track(dump, canonical.clone());
        assert!(
            parse(&dump)
                .unwrap_err()
                .to_string()
                .contains("no playable audio-only format")
        );
        dump["acodec"] = "opus".into();
        dump["vcodec"] = "none".into();
        dump["url"] = media.into();
        let track = parse(&dump).unwrap();
        assert_eq!(track.url, canonical);
        assert_eq!(track.thumbnail.as_deref(), Some(thumbnail));

        for (field, invalid) in [
            ("id", "dQw4w9WgXcQ"),
            ("extractor_key", "Generic"),
            ("extractor_key", "Youtube+example"),
            ("_type", "playlist"),
            ("acodec", "none"),
            ("vcodec", "avc1"),
            ("url", ""),
        ] {
            let mut invalid_dump = dump.clone();
            invalid_dump[field] = invalid.into();
            assert!(parse(&invalid_dump).is_err(), "accepted {field}: {invalid}");
        }
        dump["thumbnail"] = "http://example.test/cover.jpg".into();
        assert_eq!(parse(&dump).unwrap().thumbnail, None);
    }

    #[tokio::test]
    #[ignore = "requires public network access, yt-dlp and ffmpeg"]
    async fn public_track_smoke() -> Result<()> {
        for link in [
            "https://www.youtube.com/watch?v=Y767LSz8-Us",
            "https://soundcloud.com/monstercat/pegboard-nerds-disconnected",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE1",
            "https://open.spotify.com/track/5p7wzpasI6uYdGJP7CUYQf",
        ] {
            let track = resolve(link).await?;
            let Pipeline { audio, children } = spawn(&track.url)?;
            let (input, worker) = match super::super::player::input(audio) {
                Ok(value) => value,
                Err(error) => {
                    dispose(children);
                    return Err(error.into());
                }
            };
            let result =
                tokio::time::timeout(Duration::from_secs(30), async {
                    worker.prefill().await;
                    let songbird::input::Input::Live(
                        songbird::input::LiveInput::Parsed(mut parsed),
                        _,
                    ) = input
                    else {
                        bail!("expected parsed PCM input");
                    };
                    let mut nonzero = false;
                    let mut ticker = tokio::time::interval(Duration::from_millis(20));
                    while worker.progress().0 < 48_000 {
                        ticker.tick().await;
                        let packet = parsed.format.next_packet()?;
                        nonzero |= packet.data.iter().any(|&byte| byte != 0);
                    }
                    ensure!(nonzero, "expected non-silent PCM for {link}");
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            let cleanup = worker.dispose(children);
            tokio::task::spawn_blocking(move || cleanup.join())
                .await?
                .map_err(|_| anyhow!("PCM cleanup thread panicked"))?;
            result??;
            println!(
                "{}: one second of buffered PCM from {}",
                track.title, track.url
            );
        }
        Ok(())
    }

    #[test]
    fn short_links_are_resolvable_but_never_playback_sources() {
        for value in [
            "https://on.soundcloud.com/shortlink",
            "http://on.soundcloud.com/short-link_1/?si=share#fragment",
        ] {
            let source = Source::parse(value).unwrap();
            assert!(matches!(source, Source::SoundCloudShort(_)));
            assert!(source.playback().is_none());
        }
        for value in [
            "https://on.soundcloud.com/",
            "https://on.soundcloud.com/a/b",
            "https://on.soundcloud.com/a%2Fb",
            "https://on.soundcloud.com.evil.example/link",
            "https://www.on.soundcloud.com/link",
            "https://user@on.soundcloud.com/link",
            "https://user:password@on.soundcloud.com/link",
            "https://on.soundcloud.com:8443/link",
            "ftp://on.soundcloud.com/link",
        ] {
            assert_eq!(Source::parse(value), None, "accepted {value}");
        }
    }

    fn redirect(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    async fn follow_fixture(
        responses: Vec<(Duration, String)>,
        budget: Duration,
    ) -> (Result<String>, Vec<String>) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve("on.soundcloud.com", listener.local_addr().unwrap())
            .build()
            .unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (delay, response) in responses {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut bytes = [0; 1024];
                    let size = socket.read(&mut bytes).await.unwrap();
                    assert!(size > 0 && request.len() + size <= 4096);
                    request.extend_from_slice(&bytes[..size]);
                }
                requests.push(
                    String::from_utf8(request)
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap()
                        .to_owned(),
                );
                tokio::time::sleep(delay).await;
                let _ = socket.write_all(response.as_bytes()).await;
            }
            requests
        });
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            expand_soundcloud(
                &client,
                Url::parse("http://on.soundcloud.com/start#initial").unwrap(),
                budget,
            ),
        )
        .await
        .expect("redirect lookup must have a finite deadline");
        (result, server.await.unwrap())
    }

    #[tokio::test]
    async fn expands_relative_redirects_and_stops_before_requesting_canonical_track() {
        let (result, requests) = follow_fixture(
            vec![
                (Duration::ZERO, redirect("next?si=share#fragment")),
                (
                    Duration::ZERO,
                    redirect("//m.soundcloud.com/artist/track/?si=secret#t=10"),
                ),
            ],
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result.unwrap(), "https://soundcloud.com/artist/track");
        assert_eq!(
            requests,
            ["GET /start HTTP/1.1", "GET /next?si=share HTTP/1.1"]
        );
    }

    #[tokio::test]
    async fn rejects_redirect_destinations_before_requesting_them() {
        for location in [
            "https://soundcloud.com.evil.example/a/b",
            "https://example.invalid/a/b",
            "http://127.0.0.1/a/b",
            "https://user:password@soundcloud.com/a/b",
            "https://user@on.soundcloud.com/next",
            "https://soundcloud.com:8443/a/b",
            "http://on.soundcloud.com:8080/next",
            "ftp://soundcloud.com/a/b",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE1",
            "https://soundcloud.com/a",
            "https://soundcloud.com/a/sets",
            "https://soundcloud.com/a/sets/b",
            "https://on.soundcloud.com/",
        ] {
            let (result, requests) = follow_fixture(
                vec![(Duration::ZERO, redirect(location))],
                Duration::from_secs(1),
            )
            .await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("single SoundCloud track"),
                "accepted {location}"
            );
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn rejects_redirect_loops_bad_headers_http_and_transport_errors() {
        for (response, expected) in [
            (redirect("/start#different"), "redirect loop"),
            (redirect("http://["), "invalid URL"),
            (redirect(""), "no valid Location"),
            (redirect("/\u{80}"), "no valid Location"),
            (
                "HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n".into(),
                "no valid Location",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into(),
                "HTTP 200",
            ),
            (
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
                "HTTP 404",
            ),
            (
                "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n".into(),
                "HTTP 304",
            ),
            (String::new(), "request failed"),
        ] {
            let (result, requests) =
                follow_fixture(vec![(Duration::ZERO, response)], Duration::from_secs(1)).await;
            assert!(
                result.unwrap_err().to_string().contains(expected),
                "expected {expected}"
            );
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn limits_redirect_hops_but_accepts_a_track_at_the_limit() {
        for terminal_track in [false, true] {
            let responses = (0..MAX_SOUNDCLOUD_REDIRECTS)
                .map(|hop| {
                    let location = if terminal_track && hop == MAX_SOUNDCLOUD_REDIRECTS - 1 {
                        "https://www.soundcloud.com/artist/track".to_owned()
                    } else {
                        format!("/next{hop}")
                    };
                    let status = [301, 302, 303, 307, 308][hop % 5];
                    (
                        Duration::ZERO,
                        redirect(&location).replacen("302", &status.to_string(), 1),
                    )
                })
                .collect();
            let (result, requests) = follow_fixture(responses, Duration::from_secs(1)).await;
            assert_eq!(requests.len(), MAX_SOUNDCLOUD_REDIRECTS);
            if terminal_track {
                assert_eq!(result.unwrap(), "https://soundcloud.com/artist/track");
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("too many redirects")
                );
            }
        }
    }

    #[tokio::test]
    async fn redirect_timeout_covers_the_whole_chain() {
        let responses = ["/second", "/third", "https://soundcloud.com/artist/track"]
            .into_iter()
            .map(|location| (Duration::from_millis(200), redirect(location)))
            .collect();
        let (result, requests) = follow_fixture(responses, Duration::from_millis(500)).await;
        assert_eq!(requests.len(), 3);
        assert!(result.unwrap_err().to_string().contains("lookup timed out"));
    }

    #[tokio::test]
    async fn metadata_stdout_is_bounded() {
        let mut bytes = vec![b' '; MAX_METADATA_BYTES];
        assert_eq!(
            read_metadata_output(&bytes[..]).await.unwrap().len(),
            MAX_METADATA_BYTES
        );
        bytes.push(b' ');
        let error = read_metadata_output(&bytes[..]).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("output limit"));
    }

    #[tokio::test]
    async fn stderr_is_drained_with_bounded_lines_and_retains_warnings_after_invalid_utf8() {
        let mut bytes = b"WARNING: missing runtime \xff\nERROR: ".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', 128 * MAX_DIAGNOSTIC_LINE_BYTES));
        bytes.extend_from_slice(b"\n[debug] user config: password=secret\n");
        for index in 0..100 {
            bytes.extend_from_slice(format!("ERROR: failure {index}\n").as_bytes());
        }
        bytes.extend_from_slice(b"WARNING: useful late warning\r\nERROR: final failure");
        let mut reader = io::Cursor::new(bytes);
        let mut diagnostics = Diagnostics::new("yt-dlp");
        read_diagnostics(&mut reader, &mut diagnostics)
            .await
            .unwrap();
        diagnostics.finish_line();
        assert_eq!(reader.position() as usize, reader.get_ref().len());
        assert!(diagnostics.warnings[0].contains('\u{fffd}'));
        assert!(
            diagnostics
                .warnings
                .iter()
                .any(|line| line.contains("useful late warning"))
        );
        assert_eq!(diagnostics.tail.back().unwrap(), "ERROR: final failure");
        assert!(diagnostics.omitted);
        assert!(diagnostics.warnings.len() <= MAX_DIAGNOSTIC_LINES);
        assert_eq!(diagnostics.tail.len(), MAX_DIAGNOSTIC_LINES);
        assert!(
            diagnostics
                .warnings
                .iter()
                .chain(&diagnostics.tail)
                .all(|line| line.len() <= 3 * MAX_DIAGNOSTIC_LINE_BYTES + 12)
        );
        assert!(diagnostics.line.capacity() <= MAX_DIAGNOSTIC_LINE_BYTES);
    }

    #[test]
    fn stderr_bounds_warning_floods_and_truncates_unterminated_lines() {
        let mut diagnostics = Diagnostics::new("yt-dlp");
        diagnostics.push(b"WARNING: first useful warning\n");
        for _ in 0..100 {
            diagnostics.push(b"WARNING: repeated warning\r");
        }
        diagnostics.push(b"ERROR: ");
        diagnostics.push(&vec![b'x'; MAX_DIAGNOSTIC_LINE_BYTES * 16]);
        diagnostics.finish_line();
        assert_eq!(diagnostics.warnings.len(), MAX_DIAGNOSTIC_LINES);
        assert_eq!(diagnostics.tail.len(), MAX_DIAGNOSTIC_LINES);
        assert!(diagnostics.warnings[0].contains("first useful warning"));
        assert!(diagnostics.tail.back().unwrap().ends_with(" [truncated]"));

        let mut decoder = Diagnostics::new("ffmpeg");
        decoder.push(b"[in#0] Invalid data \xff\nError opening input pipe:0");
        decoder.finish_line();
        assert_eq!(decoder.tail.len(), 2);
        assert!(decoder.tail[0].contains('\u{fffd}'));
    }

    #[test]
    fn diagnostics_hide_urls_and_sensitive_configuration() {
        assert_eq!(
            sanitize_diagnostic("WARNING: download failed for https://media.example/a?x=private"),
            "WARNING: download failed for [URL]"
        );
        for text in [
            "WARNING: cookie value=private",
            "ERROR: config ['--password', 'private']",
            "ERROR: https://media.example/?signature=private",
            "WARNING: Authorization: Bearer private",
        ] {
            let safe = sanitize_diagnostic(text);
            assert!(!safe.contains("private"));
            assert!(safe.contains("omitted"));
        }
        let mut diagnostics = Diagnostics::new("yt-dlp");
        diagnostics.push(b"[debug] config private\nprivate unclassified output\n");
        assert!(diagnostics.warnings.is_empty() && diagnostics.tail.is_empty());

        let error = single_track(
            &serde_json::json!({
                "extractor_key": "Soundcloud",
                "duration": "https://media.example/?signature=private"
            }),
            "Soundcloud",
            "https://soundcloud.com/a/b".into(),
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "yt-dlp returned unexpected track metadata"
        );
    }

    #[test]
    fn shared_command_preserves_config_discovery_and_restricted_extractors() {
        for extractor in ["youtube", "soundcloud", "youtube:search"] {
            let command = ytdlp_command(extractor);
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert_eq!(args[0], "--use-extractors");
            assert_eq!(args[1], extractor_selector(extractor));
            assert!(args.contains(&"--no-colors"));
            for forbidden in [
                "--ignore-config",
                "--config-locations",
                "--no-warnings",
                "--verbose",
            ] {
                assert!(!args.contains(&forbidden));
            }
        }
    }
}
