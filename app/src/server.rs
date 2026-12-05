//! Port of `core/server.py` — overlay page, WebSocket events, health.
//!
//! Owns the background pipeline (audio capture, ASR engine, keyword
//! engine, plugins). Binds to the configured host (127.0.0.1 by default,
//! spec section 9).
//!
//! Fix #2 (ADR-006): `/health` `words_total` counts finalized words only
//! (the original used `WordStream.total_words`, which also counted
//! interim words); `words_per_sec` follows the same count.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::{
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        State,
    },
    http::header,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::json;
use tokio::sync::{broadcast, Notify};
use tracing::{info, warn};

use crate::asr::AsrEngine;
use crate::audio::AudioCapture;
use crate::config::Config;
use crate::keywords::{self, KeywordEngine, Trigger};
use crate::plugins::PluginManager;
use crate::wordstream::{WordEvent, WordStream};

// Overlay assets embedded in the binary (self-contained bare-binary
// install, ADR-001).
const INDEX_HTML: &str = include_str!("../assets/index.html");
const OVERLAY_CSS: &str = include_str!("../assets/overlay.css");
const OVERLAY_JS: &str = include_str!("../assets/overlay.js");

// App-level liveness probe: sent to every client so the overlay's stale
// watchdog (overlay.js) can detect silently dead connections.
const HEARTBEAT_INTERVAL_S: f64 = 15.0;

// Interval of the pipeline stage monitor: logs the state of every stage
// so a "subtitles stopped" incident shows exactly where and when.
const PIPELINE_LOG_INTERVAL_S: f64 = 15.0;

// No-words watchdog thresholds.
const NO_WORD_WARN_S: f64 = 30.0;
const NO_WORD_LOG_INTERVAL_S: f64 = 60.0;
const NEVER_WORD_WARMUP_S: f64 = 90.0;

/// Holds pipeline state shared between the app and its background tasks.
pub struct Core {
    pub config: Config,
    pub started_at: Instant,
    pub audio: AudioCapture,
    pub words: Arc<Mutex<WordStream>>,
    pub asr: Arc<AsrEngine>,
    pub plugins: Mutex<PluginManager>,
    pub keywords: Mutex<KeywordEngine>,
    /// Finalized words only (fix #2: the original's /health also counted
    /// interim words).
    pub words_total: AtomicU64,
    /// Monotonic time of the last word event (None until the first);
    /// used by the pipeline monitor's no-words watchdog.
    pub last_word_at: Mutex<Option<Instant>>,
    /// Connected overlay clients (for /health and the pipeline line).
    pub clients: AtomicUsize,
    /// Broadcast of JSON events to all overlay clients.
    pub event_tx: broadcast::Sender<String>,
    /// Notified at shutdown; all background loops select on it.
    pub stop: Arc<Notify>,
}

impl Core {
    pub fn new(config: Config, state_dir: &std::path::Path) -> Arc<Self> {
        let (tx, rx) = flume::bounded(64);
        let audio = AudioCapture::new(config.sample_rate, 2560, tx);
        let words = Arc::new(Mutex::new(WordStream::new(config.window_size, None)));
        let asr = Arc::new(AsrEngine::new(
            config.model_path.clone(),
            config.language.clone(),
            config.chunk_size_ms,
            Arc::clone(&words),
            rx,
            state_dir.join("nemo-speech.log"),
        ));
        let triggers: Vec<Trigger> = config
            .triggers
            .iter()
            .map(|t| Trigger {
                normalized: keywords::normalize(&t.trigger),
                raw: t.trigger.clone(),
                action: t.action.clone(),
                args: t.args.clone(),
            })
            .collect();
        let keywords = Mutex::new(KeywordEngine::new(
            triggers,
            config.cooldown_seconds,
            config.show_keyword_triggers,
            config.fuzzy_distance,
        ));
        let (event_tx, _) = broadcast::channel(64);
        let core = Arc::new(Core {
            config,
            started_at: Instant::now(),
            audio,
            words,
            asr,
            plugins: Mutex::new(PluginManager::new()),
            keywords,
            words_total: AtomicU64::new(0),
            last_word_at: Mutex::new(None),
            clients: AtomicUsize::new(0),
            event_tx,
            stop: Arc::new(Notify::new()),
        });
        // Wire the word callback now that the Core exists (the original
        // passes a bound method at construction; the callback captures
        // the Core, so it is set after construction through the Arc).
        core.words.lock().unwrap().set_on_word(Box::new({
            let c = Arc::clone(&core);
            move |event: &WordEvent| c.on_word(event)
        }));
        core
    }

