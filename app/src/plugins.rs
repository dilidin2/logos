//! Port of `core/plugins.py` + `plugins/base.py` +
//! `plugins/obs_plugin/obs_plugin.py` — plugin manager and the OBS
//! plugin (obs-websocket 5.x via the `obws` crate).
//!
//! The plugin manager loads the plugins enabled in config, runs setup +
//! connect at startup, validates that every keyword action maps to a
//! registered plugin action (warn otherwise), and dispatches `execute`.
//!
//! Fix #3 (ADR-006): an unknown action is *skipped* at runtime with a
//! warning (the original raised and logged an error on every trigger
//! fire).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use obws::requests::scene_items::SetEnabled;
use obws::requests::scenes::SceneId;
use obws::Client;
use serde_yaml::Value;
use tracing::{error, info, warn};

use crate::config::Config;

const RECONNECT_BACKOFF_S: [f64; 5] = [1.0, 2.0, 5.0, 10.0, 30.0];

/// A plugin the keyword engine can dispatch actions to (spec section 7).
/// `+ Sync`: plugins are shared between tasks through
/// `Arc<dyn Plugin>` inside the manager.
pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;
    /// Apply the plugin's config section (absent keys keep defaults).
    fn setup(&mut self, cfg: &Value);
    /// Start the background connect/reconnect loop (returns promptly).
    fn connect(&self);
    fn connected(&self) -> bool;
    fn actions(&self) -> Vec<String>;
    /// Run one action. Expected failures (unknown scene/source names,
    /// not connected) are logged, never raised (spec section 7.1).
    fn execute(
        &self,
        action: &str,
        args: Option<&Value>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    fn shutdown(&self);
}

/// Plugin connection settings (set once in `setup`).
#[derive(Clone)]
struct ObsConfig {
    host: String,
    port: u16,
    password: String,
}

/// Shared mutable state of the OBS plugin (the connect/reconnect loop and
/// the action dispatch run on different tasks).
struct ObsState {
    client: Mutex<Option<Client>>,
    config: Mutex<ObsConfig>,
    stop: tokio::sync::Notify,
    stopped: AtomicBool,
}

/// OBS actions over obs-websocket 5.x.
pub struct ObsPlugin {
    state: Arc<ObsState>,
}

impl ObsPlugin {
    pub fn new() -> Self {
        Self {
            state: Arc::new(ObsState {
                client: Mutex::new(None),
                config: Mutex::new(ObsConfig {
                    host: "127.0.0.1".into(),
                    port: 4455,
                    password: String::new(),
                }),
                stop: tokio::sync::Notify::new(),
                stopped: AtomicBool::new(false),
            }),
        }
    }
}

impl Default for ObsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ObsPlugin {
    fn name(&self) -> &'static str {
        "obs"
    }

    fn setup(&mut self, cfg: &Value) {
        let mut config = self.state.config.lock().unwrap();
        if let Some(v) = cfg.get("host").and_then(|v| v.as_str()) {
            config.host = v.to_string();
        }
        if let Some(v) = cfg.get("port").and_then(|v| v.as_i64()) {
            config.port = v as u16;
        }
        if let Some(v) = cfg.get("password").and_then(|v| v.as_str()) {
            config.password = v.to_string();
        }
    }

    fn connect(&self) {
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            connect_loop(&state).await;
        });
    }

    fn connected(&self) -> bool {
        self.state.client.lock().unwrap().is_some()
    }

    fn actions(&self) -> Vec<String> {
        vec![
            "change_scene".into(),
            "record_clip".into(),
            "toggle_source".into(),
        ]
    }

    fn execute(
        &self,
        action: &str,
        args: Option<&Value>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let state = Arc::clone(&self.state);
        let action = action.to_string();
        let args = args.cloned();
        Box::pin(async move {
            execute_action(&state, &action, args.as_ref()).await;
        })
    }

    fn shutdown(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.stop.notify_waiters();
        *self.state.client.lock().unwrap() = None;
        info!("OBS plugin shut down");
    }
}

