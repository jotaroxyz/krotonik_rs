//! yt-dlp and ffmpeg plumbing: track metadata for the queue and the decoded audio stream.
//!
//! Playback is `yt-dlp <url> | ffmpeg -f f32le 48k stereo`. Both binaries must be on `PATH`.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::logger::root;

pub(super) const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_FORMAT: &str = "bestaudio";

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
            Self::Spotify(_) => None,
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
    let source = Source::parse(url)
        .context("use a single YouTube, SoundCloud or Spotify track link (not a collection)")?;
    if let Source::Spotify(id) = source {
        return super::spotify::resolve(&id).await;
    }
    let (extractor, extractor_key, url) =
        source.playback().context("unsupported playback source")?;
    let dump = metadata(extractor, &["--no-playlist", "--flat-playlist"], &url).await?;
    single_track(&dump, extractor_key, url)
}

fn extractor_selector(extractor: &str) -> String {
    format!(r"-all,^(?:{extractor})(?:\+.+)?$")
}

pub(super) async fn metadata(extractor: &str, flags: &[&str], target: &str) -> Result<Value> {
    let output = tokio::time::timeout(
        METADATA_TIMEOUT,
        tokio::process::Command::new("yt-dlp")
            .kill_on_drop(true)
            .args(["--use-extractors", &extractor_selector(extractor)])
            .args(["--dump-single-json", "--simulate", "--no-warnings"])
            .args(flags)
            .args(["--", target])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .context("yt-dlp metadata lookup timed out")?
    .context("failed to run yt-dlp; is it installed?")?;

    if !output.status.success() {
        bail!(
            "yt-dlp could not resolve the track: {}",
            last_line(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("yt-dlp returned unexpected metadata")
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
    let dump = Dump::deserialize(value).context("yt-dlp returned unexpected track metadata")?;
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
    let mut downloader = Command::new("yt-dlp")
        .args(["--use-extractors", &extractor_selector(extractor)])
        .args([
            "--no-playlist",
            "--quiet",
            "--no-warnings",
            "-f",
            AUDIO_FORMAT,
            "-o",
            "-",
        ])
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
        log_lines(stderr, "yt-dlp");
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
        log_lines(stderr, "ffmpeg");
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

/// MediaSource over ffmpeg's stdout. A pipe cannot seek, so songbird streams it forward only.
pub struct RawAudio(pub ChildStdout);

impl Read for RawAudio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Seek for RawAudio {
    fn seek(&mut self, _: io::SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "raw audio pipe cannot seek",
        ))
    }
}

impl songbird::input::core::io::MediaSource for RawAudio {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn log_lines(stderr: ChildStderr, program: &'static str) {
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let line = line.trim();
            if !line.is_empty() {
                root().scope("music").warn(format!("{program}: {line}"));
            }
        }
    });
}

fn last_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("unknown error")
        .trim();
    line.chars().take(300).collect()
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
            "https://on.soundcloud.com/shortlink",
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
            "https://soundcloud.com/monstercat/pegboard-nerds-disconnected",
            "https://open.spotify.com/track/1JSTJqkT5qHq8MDJnJbRE1",
        ] {
            let track = resolve(link).await?;
            let Pipeline {
                mut audio,
                children,
            } = spawn(&track.url)?;
            let read = tokio::task::spawn_blocking(move || {
                let mut pcm = vec![0; 48_000 * 2 * size_of::<f32>()];
                audio.read_exact(&mut pcm)?;
                Ok::<_, io::Error>(pcm.iter().any(|&byte| byte != 0))
            });
            let result = tokio::time::timeout(Duration::from_secs(30), read).await;
            dispose(children);
            ensure!(result???, "expected non-silent PCM for {link}");
            println!("{}: one second of PCM from {}", track.title, track.url);
        }
        Ok(())
    }

    #[test]
    fn last_line_skips_blank_trailing_lines() {
        assert_eq!(last_line(b"warning\nERROR: nope\n\n"), "ERROR: nope");
        assert_eq!(last_line(b""), "unknown error");
    }
}