    fn on_word(&self, event: &WordEvent) {
        *self.last_word_at.lock().unwrap() = Some(Instant::now());
        if event.is_final {
            self.words_total.fetch_add(1, Ordering::SeqCst);
        }
        self.broadcast(&json!({
            "type": "word",
            "text": event.text,
            "index": event.index,
            "is_final": event.is_final,
        }));
    }

    /// Push a word/trigger event to all connected overlay clients.
    pub fn broadcast(&self, payload: &serde_json::Value) {
        if let Ok(text) = serde_json::to_string(payload) {
            let _ = self.event_tx.send(text);
        }
    }

    pub fn health_payload(&self) -> serde_json::Value {
        let elapsed = self.started_at.elapsed().as_secs_f64().max(1.0);
        let words_total = self.words_total.load(Ordering::SeqCst);
        json!({
            "status": "ok",
            "asr_loaded": self.asr.loaded.load(Ordering::SeqCst),
            "asr_process": {
                "pid": self.asr.server_pid(),
                "alive": self.asr.server_alive(),
            },
            "audio": {
                "captured_seconds": (self.audio.captured_seconds() * 10.0).round() / 10.0,
                "queue_depth": self.audio.queue_depth(),
                "dropped_frames": self.audio.dropped_frames(),
            },
            "words_total": words_total,
            "words_per_sec": ((words_total as f64) / elapsed * 100.0).round() / 100.0,
            "window": self.words.lock().unwrap().window_text(),
            "plugins": self.plugins.lock().unwrap().connected_map(),
        })
    }
}

/// Build the axum app wired to the given core instance.
pub fn router(core: Arc<Core>) -> Router {
    // `json.dumps(core.config["overlay"])` injected into the placeholder
    // (original overlay.js serving behavior). The Arc keeps the handler
    // closure `Clone` (axum handlers must be cloneable per request).
    let overlay_js = std::sync::Arc::new({
        let cfg_json = json!({
            "host": core.config.host,
            "port": core.config.port,
            "window_size": core.config.window_size,
            "font_family": core.config.font_family,
            "font_size_px": core.config.font_size_px,
            "color": core.config.color,
            "highlight_color": core.config.highlight_color,
            "dim_step": core.config.dim_step,
            "hide_after_seconds": core.config.hide_after_seconds,
            "show_keyword_triggers": core.config.show_keyword_triggers,
        });
        OVERLAY_JS.replace(
            "/*__CONFIG__*/{}",
            &serde_json::to_string(&cfg_json).unwrap(),
        )
    });

    Router::new()
        .route("/", get(index))
        .route("/overlay.css", get(overlay_css))
        .route(
            "/overlay.js",
            get(move || {
                let js = overlay_js.clone();
                async move { js.to_string() }
            }),
        )
        .route("/health", get(health))
        .route("/ws", get(ws_upgrade))
        .with_state(core)
}

async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
}

async fn overlay_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        OVERLAY_CSS,
    )
}

async fn health(State(core): State<Arc<Core>>) -> Json<serde_json::Value> {
    Json(core.health_payload())
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(core): State<Arc<Core>>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, core))
}

