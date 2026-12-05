use super::*;
use std::io::ErrorKind;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::Instant;

use songbird::input::core::audio::{AudioBufferRef, Signal};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Source {
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    current: Cursor<Vec<u8>>,
}

impl Read for Source {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            let size = self.current.read(bytes)?;
            if size != 0 {
                return Ok(size);
            }
            match self.chunks.recv() {
                Ok(chunk) => self.current = Cursor::new(chunk?),
                Err(_) => return Ok(0),
            }
        }
    }
}

pub(crate) fn source() -> (mpsc::Sender<io::Result<Vec<u8>>>, Source) {
    let (sender, chunks) = mpsc::channel();
    (
        sender,
        Source {
            chunks,
            current: Cursor::new(Vec::new()),
        },
    )
}

pub(crate) fn parsed(input: Input) -> songbird::input::Parsed {
    let Input::Live(live, _) = input else {
        panic!("expected live PCM")
    };
    let LiveInput::Parsed(parsed) = live.promote(get_codec_registry(), get_probe()).unwrap() else {
        panic!("expected parsed PCM")
    };
    parsed
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "PCM worker did not reach expected state"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn wait_bytes(worker: &Worker, size: usize) {
    wait_until(|| worker.shared.buffer.lock().unwrap().pcm.len() == size);
}

fn wait_finished(worker: &Worker) {
    wait_until(|| worker.shared.buffer.lock().unwrap().finished);
}

fn cleanup(worker: Worker) {
    let cleanup = worker.dispose(Vec::new());
    wait_until(|| cleanup.is_finished());
    cleanup.join().unwrap();
}

#[test]
fn decodes_stereo_f32_pcm_and_counts_only_delivery() {
    let bytes = [0.25_f32, -0.5, 0.75, -1.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect::<Vec<_>>();
    let (input, worker) = input(Cursor::new(bytes)).unwrap();
    wait_finished(&worker);
    let mut parsed = parsed(input);
    assert_eq!(
        worker.progress(),
        (0, None),
        "production and promotion are not playback"
    );
    let packet = parsed.format.next_packet().unwrap();
    let AudioBufferRef::F32(decoded) = parsed.decoder.decode(&packet).unwrap() else {
        panic!("expected f32 PCM samples");
    };
    assert_eq!(decoded.spec().rate, 48_000);
    assert_eq!(decoded.spec().channels.count(), 2);
    assert_eq!(decoded.chan(0), &[0.25, 0.75]);
    assert_eq!(decoded.chan(1), &[-0.5, -1.0]);
    assert_eq!(worker.progress(), (2, None));
    assert!(
        matches!(parsed.format.next_packet(), Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof)
    );
    cleanup(worker);
}

#[test]
fn delayed_source_after_promotion_never_delays_packet_reads() {
    let (sender, source) = source();
    let (input, worker) = input(source).unwrap();
    let mut parsed = parsed(input);
    sender.send(Ok(vec![1; RESERVE_BYTES])).unwrap();
    wait_bytes(&worker, RESERVE_BYTES);
    for _ in 0..10 {
        parsed.format.next_packet().unwrap();
    }
    // release even a regressed blocking reader, so this test fails instead of hanging.
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        sender.send(Ok(vec![2; RESERVE_BYTES])).unwrap();
    });
    let start = Instant::now();
    for _ in 0..20 {
        assert!(
            parsed
                .format
                .next_packet()
                .unwrap()
                .data
                .iter()
                .all(|&byte| byte == 0)
        );
    }
    let elapsed = start.elapsed();
    release.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(100),
        "packet reads blocked for {elapsed:?}"
    );
    assert_eq!(worker.progress().0, (RESERVE_BYTES / FRAME_BYTES) as u64);
    cleanup(worker);
}

