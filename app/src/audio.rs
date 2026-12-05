//! Port of `core/audio.py` — non-blocking microphone capture.
//!
//! Uses cpal (PortAudio underneath, same as sounddevice) with a callback
//! on PortAudio's own thread; each 160 ms block is pushed into a bounded
//! flume channel (the original's `asyncio.Queue(maxsize=64)`). If the
//! consumer lags, frames are dropped and a throttled warning is logged
//! (spec section 3.3).
//!
//! The cpal `Stream` is not `Send`, so it lives on a dedicated owner
//! thread for its whole lifetime; the watchdog task talks to that thread
//! over a command channel (restart / stop).
//!
//! Watchdog: PortAudio can silently stop delivering callbacks (ALSA
//! input_overflow on Linux, device errors). The watchdog detects the
//! silence and asks the owner thread to re-open the stream, capped so a
//! broken device fails loudly instead of restarting forever.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Stream, StreamConfig};
use tracing::{error, info, warn};

// Watchdog: no audio frame delivered for this long => the PortAudio
// callback has stopped; restart the stream.
const STALL_TIMEOUT_S: f64 = 10.0;
const WATCHDOG_INTERVAL_S: f64 = 5.0;
// Throttle interval for the "consumer lagging" warning.
const DROP_WARNING_INTERVAL_S: f64 = 5.0;
// More than this many restarts inside the window below => give up and
// log loudly (the device is broken, restarting won't help).
const RESTART_WINDOW_S: f64 = 600.0;
const MAX_RESTARTS: usize = 3;
const DEAD_LOG_INTERVAL_S: f64 = 60.0;

/// Mutable state shared between the PortAudio callback thread, the stream
/// owner thread and the watchdog task (locked briefly at ~6 Hz —
/// negligible contention).
#[derive(Default)]
struct State {
    last_frame_at: Option<Instant>,
    frames_dropped: u64,
    last_drop_warning: Option<Instant>,
    overflow_count: u64,
    last_overflow_log: Option<Instant>,
    captured_seconds: f64,
    restart_times: Vec<Instant>,
    last_dead_log: Option<Instant>,
    /// Whether the owner thread currently holds an open stream.
    stream_up: bool,
}

enum StreamCmd {
    Restart,
    Stop,
}

