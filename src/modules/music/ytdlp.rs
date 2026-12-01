//! yt-dlp and ffmpeg plumbing: track metadata for the queue and the decoded audio stream.
//!
//! Playback is `yt-dlp <url> | ffmpeg -f f32le 48k stereo`, so one code path covers every
//! YouTube format. Both binaries are expected on `PATH`.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::logger::root;

const METADATA_TIMEOUT: Duration = Duration::from_secs(20);

/// A video the queue can play. `duration` and `thumbnail` are absent when yt-dlp has none.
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

/// Only single YouTube videos are accepted: playlists and channel pages are not expanded.
pub fn is_youtube_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.")
    {
        "youtu.be" => single_segment(url.path().strip_prefix('/').unwrap_or_default()),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            url.query_pairs()
                .any(|(key, value)| key == "v" && !value.is_empty())
                || ["/shorts/", "/live/", "/embed/"].iter().any(|prefix| {
                    single_segment(url.path().strip_prefix(prefix).unwrap_or_default())
                })
        }
        _ => false,
    }
}

fn single_segment(path: &str) -> bool {
    !path.is_empty() && !path.contains('/')
}

/// Resolves title, duration and artwork before the track is queued.
pub async fn resolve(url: &str) -> Result<TrackInfo> {
    let output = tokio::time::timeout(
        METADATA_TIMEOUT,
        tokio::process::Command::new("yt-dlp")
            .kill_on_drop(true)
            .args([
                "--dump-single-json",
                "--no-playlist",
                "--no-warnings",
                "--skip-download",
            ])
            .arg(url)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .context("yt-dlp metadata lookup timed out")?
    .context("failed to run yt-dlp; is it installed?")?;

    if !output.status.success() {
        bail!("yt-dlp rejected the URL: {}", last_line(&output.stderr));
    }
    let dump: Dump =
        serde_json::from_slice(&output.stdout).context("yt-dlp returned unexpected metadata")?;
    Ok(TrackInfo {
        url: url.to_string(),
        title: super::dashboard::safe_title(dump.title.as_deref().unwrap_or("Untitled")),
        duration: dump
            .duration
            .filter(|duration| *duration > 0.0)
            .map(|duration| duration.ceil() as u64),
        thumbnail: dump
            .thumbnail
            .filter(|thumbnail| thumbnail.starts_with("https://")),
    })
}

/// ffmpeg's stdout plus both child processes, to be killed when the track ends.
pub struct Pipeline {
    pub audio: ChildStdout,
    pub children: Vec<Child>,
}

/// Starts `yt-dlp | ffmpeg` for `url`. The returned stream is raw f32 PCM, 48 kHz, stereo.
pub fn spawn(url: &str) -> Result<Pipeline> {
    let mut downloader = Command::new("yt-dlp")
        .args([
            "--no-playlist",
            "--quiet",
            "--no-warnings",
            "-f",
            "bestaudio",
            "-o",
            "-",
        ])
        .arg(url)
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
            "https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ",
            "http://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?feature=share",
        ] {
            assert!(is_youtube_url(url), "rejected {url}");
        }
        for url in [
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/watch?list=PL123",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/c/channel",
            "https://www.youtube.com/",
            "https://youtu.be/",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=1",
            "ftp://youtube.com/watch?v=1",
            "not a url",
            "",
        ] {
            assert!(!is_youtube_url(url), "accepted {url}");
        }
    }

    #[test]
    fn last_line_skips_blank_trailing_lines() {
        assert_eq!(last_line(b"warning\nERROR: nope\n\n"), "ERROR: nope");
        assert_eq!(last_line(b""), "unknown error");
    }
}
