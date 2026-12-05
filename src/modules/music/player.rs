//! bounded PCM handoff from ffmpeg to songbird's synchronous mixer.

#[cfg(test)]
pub(super) mod tests;

use std::collections::VecDeque;
use std::io::{self, Cursor, Read};
use std::process::Child;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use songbird::input::{
    Input, LiveInput, RawAdapter,
    codecs::{get_codec_registry, get_probe},
    core::{
        errors::{Error, Result as AudioResult, SeekErrorKind},
        formats::{Cue, FormatOptions, FormatReader, Packet, SeekMode, SeekTo, SeekedTo, Track},
        io::MediaSourceStream,
        meta::Metadata,
    },
};
use tokio::sync::Notify;

pub(super) const SAMPLE_RATE: u64 = 48_000;
const FRAME_BYTES: usize = 8;
const PACKET_FRAMES: usize = 960;
const PACKET_BYTES: usize = PACKET_FRAMES * FRAME_BYTES;
const RESERVE_BYTES: usize = PACKET_BYTES * 10;
const CAPACITY_BYTES: usize = PACKET_BYTES * 25;
const PREFILL_TIMEOUT: Duration = Duration::from_secs(10);

struct Buffer {
    pcm: VecDeque<u8>,
    finished: bool,
    terminal_seen: bool,
    error: Option<io::Error>,
    cancelled: bool,
    delivered_frames: u64,
}

struct Shared {
    buffer: Mutex<Buffer>,
    space: Condvar,
    ready: Notify,
}

impl Shared {
    fn cancel(&self) {
        self.buffer.lock().unwrap().cancelled = true;
        self.space.notify_all();
        self.ready.notify_one();
    }
}

/// the actor owns cancellation; killing the children releases a blocked pipe read.
pub(super) struct Worker {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub(super) fn prefill(&self) -> impl Future<Output = ()> + Send + 'static {
        wait_prefill(self.shared.clone(), PREFILL_TIMEOUT)
    }

    pub(super) fn progress(&self) -> (u64, Option<String>) {
        let buffer = self.shared.buffer.lock().unwrap();
        // let the mixer finish its last PCM packet before the actor handles a terminal error.
        (
            buffer.delivered_frames,
            buffer
                .error
                .as_ref()
                .filter(|_| {
                    buffer.pcm.is_empty() && (buffer.delivered_frames == 0 || buffer.terminal_seen)
                })
                .map(ToString::to_string),
        )
    }

    pub(super) fn dispose(self, mut children: Vec<Child>) -> JoinHandle<()> {
        self.shared.cancel();
        thread::spawn(move || {
            // kill both before waiting: either pipe peer can be blocked on the other.
            for child in &mut children {
                let _ = child.kill();
            }
            for child in &mut children {
                let _ = child.wait();
            }
            let _ = self.thread.join();
        })
    }
}

async fn wait_prefill(shared: Arc<Shared>, deadline: Duration) {
    let _ = tokio::time::timeout(deadline, async {
        loop {
            let notified = shared.ready.notified();
            {
                let buffer = shared.buffer.lock().unwrap();
                if buffer.pcm.len() >= RESERVE_BYTES || buffer.finished || buffer.cancelled {
                    return;
                }
            }
            notified.await;
        }
    })
    .await;
}

pub(super) fn input(audio: impl Read + Send + 'static) -> io::Result<(Input, Worker)> {
    // parse only an in-memory header; no probe or read-ahead can consume source PCM.
    let raw: Input = RawAdapter::new(Cursor::new(Vec::<u8>::new()), SAMPLE_RATE as u32, 2).into();
    let Input::Live(live, _) = raw else {
        unreachable!()
    };
    let LiveInput::Parsed(mut parsed) = live
        .promote(get_codec_registry(), get_probe())
        .map_err(io::Error::other)?
    else {
        unreachable!("raw PCM header must produce a parsed input");
    };
    let shared = Arc::new(Shared {
        buffer: Mutex::new(Buffer {
            pcm: VecDeque::with_capacity(CAPACITY_BYTES),
            finished: false,
            terminal_seen: false,
            error: None,
            cancelled: false,
            delivered_frames: 0,
        }),
        space: Condvar::new(),
        ready: Notify::new(),
    });
    let producer = shared.clone();
    let thread = thread::Builder::new()
        .name("music-pcm".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                produce(audio, &producer)
            }))
            .unwrap_or_else(|_| Err(io::Error::other("PCM worker panicked")));
            let mut buffer = producer.buffer.lock().unwrap();
            buffer.error = result.err();
            buffer.finished = true;
            drop(buffer);
            producer.ready.notify_one();
        })?;
    parsed.format = Box::new(PcmFormat {
        header: parsed.format,
        shared: shared.clone(),
        buffering: true,
        timestamp: 0,
    });
    Ok((
        Input::Live(LiveInput::Parsed(parsed), None),
        Worker { shared, thread },
    ))
}

