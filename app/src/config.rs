//! Port of `core/config.py` — configuration loading and validation.
//!
//! The single source of runtime behavior is `config/logos_config.yaml`.
//! Missing file or invalid values fail fast at startup with readable
//! messages (spec section 8).
//!
//! Error messages match the Python original byte-for-byte for every
//! input the original handles without crashing (ADR-003). Where the
//! original crashes with a TypeError on pathological input (a string
//! compared to a number, `"." in 5`), this port answers with a
//! ConfigError instead — a deliberate improvement, listed in the port
//! report.

use serde_yaml::{Mapping, Value};

pub const VALID_CHUNK_SIZES_MS: [u32; 5] = [80, 160, 320, 560, 1120];
pub const VALID_LANGUAGES: [&str; 2] = ["en", "it"];

/// Raised when the config file is missing or contains invalid values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// One keyword trigger from `keywords.triggers`.
#[derive(Debug, Clone)]
pub struct TriggerConfig {
    pub trigger: String,
    pub action: String,
    /// Extra action arguments (`args:` in YAML); None when not given.
    pub args: Option<Value>,
}

/// Parsed and validated configuration (spec section 8).
#[derive(Debug, Clone)]
pub struct Config {
    // asr
    pub model_path: String,
    pub language: String,
    pub chunk_size_ms: u32,
    // audio
    pub device: String,
    pub sample_rate: u32,
    // overlay
    pub host: String,
    pub port: u16,
    pub window_size: usize,
    pub font_family: String,
    pub font_size_px: u32,
    pub color: String,
    pub highlight_color: String,
    pub dim_step: f64,
    pub hide_after_seconds: f64,
    pub show_keyword_triggers: bool,
    // keywords
    pub cooldown_seconds: f64,
    /// Max per-word Levenshtein distance for fuzzy trigger matching
    /// (ADR-009); 0 = exact match only (original behavior).
    pub fuzzy_distance: u32,
    pub triggers: Vec<TriggerConfig>,
    // plugins: name -> raw mapping (only `obs` is known to the app)
    pub plugins: Vec<(String, Value)>,
}

/// Python-style plain formatting of a YAML value (f"{x}").
fn py_plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => py_number(n),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Null => "None".into(),
        Value::Sequence(items) => {
            let inner: Vec<String> = items.iter().map(py_plain).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Mapping(m) => {
            let inner: Vec<String> = m
                .iter()
                .map(|(k, val)| format!("{}: {}", py_plain(k), py_plain(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        // YAML tags are not produced by plain safe_load; unreachable in
        // practice, but keep the match exhaustive.
        other => format!("{other:?}"),
    }
}

/// Python-style repr of a YAML value (f"{x!r}"): strings quoted.
/// `pub(crate)` so `server.rs` can format trigger args like Python's
/// `f" {trigger['args']}"`.
pub(crate) fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{s}'"),
        other => py_plain(other),
    }
}

/// Python number formatting: ints as-is, floats keep a ".0" fraction when
/// integral (Python's repr(2.0) == "2.0").
fn py_number(n: &serde_yaml::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    if let Some(f) = n.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
            return format!("{f}.0");
        }
        return format!("{f}");
    }
    "None".into()
}

/// Return `mapping[key]` or a ConfigError naming the section.
fn require<'a>(mapping: &'a Value, key: &str, section: &str) -> Result<&'a Value, ConfigError> {
    match mapping.get(key) {
        Some(v) => Ok(v),
        None => Err(ConfigError(format!(
            "Missing required key '{section}.{key}'."
        ))),
    }
}