/// Microphone capture feeding a bounded channel of PCM16 frames.
pub struct AudioCapture {
    sample_rate: u32,
    chunk_frames: u32,
    sender: flume::Sender<Vec<u8>>,
    state: Arc<Mutex<State>>,
    started: AtomicBool,
    control_tx: flume::Sender<StreamCmd>,
    control_rx: Mutex<Option<flume::Receiver<StreamCmd>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Open the default input device with the given parameters.
fn open_stream(
    state: &Arc<Mutex<State>>,
    sender: &flume::Sender<Vec<u8>>,
    sample_rate: u32,
    chunk_frames: u32,
) -> Result<Stream, String> {
    let host = cpal::default_host();
    let device: cpal::Device = host
        .default_input_device()
        .ok_or_else(|| "no default input device".to_string())?;

    let config = StreamConfig {
        channels: 1,
        sample_rate: cpal::SampleRate(sample_rate),
        buffer_size: cpal::BufferSize::Fixed(chunk_frames),
    };

    // One Arc per callback: each closure captures its own clone.
    let cb_state_data = Arc::clone(state);
    let cb_state_err = Arc::clone(state);
    let cb_sender = sender.clone();

    device
        .build_input_stream(
            &config,
            move |data: &[i16], _info: &cpal::InputCallbackInfo| {
                // cpal 0.15 does not expose the PortAudio input_overflow
                // flag in the data callback; capture losses surface in
                // the error callback below and are counted there.
                let mut s = cb_state_data.lock().unwrap();
                // The frame was delivered to the callback even if it is
                // dropped below (original behavior).
                s.last_frame_at = Some(Instant::now());
                s.captured_seconds += data.len() as f64 / sample_rate as f64;
                // Copy: PortAudio reuses this buffer. Explicit
                // little-endian (the original relied on native order).
                let bytes: Vec<u8> = data.iter().flat_map(|s| s.to_le_bytes()).collect();
                drop(s);
                if cb_sender.try_send(bytes).is_err() {
                    let mut s = cb_state_data.lock().unwrap();
                    s.frames_dropped += 1;
                    let now = Instant::now();
                    let due = s
                        .last_drop_warning
                        .map(|t| now.duration_since(t).as_secs_f64() >= DROP_WARNING_INTERVAL_S)
                        .unwrap_or(true);
                    if due {
                        s.last_drop_warning = Some(now);
                        warn!(
                            "Audio consumer lagging: dropped {} frame(s)",
                            s.frames_dropped
                        );
                    }
                }
            },
            move |err: cpal::StreamError| {
                // Stream errors (device disconnect, overflow on some
                // backends): counted like the original's input_overflow.
                let mut s = cb_state_err.lock().unwrap();
                s.overflow_count += 1;
                let now = Instant::now();
                let due = s
                    .last_overflow_log
                    .map(|t| now.duration_since(t).as_secs_f64() >= DROP_WARNING_INTERVAL_S)
                    .unwrap_or(true);
                if due {
                    s.last_overflow_log = Some(now);
                    warn!(
                        "PortAudio input_overflow: {} frame(s) lost at capture ({err})",
                        s.overflow_count
                    );
                }
            },
            None,
        )
        .map_err(|e| format!("failed to build input stream: {e}"))
}

/// Dedicated owner thread for the cpal Stream (which is not `Send`):
/// executes restart/stop commands from the watchdog until told to exit.
fn stream_thread(
    control_rx: flume::Receiver<StreamCmd>,
    state: Arc<Mutex<State>>,
    sender: flume::Sender<Vec<u8>>,
    sample_rate: u32,
    chunk_frames: u32,
    initial: Option<Stream>,
) {
    let mut stream: Option<Stream> = initial;

    while let Ok(cmd) = control_rx.recv() {
        match cmd {
            StreamCmd::Restart => {
                drop(stream.take());
                stream = match open_stream(&state, &sender, sample_rate, chunk_frames) {
                    Ok(s) => {
                        let mut st = state.lock().unwrap();
                        st.stream_up = true;
                        // Treat the restart moment as "frame just
                        // delivered": if the new stream is also dead, the
                        // stall check triggers again (cap-limited)
                        // instead of waiting forever for a first frame
                        // that never comes.
                        st.last_frame_at = Some(Instant::now());
                        st.restart_times.push(Instant::now());
                        info!(
                            "Microphone stream restarted (restart #{})",
                            st.restart_times.len()
                        );
                        Some(s)
                    }
                    Err(e) => {
                        error!("Microphone restart failed: {e}");
                        let mut st = state.lock().unwrap();
                        st.stream_up = false;
                        // Count failed attempts too so a broken device
                        // hits the cap instead of retrying forever.
                        st.restart_times.push(Instant::now());
                        None
                    }
                };
            }
            StreamCmd::Stop => break,
        }
    }
    drop(stream);
    state.lock().unwrap().stream_up = false;
}

impl AudioCapture {
    /// Create a capture whose queue holds 64 frames (the original's
    /// `asyncio.Queue(maxsize=64)`). `sender` is the channel's sending
    /// end, created by the caller together with the receiving end handed
    /// to the ASR engine.
    pub fn new(sample_rate: u32, chunk_frames: u32, sender: flume::Sender<Vec<u8>>) -> Self {
        let (control_tx, control_rx) = flume::bounded(16);
        Self {
            sample_rate,
            chunk_frames,
            sender,
            state: Arc::new(Mutex::new(State::default())),
            started: AtomicBool::new(false),
            control_tx,
            control_rx: Mutex::new(Some(control_rx)),
            thread: Mutex::new(None),
        }
    }

    /// A clone of the queue's sending end (used by `--test-wav` mode to
    /// feed frames without a microphone).
    pub fn sender(&self) -> flume::Sender<Vec<u8>> {
        self.sender.clone()
    }

    /// Loop time of the most recent delivered frame (None until first).
    pub fn last_frame_at(&self) -> Option<Instant> {
        self.state.lock().unwrap().last_frame_at
    }

    /// Frames lost at capture (PortAudio input_overflow).
    pub fn overflow_count(&self) -> u64 {
        self.state.lock().unwrap().overflow_count
    }

    pub fn dropped_frames(&self) -> u64 {
        self.state.lock().unwrap().frames_dropped
    }

    pub fn captured_seconds(&self) -> f64 {
        self.state.lock().unwrap().captured_seconds
    }

    /// Frames buffered in the queue, not yet consumed.
    pub fn queue_depth(&self) -> usize {
        self.sender.len()
    }

