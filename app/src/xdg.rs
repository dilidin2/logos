//! XDG Base Directory layout (software-standards skill, section 1):
//!
//! - config: `$XDG_CONFIG_HOME/logos` (default `~/.config/logos`)
//! - data (ASR model): `$XDG_DATA_HOME/logos` (default `~/.local/share/logos`)
//! - state (logs): `$XDG_STATE_HOME/logos` (default `~/.local/state/logos`)
//!
//! The `XDG_*_HOME` overrides are honored; the defaults fall back to
//! `$HOME`. A bare-binary install (no repo checkout) works out of the box:
//! every path the app touches lives under these directories.

use std::path::PathBuf;

fn home() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| panic!("HOME is not set; cannot resolve XDG paths"))
}

fn xdg_dir(env: &str, fallback: &str) -> PathBuf {
    match std::env::var(env) {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

/// Directory holding the logos config (default `~/.config/logos`).
pub fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("logos")
}

/// Directory holding logos data such as the ASR model
/// (default `~/.local/share/logos`).
pub fn data_dir() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join("logos")
}

/// Directory holding logos state such as logs
/// (default `~/.local/state/logos`).
pub fn state_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join("logos")
}

/// The default config file path: `<config_dir>/logos_config.yaml`.
pub fn config_path() -> PathBuf {
    config_dir().join("logos_config.yaml")
}

/// Example config embedded in the binary (from
/// `config/logos_config.yaml.example` in the repo).
pub const EXAMPLE_CONFIG: &str = include_str!("../../config/logos_config.yaml.example");

/// Ensure the default config file exists; when missing it is created from
/// the embedded example so a bare-binary install works without the repo.
/// Returns the config path.
pub fn ensure_default_config() -> PathBuf {
    let path = config_path();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(&path, EXAMPLE_CONFIG).is_ok() {
            tracing::info!(
                "Config created at {} (example values) — edit it",
                path.display()
            );
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_xdg_overrides() {
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/opencode/xdg-test/config");
        std::env::set_var("XDG_DATA_HOME", "/tmp/opencode/xdg-test/data");
        std::env::set_var("XDG_STATE_HOME", "/tmp/opencode/xdg-test/state");
        assert_eq!(
            config_dir(),
            PathBuf::from("/tmp/opencode/xdg-test/config/logos")
        );
        assert_eq!(
            data_dir(),
            PathBuf::from("/tmp/opencode/xdg-test/data/logos")
        );
        assert_eq!(
            state_dir(),
            PathBuf::from("/tmp/opencode/xdg-test/state/logos")
        );
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("XDG_DATA_HOME");
        std::env::remove_var("XDG_STATE_HOME");
    }
}