/// A YAML value used as a Python int. (Python bools are ints; we do not
/// reproduce that quirk — bools are rejected where ints are expected.)
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// A YAML value used as a Python int-or-float number.
fn as_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn validate_asr(config: &Value, data_dir: &std::path::Path) -> Result<(), ConfigError> {
    let section = require(config, "asr", "root")?;
    let model_raw = require(section, "model_path", "asr")?;
    let model_path = match model_raw {
        Value::String(s) => s.clone(),
        other => py_plain(other),
    };
    // Relative model paths resolve against the XDG data directory
    // (`~/.local/share/logos` by default); absolute paths are used as-is.
    let path = std::path::Path::new(&model_path);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        data_dir.join(path)
    };
    if !resolved.exists() {
        return Err(ConfigError(format!(
            "asr.model_path does not exist: {model_path}. Download the model into models/ first."
        )));
    }
    let language = require(section, "language", "asr")?;
    let lang_str = match language {
        Value::String(s) => s.clone(),
        other => {
            return Err(ConfigError(format!(
                "asr.language must be one of ('en', 'it'), got '{}'.",
                py_plain(other)
            )))
        }
    };
    if !VALID_LANGUAGES.contains(&lang_str.as_str()) {
        return Err(ConfigError(format!(
            "asr.language must be one of ('en', 'it'), got '{lang_str}'."
        )));
    }
    let chunk_raw = require(section, "chunk_size_ms", "asr")?;
    let chunk = match as_int(chunk_raw) {
        Some(i) => i,
        None => {
            return Err(ConfigError(format!(
                "asr.chunk_size_ms must be one of (80, 160, 320, 560, 1120), got {}.",
                py_plain(chunk_raw)
            )))
        }
    };
    if !VALID_CHUNK_SIZES_MS.contains(&(chunk as u32)) {
        return Err(ConfigError(format!(
            "asr.chunk_size_ms must be one of (80, 160, 320, 560, 1120), got {chunk}."
        )));
    }
    Ok(())
}

fn validate_audio(config: &Value) -> Result<(), ConfigError> {
    let section = require(config, "audio", "root")?;
    let rate_raw = require(section, "sample_rate", "audio")?;
    let rate = match as_int(rate_raw) {
        Some(i) => i,
        None => {
            return Err(ConfigError(format!(
                "audio.sample_rate must be 16000 (model input rate), got {}.",
                py_plain(rate_raw)
            )))
        }
    };
    if rate != 16000 {
        return Err(ConfigError(format!(
            "audio.sample_rate must be 16000 (model input rate), got {rate}."
        )));
    }
    Ok(())
}

fn validate_overlay(config: &Value) -> Result<(), ConfigError> {
    let section = require(config, "overlay", "root")?;
    let port_raw = require(section, "port", "overlay")?;
    let port = match as_int(port_raw) {
        Some(i) => i,
        None => {
            return Err(ConfigError(format!(
                "overlay.port must be 1-65535, got {}.",
                py_plain(port_raw)
            )))
        }
    };
    if !(1..=65535).contains(&port) {
        return Err(ConfigError(format!(
            "overlay.port must be 1-65535, got {port}."
        )));
    }
    let window_raw = require(section, "window_size", "overlay")?;
    let window = match as_int(window_raw) {
        Some(i) => i,
        None => {
            return Err(ConfigError(format!(
                "overlay.window_size must be a positive int, got {}.",
                py_plain(window_raw)
            )))
        }
    };
    if window < 1 {
        return Err(ConfigError(format!(
            "overlay.window_size must be a positive int, got {window}."
        )));
    }
    let dim_raw = require(section, "dim_step", "overlay")?;
    let dim = match as_num(dim_raw) {
        Some(f) => f,
        None => {
            // The Python original raises a TypeError here (string compared
            // to a number); we answer with a ConfigError.
            return Err(ConfigError(format!(
                "overlay.dim_step must be in [0, 1], got {}.",
                py_repr(dim_raw)
            )));
        }
    };
    if !(0.0..=1.0).contains(&dim) {
        return Err(ConfigError(format!(
            "overlay.dim_step must be in [0, 1], got {dim}."
        )));
    }
    // `section.get("hide_after_seconds", 0)`: absent means 0 (valid).
    let hide = match section.get("hide_after_seconds") {
        Some(v) => match as_num(v) {
            Some(f) => f,
            None => {
                return Err(ConfigError(format!(
                    "overlay.hide_after_seconds must be a non-negative number, got {}.",
                    py_repr(v)
                )))
            }
        },
        None => 0.0,
    };
    if hide < 0.0 {
        return Err(ConfigError(format!(
            "overlay.hide_after_seconds must be a non-negative number, got {hide}."
        )));
    }
    Ok(())
}

