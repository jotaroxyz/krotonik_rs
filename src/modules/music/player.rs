//! songbird input for the ffmpeg pipeline.

use std::process::ChildStdout;

use songbird::input::{Input, RawAdapter};

use super::ytdlp::RawAudio;

/// Wraps raw f32 PCM, 48 kHz, stereo into a live songbird input.
pub fn input(audio: ChildStdout) -> Input {
    RawAdapter::new(RawAudio(audio), 48_000, 2).into()
}