async fn handle_ws(mut socket: WebSocket, core: Arc<Core>) {
    let mut events = core.event_tx.subscribe();
    core.clients.fetch_add(1, Ordering::SeqCst);
    info!(
        "Overlay client connected ({} total)",
        core.clients.load(Ordering::SeqCst)
    );
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                    // Client-to-server traffic is ignored (the original
                    // only reads to detect disconnects).
                    Some(Ok(_)) => {}
                }
            }
            event = events.recv() => {
                match event {
                    Ok(text) => {
                        if socket.send(WsMessage::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    // Slow client: the lagged events are dropped (the
                    // original's _safe_send swallows per-client send
                    // errors too).
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::debug!("overlay client lagged by {n} event(s); dropped")
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    core.clients.fetch_sub(1, Ordering::SeqCst);
    info!(
        "Overlay client disconnected ({} total)",
        core.clients.load(Ordering::SeqCst)
    );
}

/// Start all pipeline stages (the original's lifespan startup).
/// `use_mic` is false in `--test-wav` mode, which feeds a WAV into the
/// audio queue instead (mirrors scripts/phase3_e2e_test.py).
pub async fn start_pipeline(core: Arc<Core>, use_mic: bool) -> Result<(), String> {
    info!(
        "logos starting (host {}:{})",
        core.config.host, core.config.port
    );

    let stop = Arc::clone(&core.stop);
    {
        let c = Arc::clone(&core);
        let s = Arc::clone(&stop);
        tokio::spawn(async move { heartbeat(c, &s).await });
    }
    {
        let c = Arc::clone(&core);
        let s = Arc::clone(&stop);
        tokio::spawn(async move { pipeline_monitor(c, &s).await });
    }
    {
        let s = Arc::clone(&stop);
        tokio::spawn(async move { loop_lag_monitor(&s).await });
    }

    if use_mic {
        core.audio
            .start()
            .map_err(|e| format!("audio capture failed: {e}"))?;
    }
    core.asr
        .start()
        .await
        .map_err(|e| format!("ASR engine failed to start: {e}"))?;
    {
        let e = Arc::clone(&core.asr);
        tokio::spawn(async move {
            e.run_loop().await;
        });
    }
    {
        let e = Arc::clone(&core.asr);
        tokio::spawn(async move {
            e.word_stall_watchdog().await;
        });
    }
    if use_mic {
        let c = Arc::clone(&core);
        let s = Arc::clone(&stop);
        tokio::spawn(async move {
            c.audio.run_watchdog(&s).await;
        });
    }

    core.plugins.lock().unwrap().start(&core.config);

    {
        let c = Arc::clone(&core);
        let s = Arc::clone(&stop);
        tokio::spawn(async move { keyword_loop(c, &s).await });
    }
    info!(
        "Keyword engine started ({} trigger(s))",
        core.config.triggers.len()
    );
    Ok(())
}

/// Tear down the pipeline stages (the original's lifespan shutdown).
pub async fn shutdown_pipeline(core: &Arc<Core>) {
    core.stop.notify_waiters();
    // The monitor/keyword loops exit on the stop notification; the ASR
    // stop also kills the session and the nemo-speech process.
    core.asr.stop().await;
    core.plugins.lock().unwrap().stop();
    core.audio.stop();
    info!("logos shutdown complete");
}

/// Periodically ping all overlay clients.
async fn heartbeat(core: Arc<Core>, stop: &Notify) {
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            _ = tokio::time::sleep(Duration::from_secs_f64(HEARTBEAT_INTERVAL_S)) => {}
        }
        core.broadcast(&json!({ "type": "ping" }));
    }
}

/// Log the state of every pipeline stage on an interval.
///
/// This is the incident trail: after a "subtitles stopped" event the file
/// log shows which stage went quiet (audio frames, ASR process, words)
/// and when.
async fn pipeline_monitor(core: Arc<Core>, stop: &Notify) {
    let start = Instant::now();
    let mut last_no_word_log: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            _ = tokio::time::sleep(Duration::from_secs_f64(PIPELINE_LOG_INTERVAL_S)) => {}
        }
        let now = Instant::now();
        let audio = &core.audio;
        let last_frame_age = audio
            .last_frame_at()
            .map(|t| now.duration_since(t).as_secs_f64());
        let last_word_age = core
            .last_word_at
            .lock()
            .unwrap()
            .map(|t| now.duration_since(t).as_secs_f64());
        let last_speech_age = core
            .asr
            .last_speech_at
            .lock()
            .unwrap()
            .map(|t| now.duration_since(t).as_secs_f64());
        let fmt_age = |age: Option<f64>| match age {
            Some(a) => format!("{a:.1}s"),
            None => "n/a".to_string(),
        };
        let pid = core
            .asr
            .server_pid()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "None".into());
        info!(
            "pipeline | audio: captured={:.1}s last_frame={} queue={} dropped={} overflows={} | asr: pid={} alive={} | words: total={} last_word={} | speech: last_speech={} recoveries={} | clients={}",
            audio.captured_seconds(),
            fmt_age(last_frame_age),
            audio.queue_depth(),
            audio.dropped_frames(),
            audio.overflow_count(),
            pid,
            core.asr.server_alive(),
            core.words.lock().unwrap().total_words,
            fmt_age(last_word_age),
            fmt_age(last_speech_age),
            core.asr.recovery_count.load(Ordering::SeqCst),
            core.clients.load(Ordering::SeqCst),
        );
        // No-words watchdog: flag a silent pipeline (throttled).
        let since_start = now.duration_since(start).as_secs_f64();
        let since_last_log = last_no_word_log
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(f64::INFINITY);
        if let Some(last_word_age) = last_word_age {
            if last_word_age > NO_WORD_WARN_S && since_last_log > NO_WORD_LOG_INTERVAL_S {
                warn!(
                    "No words for {last_word_age:.0}s — mic silence or pipeline stall; check audio/asr stages in the pipeline line"
                );
                last_no_word_log = Some(now);
            }
        } else if since_start > NEVER_WORD_WARMUP_S && since_last_log > NO_WORD_LOG_INTERVAL_S {
            warn!("Pipeline running for {since_start:.0}s but no words ever — check mic/ASR",);
            last_no_word_log = Some(now);
        }
    }
}

