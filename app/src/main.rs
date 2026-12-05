//! logos entry point: loads config, starts the core server.
//!
//! Flags:
//! - `--config PATH`   use this config file instead of the XDG default
//!   (`~/.config/logos/logos_config.yaml`, auto-created from the embedded
//!   example when missing).
//! - `--test-wav PATH` feed a 16-bit PCM WAV through the pipeline at
//!   real-time pace instead of the microphone (mirrors
//!   `scripts/phase3_e2e_test.py`); the app shuts down after the feed.
//!
//! Exit codes: 0 clean shutdown, 1 config/startup error (spec section 8).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use logos::config;
use logos::logging;
use logos::server::{self, Core};
use logos::xdg;
use tracing::{error, info};

struct Args {
    config_path: Option<PathBuf>,
    test_wav: Option<PathBuf>,
}

fn parse_args() -> Args {
    let mut args = Args {
        config_path: None,
        test_wav: None,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" => {
                args.config_path = Some(PathBuf::from(
                    iter.next().expect("--config requires a PATH argument"),
                ));
            }
            "--test-wav" => {
                args.test_wav = Some(PathBuf::from(
                    iter.next().expect("--test-wav requires a PATH argument"),
                ));
            }
            other => {
                eprintln!("Unknown argument: {other}");
                eprintln!("Usage: logos [--config PATH] [--test-wav PATH]");
                std::process::exit(1);
            }
        }
    }
    args
}

/// Feed a WAV into the audio queue at real-time pace (160 ms frames),
/// mirroring `scripts/phase3_e2e_test.py`.
async fn feed_wav(core: &Core, path: &std::path::Path) -> Result<(), String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let reader = hound::WavReader::new(file)
        .map_err(|e| format!("{} is not a readable WAV file: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.bits_per_sample != 16 {
        return Err(format!(
            "WAV must be 16-bit PCM, got {} bits",
            spec.bits_per_sample
        ));
    }
    let samples: Vec<i16> = reader
        .into_samples()
        .collect::<Result<Vec<i16>, _>>()
        .map_err(|e| format!("WAV read error: {e}"))?;
    let rate = spec.sample_rate as f64;
    let frame_samples = (rate * 0.16) as usize; // 2560 samples at 16 kHz
    let sender = core.audio.sender();
    info!(
        "Feeding {} ({} samples at {} Hz)",
        path.display(),
        samples.len(),
        spec.sample_rate
    );
    let mut offset = 0usize;
    while offset < samples.len() {
        let end = (offset + frame_samples).min(samples.len());
        let count = end - offset;
        let mut frame = Vec::with_capacity(count * 2);
        for s in &samples[offset..end] {
            frame.extend_from_slice(&s.to_le_bytes());
        }
        sender
            .send(frame)
            .map_err(|e| format!("audio queue closed: {e}"))?;
        offset = end;
        tokio::time::sleep(Duration::from_secs_f64(count as f64 / rate)).await;
    }
    Ok(())
}

fn main() {
    let args = parse_args();
    let state_dir = xdg::state_dir();
    let _ = std::fs::create_dir_all(&state_dir);
    logging::init(&state_dir.join("logos.log"));

    let config_path = match &args.config_path {
        Some(p) => p.clone(),
        None => xdg::ensure_default_config(),
    };
    let config = match config::load_config(&config_path, &xdg::data_dir()) {
        Ok(c) => c,
        Err(e) => {
            error!("Configuration error: {e}");
            logging::flush();
            std::process::exit(1);
        }
    };

    let core = Core::new(config, &state_dir);
    let test_wav = args.test_wav.clone();

    let runtime = tokio::runtime::Runtime::new().expect("failed to build the tokio runtime");
    let exit_code = runtime.block_on(async {
        let addr = format!("{}:{}", core.config.host, core.config.port);
        let listener = match tokio::net::TcpListener::bind(
            addr.parse::<std::net::SocketAddr>().unwrap(),
        )
        .await
        {
            Ok(l) => l,
            Err(e) => {
                error!("Cannot bind {addr}: {e}");
                return 1;
            }
        };
        let app = server::router(Arc::clone(&core));
        if let Err(e) = server::start_pipeline(Arc::clone(&core), test_wav.is_none()).await {
            error!("{e}");
            return 1;
        }

        let server_task = tokio::spawn({
            let listener = listener;
            async move { axum::serve(listener, app).await }
        });

        if let Some(wav) = test_wav {
            // WAV mode: feed the file, let endpointing finalize the
            // utterance, then shut down (mirrors phase3_e2e_test.py).
            if let Err(e) = feed_wav(&core, &wav).await {
                error!("WAV feed failed: {e}");
                server_task.abort();
                server::shutdown_pipeline(&core).await;
                return 1;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            info!("WAV feed complete; shutting down");
            server::shutdown_pipeline(&core).await;
            // axum::serve never terminates on its own (the Python
            // original sets server.should_exit = True); abort it.
            server_task.abort();
            return 0;
        }

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Interrupted (Ctrl-C), shutting down");
            }
            _ = server_task => {}
        }
        server::shutdown_pipeline(&core).await;
        0
    });
    logging::flush();
    std::process::exit(exit_code);
}