#[test]
fn underflow_retains_pcm_until_reserve_rebuilds_then_resumes_in_order() {
    let (sender, source) = source();
    let (input, worker) = input(source).unwrap();
    let mut parsed = parsed(input);
    sender.send(Ok(vec![1; RESERVE_BYTES])).unwrap();
    wait_bytes(&worker, RESERVE_BYTES);
    for _ in 0..10 {
        assert_eq!(
            &*parsed.format.next_packet().unwrap().data,
            &vec![1; PACKET_BYTES]
        );
    }
    assert!(
        parsed
            .format
            .next_packet()
            .unwrap()
            .data
            .iter()
            .all(|&b| b == 0)
    );
    let delivered = worker.progress().0;
    for index in 1..10 {
        sender
            .send(Ok(vec![(index + 1) as u8; PACKET_BYTES]))
            .unwrap();
        wait_bytes(&worker, index * PACKET_BYTES);
        assert!(
            parsed
                .format
                .next_packet()
                .unwrap()
                .data
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(worker.progress().0, delivered);
    }
    sender.send(Ok(vec![11; PACKET_BYTES])).unwrap();
    wait_bytes(&worker, RESERVE_BYTES);
    for value in 2..=11 {
        assert_eq!(
            &*parsed.format.next_packet().unwrap().data,
            &vec![value; PACKET_BYTES]
        );
    }
    assert_eq!(worker.progress().0, 2 * delivered);
    drop(sender);
    cleanup(worker);
}

struct Fragments {
    bytes: Cursor<Vec<u8>>,
    reads: usize,
}

impl Read for Fragments {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        if self.reads.is_multiple_of(17) {
            return Err(ErrorKind::Interrupted.into());
        }
        let size = bytes.len().min(self.reads % 31 + 1);
        self.bytes.read(&mut bytes[..size])
    }
}

#[test]
fn assembles_fragments_across_stereo_frames_and_queue_wrap_without_loss() {
    let expected = (0..CAPACITY_BYTES * 3)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let (input, worker) = input(Fragments {
        bytes: Cursor::new(expected.clone()),
        reads: 0,
    })
    .unwrap();
    let mut parsed = parsed(input);
    let mut actual = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline);
        let before = worker.progress().0;
        match parsed.format.next_packet() {
            Ok(packet) => {
                assert_eq!(packet.data.len() % FRAME_BYTES, 0);
                if worker.progress().0 > before {
                    actual.extend_from_slice(&packet.data);
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => panic!("unexpected PCM error: {error}"),
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(worker.progress().0 as usize * FRAME_BYTES, expected.len());
    cleanup(worker);
}

struct Counted {
    bytes: Arc<AtomicUsize>,
}

impl Read for Counted {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        bytes.fill(1);
        self.bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        Ok(bytes.len())
    }
}

#[test]
fn queue_and_staging_are_bounded_and_full_producer_cancels() {
    let bytes = Arc::new(AtomicUsize::new(0));
    let (input, worker) = input(Counted {
        bytes: bytes.clone(),
    })
    .unwrap();
    wait_bytes(&worker, CAPACITY_BYTES);
    thread::sleep(Duration::from_millis(20));
    {
        let buffer = worker.shared.buffer.lock().unwrap();
        assert_eq!(buffer.pcm.capacity(), CAPACITY_BYTES);
        assert!(bytes.load(Ordering::SeqCst) <= CAPACITY_BYTES + PACKET_BYTES);
        assert_eq!(buffer.delivered_frames, 0);
    }
    assert!(!worker.thread.is_finished());
    cleanup(worker);
    drop(input);
}

#[test]
fn short_eof_drains_below_reserve_with_exact_frame_count() {
    let expected = vec![7; FRAME_BYTES * 37];
    let (input, worker) = input(Cursor::new(expected.clone())).unwrap();
    wait_finished(&worker);
    let mut parsed = parsed(input);
    let packet = parsed.format.next_packet().unwrap();
    assert_eq!(&*packet.data, expected);
    assert_eq!(packet.dur, 37);
    assert_eq!(worker.progress(), (37, None));
    assert!(
        matches!(parsed.format.next_packet(), Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof)
    );
    cleanup(worker);
}

#[test]
fn truncated_terminal_frame_is_an_explicit_error_after_complete_frames_drain() {
    for remainder in 1..FRAME_BYTES {
        let (input, worker) = input(Cursor::new(vec![3; FRAME_BYTES * 3 + remainder])).unwrap();
        wait_finished(&worker);
        let mut parsed = parsed(input);
        assert_eq!(
            parsed.format.next_packet().unwrap().data.len(),
            FRAME_BYTES * 3
        );
        assert_eq!(
            worker.progress(),
            (3, None),
            "let the mixer finish the last PCM packet"
        );
        assert!(
            matches!(parsed.format.next_packet(), Err(Error::IoError(error)) if error.kind() == ErrorKind::InvalidData)
        );
        assert!(
            worker
                .progress()
                .1
                .unwrap()
                .contains("terminal PCM stereo frame")
        );
        cleanup(worker);
    }
}

#[test]
fn upstream_errors_drain_queued_pcm_and_reach_the_actor() {
    let (sender, source) = source();
    sender.send(Ok(vec![4; FRAME_BYTES * 5])).unwrap();
    sender
        .send(Err(io::Error::new(ErrorKind::BrokenPipe, "source failed")))
        .unwrap();
    let (input, worker) = input(source).unwrap();
    wait_finished(&worker);
    assert_eq!(worker.progress(), (0, None));
    let mut parsed = parsed(input);
    assert_eq!(
        parsed.format.next_packet().unwrap().data.len(),
        FRAME_BYTES * 5
    );
    assert_eq!(worker.progress(), (5, None));
    assert!(
        matches!(parsed.format.next_packet(), Err(Error::IoError(error)) if error.kind() == ErrorKind::BrokenPipe)
    );
    assert_eq!(worker.progress(), (5, Some("source failed".into())));
    cleanup(worker);
}

#[test]
fn source_panic_becomes_actor_visible_failure() {
    struct Panics;
    impl Read for Panics {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("test source panic")
        }
    }
    let (input, worker) = input(Panics).unwrap();
    wait_finished(&worker);
    assert_eq!(worker.progress(), (0, Some("PCM worker panicked".into())));
    cleanup(worker);
    drop(input);
}

