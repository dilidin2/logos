# logos (Rust)

Realtime speech-to-text overlay + OBS action dispatcher. Rust port of the
Python app in `~/logos/` (reference-only since the 2026-11-24 cutover).
The binary is `logos`; the ASR engine (nemo-speech + GGUF model) runs as an
external child process (ADR-002).

## Run

```sh
cd ~/logos-rust
cargo build --release
./target/release/logos
```

Flags:

- `--config PATH` — use an explicit config file (missing = error, exit 1).
- `--test-wav PATH` — feed a 16-bit PCM WAV through the pipeline instead of
  the microphone, then shut down (harness mode).

Exit codes: `0` clean shutdown (SIGINT/SIGTERM), `1` config/startup error.

## File layout (XDG)

| What | Where |
|---|---|
| Config | `~/.config/logos/logos_config.yaml` (auto-created from the embedded example on first run) |
| ASR model | `~/.local/share/logos/models/nemotron-3.5-asr-streaming-0.6b.q8_0.gguf` |
| Logs | `~/.local/state/logos/logos.log` (50 MB x 5 rolling) + `nemo-speech.log` |

`XDG_CONFIG_HOME` / `XDG_DATA_HOME` / `XDG_STATE_HOME` are honored.
Relative `asr.model_path` values resolve against the data dir.

## Model

If `~/.local/share/logos/models/` is empty, download
`nemotron-3.5-asr-streaming-0.6b.q8_0.gguf` from Hugging Face
(`nvidia/nemotron-3.5-asr-streaming-0.6b`) into that directory. The
nemo-speech binary is expected on PATH or at
`~/.local/share/nemo-speech/bin/nemo-speech`.

## Configuration

Same schema as the Python original (see `config/logos_config.yaml` for the
example). One Rust-only extension (ADR-009):

- `keywords.fuzzy_distance` (int, default 0): max per-word Levenshtein
  distance accepted when matching triggers, so ASR mis-hearings like
  "ful camera" still fire "full camera". `0` = exact match (original
  behavior).

## Endpoints

`/` (overlay page), `/overlay.css`, `/overlay.js`, `/health` (JSON),
`/ws` (WebSocket word/trigger events) — same routes, JSON field names and
field order as the Python app (ADR-003).

## Tests

```sh
cd ~/logos-rust
cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
```

Unit tests + the characterization harness (72 recorded JSONL cases from the
Python original in `tests/reference/cases/`) + a logging smoke test.
`tests/wav_harness/` contains the WAV e2E harness used during verification.

## Docs

- `MAP.md` — unit states, checkpoints, verification results.
- `DECISIONS.md` — ADR-001..009.
- `GLOSSARY.md` — terminology.
- `research/` — obs-websocket protocol research.