fn produce(mut audio: impl Read, shared: &Shared) -> io::Result<()> {
    // includes the unfinished stereo frame; never stage an unbounded source read.
    let mut staging = [0; PACKET_BYTES];
    let mut pending = 0;
    loop {
        {
            let mut buffer = shared.buffer.lock().unwrap();
            while buffer.pcm.len() == CAPACITY_BYTES && !buffer.cancelled {
                buffer = shared.space.wait(buffer).unwrap();
            }
            if buffer.cancelled {
                return Ok(());
            }
        }
        let size = match audio.read(&mut staging[pending..]) {
            Ok(0) if pending != 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete terminal PCM stereo frame",
                ));
            }
            Ok(0) => return Ok(()),
            Ok(size) => size,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let total = pending + size;
        let aligned = total / FRAME_BYTES * FRAME_BYTES;
        let mut offset = 0;
        let mut buffer = shared.buffer.lock().unwrap();
        while offset < aligned {
            while buffer.pcm.len() == CAPACITY_BYTES && !buffer.cancelled {
                buffer = shared.space.wait(buffer).unwrap();
            }
            if buffer.cancelled {
                return Ok(());
            }
            let size = (CAPACITY_BYTES - buffer.pcm.len()).min(aligned - offset);
            buffer.pcm.extend(&staging[offset..offset + size]);
            offset += size;
            shared.ready.notify_one();
        }
        drop(buffer);
        pending = total - aligned;
        staging.copy_within(aligned..total, 0);
    }
}

struct PcmFormat {
    header: Box<dyn FormatReader>,
    shared: Arc<Shared>,
    buffering: bool,
    timestamp: u64,
}

impl FormatReader for PcmFormat {
    fn try_new(_: MediaSourceStream, _: &FormatOptions) -> AudioResult<Self> {
        Err(Error::Unsupported("PCM handoff needs a producer"))
    }

    fn cues(&self) -> &[Cue] {
        self.header.cues()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.header.metadata()
    }

    fn seek(&mut self, _: SeekMode, _: SeekTo) -> AudioResult<SeekedTo> {
        Err(Error::SeekError(SeekErrorKind::Unseekable))
    }

    fn tracks(&self) -> &[Track] {
        self.header.tracks()
    }

    fn next_packet(&mut self) -> AudioResult<Packet> {
        let mut pcm = vec![0; PACKET_BYTES].into_boxed_slice();
        let mut buffer = self.shared.buffer.lock().unwrap();
        if buffer.cancelled {
            return Err(Error::IoError(io::ErrorKind::UnexpectedEof.into()));
        }
        if buffer.finished && buffer.pcm.is_empty() {
            buffer.terminal_seen = true;
            return Err(Error::IoError(buffer.error.as_ref().map_or_else(
                || io::ErrorKind::UnexpectedEof.into(),
                |error| io::Error::new(error.kind(), error.to_string()),
            )));
        }
        if self.buffering && (buffer.pcm.len() >= RESERVE_BYTES || buffer.finished) {
            self.buffering = false;
        }
        if !buffer.finished && buffer.pcm.len() < PACKET_BYTES {
            self.buffering = true;
        }
        if !self.buffering {
            let size = buffer.pcm.len().min(PACKET_BYTES);
            for target in &mut pcm[..size] {
                *target = buffer.pcm.pop_front().unwrap();
            }
            buffer.delivered_frames += (size / FRAME_BYTES) as u64;
            if buffer.finished {
                pcm = pcm[..size].into();
            }
            self.shared.space.notify_one();
        }
        drop(buffer);
        let frames = (pcm.len() / FRAME_BYTES) as u64;
        let packet = Packet::new_from_boxed_slice(0, self.timestamp, frames, pcm);
        self.timestamp += frames;
        Ok(packet)
    }

    fn into_inner(self: Box<Self>) -> MediaSourceStream {
        self.header.into_inner()
    }
}