fn validate_keywords(config: &Value) -> Result<(), ConfigError> {
    let section = require(config, "keywords", "root")?;
    let cooldown_raw = require(section, "cooldown_seconds", "keywords")?;
    let cooldown = match as_num(cooldown_raw) {
        Some(f) => f,
        None => {
            return Err(ConfigError(format!(
                "keywords.cooldown_seconds must be a non-negative number, got {}.",
                py_plain(cooldown_raw)
            )))
        }
    };
    if cooldown < 0.0 {
        return Err(ConfigError(format!(
            "keywords.cooldown_seconds must be a non-negative number, got {cooldown}."
        )));
    }
    // Optional (ADR-009): max per-word Levenshtein distance for fuzzy
    // trigger matching; absent = 0 = exact match only (original behavior).
    if let Some(fd_raw) = section.get("fuzzy_distance") {
        let fd = match as_int(fd_raw) {
            Some(i) if i >= 0 => i,
            _ => {
                return Err(ConfigError(format!(
                    "keywords.fuzzy_distance must be a non-negative integer, got {}.",
                    py_plain(fd_raw)
                )))
            }
        };
        let _ = fd;
    }
    let triggers = require(section, "triggers", "keywords")?;
    let list = match triggers.as_sequence() {
        Some(l) => l,
        None => return Err(ConfigError("keywords.triggers must be a list.".into())),
    };
    for (i, trigger) in list.iter().enumerate() {
        let mapping = match trigger.as_mapping() {
            Some(m) => m,
            None => {
                return Err(ConfigError(format!(
                    "keywords.triggers[{i}] must be a mapping."
                )))
            }
        };
        let name_ok = matches!(mapping.get("trigger"), Some(Value::String(s)) if !s.is_empty());
        if !name_ok {
            return Err(ConfigError(format!(
                "keywords.triggers[{i}].trigger must be a non-empty string."
            )));
        }
        let action = match mapping.get("action") {
            Some(v) => v,
            None => {
                return Err(ConfigError(format!(
                    "keywords.triggers[{i}].action must be 'plugin.action', got None."
                )))
            }
        };
        let action_ok = matches!(action, Value::String(s) if !s.is_empty() && s.contains('.'));
        if !action_ok {
            return Err(ConfigError(format!(
                "keywords.triggers[{i}].action must be 'plugin.action', got {}.",
                py_repr(action)
            )));
        }
    }
    Ok(())
}

fn validate_plugins(config: &Value) -> Result<(), ConfigError> {
    // `config.get("plugins", {})`: absent means an empty mapping (valid).
    let plugins = match config.get("plugins") {
        Some(p) => p,
        None => return Ok(()),
    };
    let mapping = match plugins.as_mapping() {
        Some(m) => m,
        None => return Err(ConfigError("plugins must be a mapping.".into())),
    };
    for (name, plugin_cfg) in mapping.iter() {
        let name_str = match name {
            Value::String(s) => s.clone(),
            other => py_plain(other),
        };
        if !plugin_cfg.as_mapping().is_some() {
            return Err(ConfigError(format!(
                "plugins.{name_str} must be a mapping."
            )));
        }
        if let Some(enabled) = plugin_cfg.get("enabled") {
            if !matches!(enabled, Value::Bool(_)) {
                return Err(ConfigError(format!(
                    "plugins.{name_str}.enabled must be a boolean."
                )));
            }
        }
    }
    Ok(())
}