/// Detect runtime stalls: if a 1 s sleep takes much longer than 1 s,
/// something delayed the tasks — logged so the stall is visible in the
/// file log.
async fn loop_lag_monitor(stop: &Notify) {
    loop {
        let start = Instant::now();
        tokio::select! {
            _ = stop.notified() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed - 1.0 > 2.0 {
            warn!("Event loop stalled for {elapsed:.1}s");
        }
    }
}

/// Keyword engine polling task (original `KeywordEngine._run`): poll
/// every 0.2 s, match only when the finalized window text changed.
async fn keyword_loop(core: Arc<Core>, stop: &Notify) {
    let t0 = Instant::now();
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        let text = core.words.lock().unwrap().finalized_window_text();
        let fired = core
            .keywords
            .lock()
            .unwrap()
            .poll(&text, t0.elapsed().as_secs_f64());
        for f in fired {
            let args_str = match &f.args {
                Some(v) if v.as_mapping().is_some_and(|m| !m.is_empty()) => {
                    format!(" {}", crate::config::py_repr(v))
                }
                _ => String::new(),
            };
            info!("Trigger {:?} fired -> {}{}", f.raw, f.action, args_str);
            let show = core.keywords.lock().unwrap().show_triggers;
            if show {
                core.broadcast(&json!({
                    "type": "trigger",
                    "trigger": f.raw,
                    "action": f.action,
                }));
            }
            // Fire-and-forget dispatch (original `asyncio.create_task`). The
            // plugin's Arc is cloned out of the manager's lock before
            // awaiting, so the lock is never held across an await.
            // Fix #3: unknown plugin/action are skipped with a warning
            // instead of raising.
            let c = Arc::clone(&core);
            let plugin_name = f.plugin.clone();
            let action_name = f.action_name.clone();
            let args = f.args.clone();
            tokio::spawn(async move {
                let plugin: Option<Arc<dyn crate::plugins::Plugin>> = {
                    let mgr = c.plugins.lock().unwrap();
                    mgr.get(&plugin_name)
                };
                let Some(plugin) = plugin else {
                    tracing::warn!("Action {plugin_name}.{action_name} not registered; skipping");
                    return;
                };
                if !plugin.actions().contains(&action_name.to_string()) {
                    tracing::warn!("Action {plugin_name}.{action_name} not registered; skipping");
                    return;
                }
                plugin.execute(&action_name, args.as_ref()).await;
            });
        }
    }
}