/// Background connect/reconnect loop (OBS may not be running at startup).
async fn connect_loop(state: &ObsState) {
    let mut backoff = 0usize;
    loop {
        if state.stopped.load(Ordering::SeqCst) {
            break;
        }
        let config = state.config.lock().unwrap().clone();
        let password = if config.password.is_empty() {
            None
        } else {
            Some(config.password.as_str())
        };
        match Client::connect(&config.host, config.port, password).await {
            Ok(client) => {
                *state.client.lock().unwrap() = Some(client);
                backoff = 0;
                info!("OBS connected ({}:{})", config.host, config.port);
                // Stay connected; poll a cheap request every 5 s to detect
                // silent disconnects (any request fails once the socket
                // dies).
                loop {
                    tokio::select! {
                        _ = state.stop.notified() => {
                            *state.client.lock().unwrap() = None;
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                    // Take the client out so the poll can await without
                    // holding the lock; actions see "not connected" for
                    // the poll's duration only (milliseconds). The guard
                    // is scoped so it is dropped before the await.
                    let client = {
                        let mut guard = state.client.lock().unwrap();
                        match guard.take() {
                            Some(c) => c,
                            None => break,
                        }
                    };
                    let alive = client.general().version().await.is_ok();
                    *state.client.lock().unwrap() = Some(client);
                    if !alive {
                        *state.client.lock().unwrap() = None;
                        break; // socket died → reconnect with backoff
                    }
                }
            }
            Err(e) => {
                *state.client.lock().unwrap() = None;
                let delay = RECONNECT_BACKOFF_S[backoff.min(RECONNECT_BACKOFF_S.len() - 1)];
                warn!("OBS not reachable ({e}); retrying in {delay:.0}s");
                backoff += 1;
                tokio::select! {
                    _ = state.stop.notified() => return,
                    _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {}
                }
            }
        }
    }
}

/// Run one action (original `ObsPlugin.execute` + handlers).
async fn execute_action(state: &ObsState, action: &str, args: Option<&Value>) {
    // The guard is scoped so it is dropped before any await below.
    let client = {
        let mut guard = state.client.lock().unwrap();
        match guard.take() {
            Some(c) => c,
            None => {
                error!("OBS plugin: not connected, action {action:?} skipped");
                return;
            }
        }
    };

    let result: Result<(), String> = match action {
        "change_scene" => change_scene(&client, args).await,
        "record_clip" => record_clip(&client).await,
        "toggle_source" => toggle_source(&client, args).await,
        other => {
            error!("OBS plugin: unknown action {other:?}");
            Ok(())
        }
    };

    *state.client.lock().unwrap() = Some(client);
    if let Err(e) = result {
        error!("OBS action {action} failed: {e}");
    }
}

async fn change_scene(client: &Client, args: Option<&Value>) -> Result<(), String> {
    let scene = args
        .and_then(|a| a.get("scene"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "change_scene requires 'scene'".to_string())?;
    client
        .scenes()
        .set_current_program_scene(scene)
        .await
        .map_err(|e| e.to_string())?;
    info!("OBS scene changed to {scene}");
    Ok(())
}

async fn record_clip(client: &Client) -> Result<(), String> {
    // OBS has no clip-recording feature; saving the replay buffer is how
    // OBS turns the last N seconds into a clip file. The replay buffer
    // must be running (set in OBS output settings).
    client
        .replay_buffer()
        .save()
        .await
        .map_err(|e| e.to_string())?;
    info!("OBS clip saved from replay buffer");
    Ok(())
}

async fn toggle_source(client: &Client, args: Option<&Value>) -> Result<(), String> {
    let source = args
        .and_then(|a| a.get("source"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "toggle_source requires 'source'".to_string())?;
    let current = client
        .scenes()
        .current_program_scene()
        .await
        .map_err(|e| e.to_string())?;
    // The response's SceneId is a struct {name, uuid} (not the request
    // enum); logos only ever deals with scene names.
    let scene_name = current.id.name;
    let items = client
        .scene_items()
        .list(SceneId::Name(&scene_name))
        .await
        .map_err(|e| e.to_string())?;
    // obws's typed SceneItem does not carry sceneItemEnabled, so the
    // current state is fetched with a dedicated request (one extra
    // round-trip, same semantics as the original's dict lookup).
    let item = items
        .iter()
        .find(|i| i.source_name == source)
        .ok_or_else(|| format!("source '{source}' not found in scene '{scene_name}'"))?;
    let item_id = item.id;
    let enabled_now = client
        .scene_items()
        .enabled(SceneId::Name(&scene_name), item_id)
        .await
        .map_err(|e| e.to_string())?;
    let new_state = !enabled_now;
    client
        .scene_items()
        .set_enabled(SetEnabled {
            scene: SceneId::Name(&scene_name),
            item_id,
            enabled: new_state,
        })
        .await
        .map_err(|e| e.to_string())?;
    info!(
        "OBS source {source} {}",
        if new_state { "shown" } else { "hidden" }
    );
    Ok(())
}

/// Owns the lifecycle and dispatch of all loaded plugins.
pub struct PluginManager {
    plugins: HashMap<String, Arc<dyn Plugin>>,
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginManager {
    pub fn new() -> Self {
        Self {
            plugins: HashMap::new(),
        }
    }

    /// All `plugin.action` strings the plugins provide.
    pub fn registered_actions(&self) -> Vec<String> {
        let mut actions = Vec::new();
        for (name, plugin) in &self.plugins {
            for action in plugin.actions() {
                actions.push(format!("{name}.{action}"));
            }
        }
        actions
    }

    pub fn start(&mut self, config: &Config) {
        for (name, plugin_cfg) in &config.plugins {
            let enabled = plugin_cfg
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !enabled {
                continue;
            }
            // name in config -> plugin class; only `obs` is known to the
            // app (spec section 7).
            if name != "obs" {
                warn!("Unknown plugin {name:?} in config, skipping");
                continue;
            }
            let mut plugin = ObsPlugin::new();
            plugin.setup(plugin_cfg);
            plugin.connect();
            info!(
                "Plugin {name:?} loaded ({} action(s))",
                plugin.actions().len()
            );
            self.plugins.insert(name.clone(), Arc::new(plugin));
        }
        self.validate_keyword_actions(config);
    }

    fn validate_keyword_actions(&self, config: &Config) {
        let valid: std::collections::HashSet<String> =
            self.registered_actions().into_iter().collect();
        for trigger in &config.triggers {
            if !valid.contains(&trigger.action) {
                warn!(
                    "Trigger {:?} maps to unknown action {}; it will be skipped",
                    trigger.trigger, trigger.action
                );
            }
        }
    }

    pub fn stop(&mut self) {
        for (name, plugin) in self.plugins.drain() {
            plugin.shutdown();
            let _ = name;
        }
    }

    /// Clone the Arc of the named plugin (the manager's lock is held only
    /// for the clone, so the caller can await `execute` without holding it).
    pub fn get(&self, name: &str) -> Option<Arc<dyn Plugin>> {
        self.plugins.get(name).cloned()
    }

    /// `name -> connected` map for the /health payload.
    pub fn connected_map(&self) -> HashMap<String, bool> {
        self.plugins
            .iter()
            .map(|(name, plugin)| (name.clone(), plugin.connected()))
            .collect()
    }
}