#[tokio::test]
async fn prefill_waits_off_mixer_and_has_a_finite_deadline_and_cancel_wakeup() {
    let (sender, source) = source();
    let (input, worker) = input(source).unwrap();
    let start = Instant::now();
    wait_prefill(worker.shared.clone(), Duration::from_millis(20)).await;
    assert!(start.elapsed() >= Duration::from_millis(20));
    assert!(start.elapsed() < TEST_TIMEOUT);
    let pending = tokio::spawn(worker.prefill());
    tokio::task::yield_now().await;
    assert!(!pending.is_finished());
    worker.shared.cancel();
    tokio::time::timeout(TEST_TIMEOUT, pending)
        .await
        .unwrap()
        .unwrap();
    drop(sender);
    cleanup(worker);
    drop(input);
}

#[tokio::test]
async fn prefill_accepts_reserve_or_short_terminal_input_without_consuming_it() {
    for size in [FRAME_BYTES, RESERVE_BYTES] {
        let (input, worker) = input(Cursor::new(vec![1; size])).unwrap();
        tokio::time::timeout(TEST_TIMEOUT, worker.prefill())
            .await
            .unwrap();
        assert_eq!(worker.progress(), (0, None));
        cleanup(worker);
        drop(input);
    }
}

#[test]
#[ignore = "subprocess fixture for cancellation_kills_both_children_and_joins_blocked_pipe_worker"]
fn pipe_fixture() {
    let mut bytes = [0; 128];
    while io::stdin().read(&mut bytes).unwrap() != 0 {}
}

#[test]
fn cancellation_kills_both_children_and_joins_blocked_pipe_worker() {
    use std::process::{Command, Stdio};

    fn child() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "modules::music::player::tests::pipe_fixture",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }
    let mut downloader = child().spawn().unwrap();
    let mut decoder = child()
        .stdin(Stdio::from(downloader.stdout.take().unwrap()))
        .spawn()
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    struct Pipe {
        stdout: std::process::ChildStdout,
        calls: Arc<AtomicUsize>,
    }
    impl Read for Pipe {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.stdout.read(bytes)
        }
    }
    let (input, worker) = input(Pipe {
        stdout: decoder.stdout.take().unwrap(),
        calls: calls.clone(),
    })
    .unwrap();
    wait_until(|| calls.load(Ordering::SeqCst) >= 2);
    thread::sleep(Duration::from_millis(20));
    assert!(
        !worker.thread.is_finished(),
        "producer should be blocked in a pipe read"
    );
    let cleanup = worker.dispose(vec![downloader, decoder]);
    wait_until(|| cleanup.is_finished());
    cleanup.join().unwrap();
    drop(input);
}
