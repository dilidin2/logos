//! logos — local realtime speech-to-text overlay and action dispatcher.
//! Rust port of ~/logos (Python reference). See MAP.md and DECISIONS.md.

pub mod asr;
pub mod audio;
pub mod config;
pub mod keywords;
pub mod logging;
pub mod plugins;
pub mod server;
pub mod wordstream;
pub mod xdg;
