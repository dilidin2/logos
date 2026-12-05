//! Port of `core/asr.py` — ASR engine: nemo-speech streaming wrapper.
//!
//! Runs `nemo-speech serve` as a child process and streams audio frames
//! from the capture queue to its realtime WebSocket. Token deltas are
//! accumulated and split into words, which are pushed into the WordStream
//! as interim events; utterance `completed` events finalize them
//! (spec section 2, docs/research.md).
//!
//! One tokio task drives each WS session: it alternates between draining
//! audio frames (each send guarded by a 10 s timeout) and consuming
//! server events. The original runs these as two asyncio tasks on one
//! socket; alternating is behaviorally equivalent for a localhost
//! connection and avoids sharing the socket between tasks.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{error, info, warn};

use crate::wordstream::WordStream;

const RECONNECT_BACKOFF_S: [f64; 4] = [1.0, 2.0, 5.0, 10.0];

// Max time a single ws.send may block before we consider the server hung.
// A healthy server drains 32 KB/s of audio; if it stops reading
// (app-level hang), the kernel TCP buffer fills in seconds and the send
// blocks forever. The timeout kills the session so it reconnects.
const SEND_TIMEOUT_S: f64 = 10.0;

// Max time for the session handshake (session.created / session.updated).
const HANDSHAKE_TIMEOUT_S: f64 = 15.0;

// App-level liveness (the send timeout cannot catch this): the server can
// keep draining the socket while its inference pipeline hangs, producing
// no events at all. If the user is speaking (measured by the pump) but no
// word is produced for WORD_STALL_TIMEOUT_S, the session is unhealthy and
// gets killed; a second stall within ESCALATION_WINDOW_S means the server
// itself is suspect and gets respawned.
const WORD_STALL_TIMEOUT_S: f64 = 60.0;
const WORD_STALL_CHECK_INTERVAL_S: f64 = 5.0;
// Speech was measured within this window => the user is speaking.
const SPEECH_RECENT_S: f64 = 30.0;
// RMS threshold (0-32767 scale) above which a frame counts as speech.
const SPEECH_RMS_THRESHOLD: f64 = 200.0;
// A second stall within this window escalates to a server respawn.
const ESCALATION_WINDOW_S: f64 = 300.0;

// Consecutive server respawns allowed before giving up (a crash loop
// means a model/config problem, not a random crash).
const MAX_SERVER_RESTARTS: usize = 5;

type RealtimeWs = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Error from one WS session attempt (or the server respawn cap).
#[derive(Debug)]
pub enum SessionError {
    Msg(String),
    /// The server crash-loop cap was hit; the ASR loop stops.
    RestartLimit(String),
}

impl SessionError {
    fn is_restart_limit(&self) -> bool {
        matches!(self, SessionError::RestartLimit(_))
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Msg(m) => f.write_str(m),
            SessionError::RestartLimit(m) => f.write_str(m),
        }
    }
}

fn language_map(language: &str) -> &'static str {
    match language {
        "it" => "it-IT",
        _ => "en-US",
    }
}

/// Locate the nemo-speech binary (PATH or default install dir).
fn find_nemo_speech() -> Result<String, String> {
    // PATH search (first match).
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("nemo-speech");
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }
    let default = std::env::var("HOME")
        .map(|h| PathBuf::from(h).join(".local/share/nemo-speech/bin/nemo-speech"))
        .unwrap_or_default();
    if default.exists() {
        return Ok(default.to_string_lossy().into_owned());
    }
    Err(
        "nemo-speech binary not found. Install it with the official script: \
         curl -fsSL https://github.com/NVIDIA/NeMo-Speech.cpp/raw/main/scripts/install.sh | sh"
            .into(),
    )
}

/// Bind to a free port on 127.0.0.1 and return it.
fn free_port() -> u16 {
    match std::net::TcpListener::bind(("127.0.0.1", 0)) {
        Ok(l) => l.local_addr().unwrap().port(),
        Err(_) => 0,
    }
}