    /// Start capturing: spawn the stream owner thread and wait for the
    /// first open attempt to report back (a failed open fails startup,
    /// like the original).
    pub fn start(&self) -> Result<(), String> {
        self.started.store(true, Ordering::SeqCst);
        let control_rx = self
            .control_rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| "audio capture already started".to_string())?;
        let (opened_tx, opened_rx) = flume::bounded(1);
        let state = Arc::clone(&self.state);
        let sender = self.sender.clone();
        let sample_rate = self.sample_rate;
        let chunk_frames = self.chunk_frames;
        let handle = std::thread::spawn(move || {
            let stream: Option<Stream> =
                match open_stream(&state, &sender, sample_rate, chunk_frames) {
                    Ok(s) => {
                        state.lock().unwrap().stream_up = true;
                        Some(s)
                    }
                    Err(e) => {
                        error!("Microphone stream is down (open failed): {e}");
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
            let _ = opened_tx.send(Ok(()));
            stream_thread(control_rx, state, sender, sample_rate, chunk_frames, stream);
        });
        *self.thread.lock().unwrap() = Some(handle);
        match opened_rx
            .recv()
            .map_err(|e| format!("audio stream thread died: {e}"))?
        {
            Ok(()) => {}
            Err(e) => return Err(e),
        }
        // Baseline so the watchdog can also detect a stream that is dead
        // from the start (no first frame ever delivered).
        self.state.lock().unwrap().last_frame_at = Some(Instant::now());
        info!(
            "Microphone opened (default input device, {} Hz mono)",
            self.sample_rate
        );
        Ok(())
    }

    fn can_restart(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        s.restart_times
            .retain(|t| now.duration_since(*t).as_secs_f64() <= RESTART_WINDOW_S);
        s.restart_times.len() < MAX_RESTARTS
    }

    /// Ask the owner thread to re-open the stream (the watchdog's
    /// recovery action).
    fn request_restart(&self) {
        if self.control_tx.try_send(StreamCmd::Restart).is_err() {
            // The owner thread is gone (or the queue is full): count the
            // attempt so the cap is hit, like the original.
            self.state
                .lock()
                .unwrap()
                .restart_times
                .push(Instant::now());
        }
    }

    /// Watchdog task: detect a dead PortAudio callback and restart the
    /// stream (see the module docs). Runs until `stop` is notified.
    pub async fn run_watchdog(&self, stop: &tokio::sync::Notify) {
        loop {
            tokio::select! {
                _ = stop.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs_f64(WATCHDOG_INTERVAL_S)) => {}
            }
            if !self.started.load(Ordering::SeqCst) {
                continue; // not started / shutting down
            }
            let stream_down = !self.state.lock().unwrap().stream_up;
            if stream_down {
                // The stream never opened or a previous restart failed to
                // re-open it: retry while the cap allows, then log loudly.
                if self.can_restart() {
                    error!("Microphone stream is down — retrying open");
                    self.request_restart();
                } else {
                    let mut s = self.state.lock().unwrap();
                    let now = Instant::now();
                    let due = s
                        .last_dead_log
                        .map(|t| now.duration_since(t).as_secs_f64() >= DEAD_LOG_INTERVAL_S)
                        .unwrap_or(true);
                    if due {
                        s.last_dead_log = Some(now);
                        error!(
                            "Microphone stream is down (open failed) and the restart cap ({MAX_RESTARTS}) is hit — capture dead, restart logos"
                        );
                    }
                }
                continue;
            }
            let last_frame_at = self.state.lock().unwrap().last_frame_at;
            let Some(last_frame_at) = last_frame_at else {
                continue; // stream just opened, waiting for first frames
            };
            let silence = Instant::now().duration_since(last_frame_at).as_secs_f64();
            if silence < STALL_TIMEOUT_S {
                continue;
            }
            if self.can_restart() {
                error!(
                    "Microphone stalled for {:.0}s (PortAudio callback stopped delivering frames) — restarting stream",
                    silence
                );
                self.request_restart();
            } else {
                let mut s = self.state.lock().unwrap();
                let now = Instant::now();
                let due = s
                    .last_dead_log
                    .map(|t| now.duration_since(t).as_secs_f64() >= DEAD_LOG_INTERVAL_S)
                    .unwrap_or(true);
                if due {
                    s.last_dead_log = Some(now);
                    error!(
                        "Microphone stalled for {:.0}s and the restart cap ({MAX_RESTARTS} in {:.0}s) is hit — capture is dead, restart logos",
                        silence, RESTART_WINDOW_S
                    );
                }
            }
        }
    }

    pub fn stop(&self) {
        self.started.store(false, Ordering::SeqCst);
        let _ = self.control_tx.try_send(StreamCmd::Stop);
        let handle = self.thread.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        let s = self.state.lock().unwrap();
        info!(
            "Audio capture stopped ({:.1} s captured, {} frame(s) dropped)",
            s.captured_seconds, s.frames_dropped
        );
    }
}
