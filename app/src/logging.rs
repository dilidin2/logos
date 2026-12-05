//! Terminal + rotating file logging (port of `main.py::_setup_logging`).
//!
//! Terminal sink: INFO level, `HH:MM:ss LEVEL message` (colored, matching
//! the original's loguru format). File sink: DEBUG level, size-rotated
//! (50 MB, keep 5 files) — the incident trail: after a "subtitles
//! stopped" event mid-live, the file log shows the pipeline state around
//! the moment things went quiet.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::Mutex;

use tracing::Event;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

/// Local wall-clock time (glibc handles DST); seconds resolution.
fn local_time_parts() -> (i32, u32, u32, u32, u32, u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let t: libc::time_t = now.as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    (
        1900 + tm.tm_year as i32,
        tm.tm_mon as u32 + 1,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

/// Local time as `YYYY-MM-DD HH:MM:SS` (the nemo-speech spawn header uses
/// this, matching the original's `time.strftime('%Y-%m-%d %H:%M:%S')`).
pub fn local_timestamp() -> String {
    let (y, mo, d, h, mi, s) = local_time_parts();
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn level_color(level: &tracing::Level) -> &'static str {
    match *level {
        tracing::Level::TRACE => "37",
        tracing::Level::DEBUG => "36",
        tracing::Level::INFO => "32",
        tracing::Level::WARN => "33",
        tracing::Level::ERROR => "31",
    }
}

/// Terminal format: `HH:MM:ss LEVEL message` (time green, level and
/// message colored by level — the original's loguru format).
struct TerminalFormat;

impl<S, N> FormatEvent<S, N> for TerminalFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        // Terminal sink is INFO level (original behavior); DEBUG and
        // TRACE lines go to the file only. Note: tracing's Level
        // ordering is inverted (ERROR < INFO), so "more verbose than
        // INFO" is `level > Level::INFO`.
        if *event.metadata().level() > tracing::Level::INFO {
            return Ok(());
        }
        let (_, _mo, _d, h, mi, s) = local_time_parts();
        let level = event.metadata().level();
        let color = level_color(level);
        let mut msg = String::new();
        let fields = Writer::new(&mut msg);
        ctx.field_format().format_fields(fields, event)?;
        writeln!(
            writer,
            "\x1b[32m{h:02}:{mi:02}:{s:02}\x1b[0m \x1b[{color}m{level:<7}\x1b[0m \x1b[{color}m{msg}\x1b[0m"
        )
    }
}

/// File format: `YYYY-MM-DD HH:mm:ss.SSS | LEVEL | file:line - message`
/// (the original uses `module:function:line`; Rust has no function name
/// in the metadata, so file:line is the closest equivalent).
struct FileFormat;

impl<S, N> FormatEvent<S, N> for FileFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let (y, mo, d, h, mi, s) = local_time_parts();
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_millis();
        let level = event.metadata().level();
        let file = event.metadata().file().unwrap_or("unknown");
        let line = event.metadata().line().unwrap_or(0);
        let mut msg = String::new();
        let fields = Writer::new(&mut msg);
        ctx.field_format().format_fields(fields, event)?;
        writeln!(
            writer,
            "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03} | {level:<8} | {file}:{line} - {msg}"
        )
    }
}

/// File writer that rotates by size, matching the original's loguru
/// `rotation="50 MB", retention=5`: when the current file would exceed
/// `max_bytes`, it is renamed `.1`, `.1` becomes `.2`, and so on; the
/// oldest (`.{keep}`) is dropped.
struct SizeRollingWriter {
    path: std::path::PathBuf,
    max_bytes: u64,
    keep: u32,
}

impl SizeRollingWriter {
    fn rotate(&self) {
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("logos.log");
        for i in (1..self.keep).rev() {
            let from = self.path.with_file_name(format!("{name}.{i}"));
            let to = self.path.with_file_name(format!("{name}.{}", i + 1));
            if from.exists() {
                let _ = fs::rename(&from, &to);
            }
        }
        let first = self.path.with_file_name(format!("{name}.1"));
        if self.path.exists() {
            let _ = fs::rename(&self.path, &first);
        }
    }
}

impl Write for SizeRollingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let size = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if size + buf.len() as u64 > self.max_bytes {
            self.rotate();
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The non-blocking file writer's guard: it flushes pending logs when
/// dropped, so it must live for the whole process (kept in a static).
static WORKER_GUARD: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> = Mutex::new(None);

/// Flush pending file log lines: taking the guard out of the static and
/// dropping it flushes the non-blocking writer. Call before
/// `std::process::exit`, which skips destructors.
pub fn flush() {
    let mut guard = WORKER_GUARD.lock().unwrap();
    *guard = None;
}

/// Configure the two sinks (terminal INFO + rotating file DEBUG).
/// `log_file` is `~/.local/state/logos/logos.log` by default.
pub fn init(log_file: &Path) {
    if let Some(parent) = log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let writer = SizeRollingWriter {
        path: log_file.to_path_buf(),
        max_bytes: 50 * 1024 * 1024,
        keep: 5,
    };
    let (non_blocking, guard) = tracing_appender::non_blocking(writer);
    *WORKER_GUARD.lock().unwrap() = Some(guard);

    let terminal = tracing_subscriber::fmt::Layer::new().event_format(TerminalFormat);
    let file = tracing_subscriber::fmt::Layer::new()
        .event_format(FileFormat)
        .with_writer(non_blocking);
    tracing_subscriber::registry()
        .with(terminal)
        .with(file)
        .init();
}