/// Minimal HTTP GET /health probe over TCP (localhost only; keeps the
/// readiness poll dependency-free — the original uses aiohttp).
async fn health_ok(port: u16) -> bool {
    let probe = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let request =
            format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).await.ok()?;
        let head = String::from_utf8_lossy(&buf[..n]);
        Some(head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200"))
    };
    tokio::time::timeout(Duration::from_secs(2), probe)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Owns the nemo-speech server process and the realtime WS session.
pub struct AsrEngine {
    model_path: String,
    language: String,
    chunk_size_ms: u32,
    words: Arc<Mutex<WordStream>>,
    audio_rx: flume::Receiver<Vec<u8>>,
    port: Mutex<u16>,
    proc: Mutex<Option<tokio::process::Child>>,
    restarts: AtomicUsize,
    partial: Mutex<String>,
    pending_punct: Mutex<String>,
    open_indices: Mutex<Vec<u64>>,
    pub loaded: AtomicBool,
    last_word_emit_at: Mutex<Option<Instant>>,
    pub last_speech_at: Mutex<Option<Instant>>,
    last_recovery_at: Mutex<Option<Instant>>,
    pub recovery_count: AtomicUsize,
    /// Notify of the active session, so the word-stall watchdog can kill
    /// it (notifying breaks the session loop; dropping the socket at loop
    /// end closes the TCP connection). None between sessions.
    session_kill: Mutex<Option<Arc<Notify>>>,
    stop: Notify,
    stopped: AtomicBool,
    server_log_path: PathBuf,
}

impl AsrEngine {
    pub fn new(
        model_path: String,
        language: String,
        chunk_size_ms: u32,
        words: Arc<Mutex<WordStream>>,
        audio_rx: flume::Receiver<Vec<u8>>,
        server_log_path: PathBuf,
    ) -> Self {
        Self {
            model_path,
            language,
            chunk_size_ms,
            words,
            audio_rx,
            port: Mutex::new(0),
            proc: Mutex::new(None),
            restarts: AtomicUsize::new(0),
            partial: Mutex::new(String::new()),
            pending_punct: Mutex::new(String::new()),
            open_indices: Mutex::new(Vec::new()),
            loaded: AtomicBool::new(false),
            last_word_emit_at: Mutex::new(None),
            last_speech_at: Mutex::new(None),
            last_recovery_at: Mutex::new(None),
            recovery_count: AtomicUsize::new(0),
            session_kill: Mutex::new(None),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
            server_log_path,
        }
    }

    /// PID of the nemo-speech server process, if any.
    pub fn server_pid(&self) -> Option<u32> {
        self.proc.lock().unwrap().as_ref().and_then(|p| p.id())
    }

    /// Whether the nemo-speech server process is currently alive.
    pub fn server_alive(&self) -> bool {
        let mut proc = self.proc.lock().unwrap();
        // try_wait: Ok(None) = still running, Ok(Some(status)) = exited.
        // `.ok().flatten()` maps Ok(None) -> None (running) and
        // Ok(Some(status)) -> Some(status) (exited).
        match proc.as_mut().and_then(|p| p.try_wait().ok().flatten()) {
            Some(_) => false,
            None => proc.is_some(),
        }
    }