fn str_of(mapping: &Mapping, key: &str) -> Option<String> {
    mapping
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Parse a validated YAML document into the typed `Config`.
fn parse_validated(config: &Value) -> Result<Config, ConfigError> {
    let asr = require(config, "asr", "root")?;
    let audio = require(config, "audio", "root")?;
    let overlay = require(config, "overlay", "root")?;
    let keywords = require(config, "keywords", "root")?;

    let model_path = str_of(asr.as_mapping().unwrap(), "model_path")
        .unwrap_or_else(|| py_plain(asr.get("model_path").unwrap_or(&Value::Null)));
    let language = str_of(asr.as_mapping().unwrap(), "language")
        .unwrap_or_else(|| py_plain(asr.get("language").unwrap_or(&Value::Null)));
    let chunk_size_ms =
        as_int(asr.get("chunk_size_ms").unwrap_or(&Value::Null)).unwrap_or(0) as u32;

    let device = str_of(audio.as_mapping().unwrap(), "device").unwrap_or_else(|| "default".into());
    let sample_rate = as_int(audio.get("sample_rate").unwrap_or(&Value::Null)).unwrap_or(0) as u32;

    let host = str_of(overlay.as_mapping().unwrap(), "host").unwrap_or_else(|| "127.0.0.1".into());
    let port = as_int(overlay.get("port").unwrap_or(&Value::Null)).unwrap_or(0) as u16;
    let window_size =
        as_int(overlay.get("window_size").unwrap_or(&Value::Null)).unwrap_or(0) as usize;
    let font_family = str_of(overlay.as_mapping().unwrap(), "font_family")
        .unwrap_or_else(|| "Inter, sans-serif".into());
    let font_size_px =
        as_int(overlay.get("font_size_px").unwrap_or(&Value::Null)).unwrap_or(42) as u32;
    let color = str_of(overlay.as_mapping().unwrap(), "color").unwrap_or_else(|| "#ffffff".into());
    let highlight_color = str_of(overlay.as_mapping().unwrap(), "highlight_color")
        .unwrap_or_else(|| "#ffd93d".into());
    let dim_step = as_num(overlay.get("dim_step").unwrap_or(&Value::Null)).unwrap_or(0.25);
    let hide_after_seconds = match overlay.get("hide_after_seconds") {
        Some(v) => as_num(v).unwrap_or(0.0),
        None => 0.0,
    };
    let show_keyword_triggers = match overlay.get("show_keyword_triggers") {
        Some(Value::Bool(b)) => *b,
        _ => true,
    };

    let cooldown_seconds =
        as_num(keywords.get("cooldown_seconds").unwrap_or(&Value::Null)).unwrap_or(0.0);
    let fuzzy_distance =
        as_int(keywords.get("fuzzy_distance").unwrap_or(&Value::Null)).unwrap_or(0) as u32;
    let mut triggers = Vec::new();
    if let Some(triggers_list) = keywords.get("triggers").and_then(|v| v.as_sequence()) {
        for t in triggers_list {
            let m = match t.as_mapping() {
                Some(m) => m,
                None => continue,
            };
            let trigger = match str_of(m, "trigger") {
                Some(s) => s,
                None => continue,
            };
            let action = match str_of(m, "action") {
                Some(s) => s,
                None => continue,
            };
            let args = m.get("args").cloned();
            triggers.push(TriggerConfig {
                trigger,
                action,
                args,
            });
        }
    }

    let plugins = match config.get("plugins").and_then(|v| v.as_mapping()) {
        Some(m) => m
            .iter()
            .filter_map(|(k, v)| {
                let name = k.as_str()?.to_string();
                Some((name, v.clone()))
            })
            .collect(),
        None => Vec::new(),
    };

    Ok(Config {
        model_path,
        language,
        chunk_size_ms,
        device,
        sample_rate,
        host,
        port,
        window_size,
        font_family,
        font_size_px,
        color,
        highlight_color,
        dim_step,
        hide_after_seconds,
        show_keyword_triggers,
        cooldown_seconds,
        fuzzy_distance,
        triggers,
        plugins,
    })
}

/// Written once on first run so the config file exists and is editable.
const DEFAULT_YAML: &str = r##"asr:
  model_path: models/nemotron-3.5-asr-streaming-0.6b.q8_0.gguf
  language: it
  chunk_size_ms: 160
audio:
  device: default
  sample_rate: 16000
overlay:
  host: 127.0.0.1
  port: 8765
  window_size: 5
  font_family: "Inter, sans-serif"
  font_size_px: 42
  color: "#ffffff"
  highlight_color: "#ffd93d"
  dim_step: 0.25
  hide_after_seconds: 2
  show_keyword_triggers: true
keywords:
  cooldown_seconds: 3
  fuzzy_distance: 2
  triggers: []
plugins:
  obs:
    enabled: false
    host: 127.0.0.1
    port: 4455
    password: ""
"##;

/// Load and validate the YAML config, failing fast on any problem.
///
/// `path` is the config file (XDG location by default, see `xdg.rs`);
/// `data_dir` is the XDG data directory that relative `model_path` values
/// resolve against.
pub fn load_config(
    path: &std::path::Path,
    data_dir: &std::path::Path,
) -> Result<Config, ConfigError> {
    if !path.exists() {
        // First run: write a default config so the file exists and is editable.
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, DEFAULT_YAML);
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| ConfigError(format!("Config file not readable: {}: {e}", path.display())))?;
    let config: Value = serde_yaml::from_str(&text)
        .map_err(|e| ConfigError(format!("{} is not valid YAML: {e}", path.display())))?;
    if !config.as_mapping().is_some() {
        return Err(ConfigError(format!(
            "{} must contain a YAML mapping at the top level.",
            path.display()
        )));
    }

    validate_asr(&config, data_dir)?;
    validate_audio(&config)?;
    validate_overlay(&config)?;
    validate_keywords(&config)?;
    validate_plugins(&config)?;

    tracing::info!("Config loaded from {}", path.display());
    parse_validated(&config)
}