    /// Start the nemo-speech server and wait for it to be ready.
    ///
    /// The background tasks (reconnect loop + word-stall watchdog) are
    /// spawned by the caller with `Arc::clone(&engine)`.
    pub async fn start(&self) -> Result<(), String> {
        *self.port.lock().unwrap() = free_port();
        self.spawn_server()?;
        self.wait_ready(60.0).await?;
        info!(
            "ASR engine started (nemo-speech on port {})",
            *self.port.lock().unwrap()
        );
        Ok(())
    }

    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        if let Some(n) = self.session_kill.lock().unwrap().take() {
            n.notify_waiters();
        }
        // Take the Child out of the lock so the awaits below run without
        // holding it.
        let child = self.proc.lock().unwrap().take();
        if let Some(mut p) = child {
            let _ = p.start_kill();
            // Wait up to 5 s for a clean exit, then SIGKILL (original).
            let _ = tokio::time::timeout(Duration::from_secs(5), p.wait()).await;
            let _ = p.kill().await;
        }
        *self.proc.lock().unwrap() = None;
        info!("ASR engine stopped");
    }

    /// The model path to pass to nemo-speech: absolute paths are used
    /// as-is, relative paths resolve against the XDG data directory
    /// (`~/.local/share/logos` by default) — the same convention as the
    /// config validation (ADR-006 #4).
    fn resolved_model_path(&self) -> PathBuf {
        let p = Path::new(&self.model_path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            crate::xdg::data_dir().join(p)
        }
    }

    fn spawn_server(&self) -> Result<(), String> {
        let binary = find_nemo_speech()?;
        let port = *self.port.lock().unwrap();
        let chunk_size_s = self.chunk_size_ms as f64 / 1000.0;
        let model_path = self.resolved_model_path().to_string_lossy().into_owned();

        if let Some(parent) = self.server_log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.server_log_path)
            .map_err(|e| format!("cannot open {}: {e}", self.server_log_path.display()))?;
        use std::io::Write;
        let _ = writeln!(
            log_file,
            "\n=== nemo-speech spawn {} port {port} ===",
            crate::logging::local_timestamp()
        );

        let child = Command::new(&binary)
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-ui",
                "--asr-model",
                &model_path,
                "--asr.streaming.chunk_size",
                &chunk_size_s.to_string(),
                // Mid-stream end-of-utterance: emit completed events on
                // silence so words get finalized without a manual commit.
                "--asr.endpointing.enable",
            ])
            .stdout(Stdio::from(log_file.try_clone().unwrap()))
            .stderr(Stdio::from(log_file))
            .spawn()
            .map_err(|e| format!("failed to spawn nemo-speech: {e}"))?;
        *self.proc.lock().unwrap() = Some(child);
        info!(
            "nemo-speech server spawned (pid {})",
            self.server_pid().unwrap_or(0)
        );
        Ok(())
    }

    async fn wait_ready(&self, timeout_s: f64) -> Result<(), String> {
        let port = *self.port.lock().unwrap();
        let url = format!("http://127.0.0.1:{port}/health");
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s);
        while Instant::now() < deadline {
            {
                let mut proc = self.proc.lock().unwrap();
                if let Some(p) = proc.as_mut() {
                    if let Some(status) = p.try_wait().ok().flatten() {
                        return Err(format!(
                            "nemo-speech server exited early (code {})",
                            status.code().unwrap_or(-1)
                        ));
                    }
                }
            }
            if health_ok(port).await {
                self.loaded.store(true, Ordering::SeqCst);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(format!("nemo-speech server did not become ready at {url}"))
    }

    /// Ensure the nemo-speech server process is alive.
    ///
    /// Respawns it (and re-waits for readiness) if it died, counting
    /// consecutive respawns: a crash loop gives up after
    /// `MAX_SERVER_RESTARTS` so a broken model/config fails loudly
    /// instead of restarting forever.
    async fn ensure_server(&self) -> Result<(), SessionError> {
        {
            let mut proc = self.proc.lock().unwrap();
            if let Some(p) = proc.as_mut() {
                if p.try_wait().ok().flatten().is_none() {
                    return Ok(());
                }
            }
            if let Some(p) = proc.as_mut() {
                let code = p
                    .try_wait()
                    .ok()
                    .flatten()
                    .and_then(|s| s.code())
                    .unwrap_or(-1);
                error!(
                    "nemo-speech server died (exit code {code}); see {} for details",
                    self.server_log_path.display()
                );
            }
            if self.restarts.load(Ordering::SeqCst) >= MAX_SERVER_RESTARTS {
                return Err(SessionError::RestartLimit(format!(
                    "nemo-speech server restarted {} times in a row without a live session; check {}",
                    self.restarts.load(Ordering::SeqCst),
                    self.server_log_path.display()
                )));
            }
        }
        *self.port.lock().unwrap() = free_port();
        self.spawn_server().map_err(SessionError::Msg)?;
        self.restarts.fetch_add(1, Ordering::SeqCst);
        self.wait_ready(60.0).await.map_err(SessionError::Msg)?;
        info!(
            "nemo-speech server restarted (pid {}, attempt {}/{})",
            self.server_pid().unwrap_or(0),
            self.restarts.load(Ordering::SeqCst),
            MAX_SERVER_RESTARTS
        );
        Ok(())
    }

    /// The reconnect loop (original `_run`).
    pub async fn run_loop(&self) {
        let mut backoff = 0usize;
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            let result = async {
                self.ensure_server().await?;
                self.stream_session().await
            }
            .await;
            match result {
                Ok(clean) => {
                    if clean {
                        warn!("ASR session closed by server; reconnecting");
                        backoff = 0;
                    }
                }
                Err(e) => {
                    if e.is_restart_limit() {
                        error!("ASR engine stopping: {e}");
                        break;
                    }
                    warn!("ASR session failed: {e}; reconnecting");
                    let delay = RECONNECT_BACKOFF_S[backoff.min(RECONNECT_BACKOFF_S.len() - 1)];
                    tokio::select! {
                        _ = self.stop.notified() => break,
                        _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {}
                    }
                    backoff += 1;
                    self.reset_utterance();
                }
            }
        }
    }

    fn reset_utterance(&self) {
        self.partial.lock().unwrap().clear();
        self.pending_punct.lock().unwrap().clear();
        self.open_indices.lock().unwrap().clear();
    }

    fn emit_word(&self, word: &str) {
        *self.last_word_emit_at.lock().unwrap() = Some(Instant::now());
        // RNNT tokens sometimes detach punctuation (e.g. '. A sk' for
        // '. Ask'): re-attach a punct-only token to the next word.
        if !word.chars().any(|c| c.is_alphanumeric()) {
            self.pending_punct.lock().unwrap().push_str(word);
            return;
        }
        let mut full = String::new();
        {
            let mut pending = self.pending_punct.lock().unwrap();
            if !pending.is_empty() {
                full.push_str(&pending);
                pending.clear();
            }
        }
        full.push_str(word);
        let event = self.words.lock().unwrap().add_word(&full, false);
        self.open_indices.lock().unwrap().push(event.index);
    }

    /// Accumulate a token delta and emit complete words as interim.
    fn feed_delta(&self, delta: &str) {
        let mut partial = self.partial.lock().unwrap();
        partial.push_str(delta);
        while let Some(pos) = partial.find(' ') {
            let word: String = partial.drain(..=pos).collect();
            let word = word.trim_end_matches(' ');
            if word.is_empty() {
                continue;
            }
            // Emit outside the lock to avoid holding it during the
            // callback (the original holds no lock here either).
            drop(partial);
            self.emit_word(word);
            partial = self.partial.lock().unwrap();
        }
    }

    fn drain_stale_audio(&self) {
        // Discard audio buffered while the session was down: it is stale
        // for the new ASR context and would transcribe as a burst of old
        // speech.
        let mut dropped = 0usize;
        while self.audio_rx.try_recv().is_ok() {
            dropped += 1;
        }
        if dropped > 0 {
            info!("ASR session connected: discarded {dropped} stale audio frame(s)");
        }
    }

    /// Measure frame RMS to track whether the user is speaking.
    fn note_speech(&self, frame: &[u8]) {
        if frame.is_empty() {
            return;
        }
        let n = frame.len() / 2;
        let mut sum = 0.0f64;
        for i in 0..n {
            let s = i16::from_le_bytes([frame[2 * i], frame[2 * i + 1]]) as f64;
            sum += s * s;
        }
        let rms = (sum / n as f64).sqrt();
        if rms >= SPEECH_RMS_THRESHOLD {
            *self.last_speech_at.lock().unwrap() = Some(Instant::now());
        }
    }

    /// Finalize all open words of the current utterance.
    fn finalize_utterance(&self) {
        let remainder = {
            let mut p = self.partial.lock().unwrap();
            let r = p.trim().to_string();
            p.clear();
            r
        };
        {
            let mut pending = self.pending_punct.lock().unwrap();
            if !pending.is_empty() && remainder.is_empty() {
                // Trailing punct with no word: drop.
                pending.clear();
            }
        }
        if !remainder.is_empty() {
            self.emit_word(&remainder);
            self.pending_punct.lock().unwrap().clear();
        }
        let indices: Vec<u64> = {
            let mut o = self.open_indices.lock().unwrap();
            std::mem::take(&mut *o)
        };
        for index in indices {
            let _ = self.words.lock().unwrap().mark_final(index);
        }
    }

    /// One WS session: connect, handshake, then alternate audio pumping
    /// and event consumption until the socket dies. Returns Ok(true) when
    /// the server closed the socket cleanly.
    async fn stream_session(&self) -> Result<bool, SessionError> {
        let port = *self.port.lock().unwrap();
        let uri = format!("ws://127.0.0.1:{port}/v1/audio/transcriptions/realtime");
        let mut ws: RealtimeWs = tokio_tungstenite::connect_async(&uri)
            .await
            .map_err(|e| SessionError::Msg(format!("ws connect failed: {e}")))?
            .0;

        // Register this session so the word-stall watchdog can kill it.
        let kill = Arc::new(Notify::new());
        *self.session_kill.lock().unwrap() = Some(Arc::clone(&kill));

        // session.created
        let first = tokio::select! {
            msg = ws.next() => msg,
            _ = kill.notified() => return Ok(false),
            _ = self.stop.notified() => return Ok(false),
        };
        match first {
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(SessionError::Msg(format!("ws recv failed: {e}"))),
            None => {
                return Err(SessionError::Msg(
                    "ws stream ended (session.created)".into(),
                ))
            }
        }
        // A live session clears the crash-loop count.
        self.restarts.store(0, Ordering::SeqCst);

        let payload = json!({
            "type": "session.update",
            "session": {
                "sample_rate": 16000,
                "language": language_map(&self.language),
                "endpointing_ms": 800,
            },
        });
        let send_result = tokio::time::timeout(
            Duration::from_secs_f64(HANDSHAKE_TIMEOUT_S),
            ws.send(Message::Text(payload.to_string().into())),
        )
        .await;
        match send_result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(SessionError::Msg(format!("ws send failed: {e}"))),
            Err(_) => return Err(SessionError::Msg("handshake timeout (send update)".into())),
        }
        // session.updated
        let second = tokio::select! {
            msg = ws.next() => msg,
            _ = kill.notified() => return Ok(false),
            _ = self.stop.notified() => return Ok(false),
        };
        match second {
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(SessionError::Msg(format!("ws recv failed: {e}"))),
            None => {
                return Err(SessionError::Msg(
                    "ws stream ended (session.updated)".into(),
                ))
            }
        }

        self.reset_utterance();
        self.drain_stale_audio();

        let mut clean = false;
        let mut frames_sent = 0usize;
        loop {
            tokio::select! {
                frame = self.audio_rx.recv_async() => {
                    let frame = frame
                        .map_err(|e| SessionError::Msg(format!("audio queue closed: {e}")))?;
                    self.note_speech(&frame);
                    let result = tokio::time::timeout(
                        Duration::from_secs_f64(SEND_TIMEOUT_S),
                        ws.send(Message::Binary(frame.into())),
                    )
                    .await;
                    match result {
                        Ok(Ok(())) => {
                            frames_sent += 1;
                        }
                        Ok(Err(e)) => {
                            return Err(SessionError::Msg(format!("audio send failed: {e}")))
                        }
                        Err(_) => {
                            error!(
                                "nemo-speech stopped reading audio: ws.send blocked for {:.0}s after {frames_sent} frame(s) — killing session to reconnect",
                                SEND_TIMEOUT_S
                            );
                            return Err(SessionError::Msg(
                                "audio send blocked; session killed".into(),
                            ));
                        }
                    }
                }
                msg = ws.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            let event: serde_json::Value = match serde_json::from_str(&text) {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            let etype = event
                                .get("type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if etype == "conversation.item.input_audio_transcription.delta" {
                                let delta = event
                                    .get("delta")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                self.feed_delta(delta);
                            } else if etype
                                == "conversation.item.input_audio_transcription.completed"
                            {
                                self.finalize_utterance();
                            }
                        }
                        Some(Ok(Message::Close(_))) => {
                            clean = true;
                            break;
                        }
                        Some(Ok(_)) => {}
                        // Connection dead (killed or closed) or stream ended.
                        Some(Err(_)) | None => break,
                    }
                }
                _ = kill.notified() => break,
                _ = self.stop.notified() => break,
            }
        }
        *self.session_kill.lock().unwrap() = None;
        Ok(clean)
    }

    /// Detect a hung inference pipeline (no words while the user speaks).
    pub async fn word_stall_watchdog(&self) {
        loop {
            tokio::select! {
                _ = self.stop.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs_f64(WORD_STALL_CHECK_INTERVAL_S)) => {}
            }
            if let Err(e) = self.check_word_stall().await {
                // The watchdog is a safety task: an unexpected error must
                // not kill it, or recovery would stop working silently.
                error!("word-stall watchdog error: {e}");
            }
        }
    }

    /// One watchdog iteration (see `word_stall_watchdog`).
    async fn check_word_stall(&self) -> Result<(), String> {
        let last_speech = *self.last_speech_at.lock().unwrap();
        if last_speech
            .map(|t| Instant::now().duration_since(t).as_secs_f64() > SPEECH_RECENT_S)
            .unwrap_or(true)
        {
            return Ok(()); // user not speaking: silence is expected
        }
        if self.session_kill.lock().unwrap().is_none() {
            return Ok(()); // between sessions (reconnect in progress)
        }
        let last_word = *self.last_word_emit_at.lock().unwrap();
        if last_word
            .map(|t| Instant::now().duration_since(t).as_secs_f64() < WORD_STALL_TIMEOUT_S)
            .unwrap_or(false)
        {
            return Ok(()); // words are flowing
        }
        self.recover_from_stall().await
    }

    /// Kill the hung session; respawn the server if it stalled again.
    async fn recover_from_stall(&self) -> Result<(), String> {
        let last_word = *self.last_word_emit_at.lock().unwrap();
        let silence = last_word
            .map(|t| Instant::now().duration_since(t).as_secs_f64())
            .unwrap_or(f64::INFINITY);
        let escalating = self
            .last_recovery_at
            .lock()
            .unwrap()
            .map(|t| Instant::now().duration_since(t).as_secs_f64() < ESCALATION_WINDOW_S)
            .unwrap_or(false);
        self.recovery_count.fetch_add(1, Ordering::SeqCst);
        if escalating {
            error!(
                "ASR stalled again: no words for {:.0}s shortly after recovery #{} — respawning the nemo-speech server",
                silence,
                self.recovery_count.load(Ordering::SeqCst) - 1
            );
            self.kill_server_process();
        } else {
            error!(
                "ASR stalled: no words for {:.0}s while the user is speaking (server still drains the socket) — killing session to reconnect",
                silence
            );
        }
        // Kill the session so the loop reconnects.
        if let Some(n) = self.session_kill.lock().unwrap().as_ref() {
            n.notify_waiters();
        }
        *self.last_recovery_at.lock().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// Terminate the nemo-speech server; the run loop respawns it.
    fn kill_server_process(&self) {
        let mut proc = self.proc.lock().unwrap();
        if let Some(p) = proc.as_mut() {
            if p.try_wait().ok().flatten().is_none() {
                info!(
                    "terminating nemo-speech server (pid {})",
                    p.id().unwrap_or(0)
                );
                let _ = p.start_kill();
            }
        }
    }
}
