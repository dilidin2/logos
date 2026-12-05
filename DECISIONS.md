# ADRs

## ADR-001: Standalone Rust project, no Python copy
Status: accepted (2026-11-23)
Context: the Python original already lives in `~/logos/`; copying it into the
port project would duplicate it.
Decision: `~/logos-rust/` is a standalone Cargo workspace; the app lives in
`app/` (binary name `logos`). The Python original stays only in `~/logos/`.
Consequences: the rust-anything repo-integrated layout (`<repo>/rust/`) is not
used; see ADR-008 for the verification approach.

## ADR-002: Full scope, ASR runtime stays external
Status: accepted (2026-11-23)
Context: the model (Nemotron 3.5 ASR 0.6B q8_0 GGUF) runs in the official
nemo-speech runtime; re-implementing inference is out of the question.
Decision: port every unit to Rust; the Rust app spawns the same nemo-speech
binary and speaks the same realtime WebSocket protocol as the Python app.
Consequences: `nemo-speech` install and `models/*.gguf` remain prerequisites.

## ADR-003: Equivalence bar
Status: accepted (2026-11-23)
Context: the overlay (OBS Browser Source) and `/health` are consumed by
existing tooling; behavior must not change observably.
Decision: WS event JSON and `/health` JSON are field-identical to the Python
app; exit codes identical (0 = clean shutdown, 1 = config error); log lines
keep the same meaning and format best-effort. File locations follow the XDG
Base Directory layout instead of the original's CWD-relative paths (ADR-006
#4): equivalence is at the interface level (routes, schema, messages), not
the filesystem level.
Consequences: JSON field names and order follow the Python app; log format is
not byte-contract; config/model/log live in XDG directories.

## ADR-004: Drop-in compatibility
Status: accepted (2026-11-23)
Context: OBS Browser Source points at `http://127.0.0.1:8765/`; a user may
download the bare binary without the repo.
Decision: same config file schema (`logos_config.yaml`, same keys), same
routes (`/`, `/overlay.css`, `/overlay.js`, `/health`, `/ws`), same default
port 8765, same overlay page — but the overlay assets are embedded in the
binary (self-contained), and file locations follow XDG (ADR-006 #4).
Consequences: switching is running the Rust binary instead of `main.py` and
pointing the model into the XDG data directory; OBS keeps working unchanged.

## ADR-005: Crates
Status: accepted (2026-11-23)
Context: dependency mapping from `rust-anything analyze --whole-app`.
Decision: `tokio` (async runtime), `axum` (HTTP+WS server, replaces
FastAPI/uvicorn), `cpal` (audio capture; PortAudio underneath, same as
sounddevice), `tokio-tungstenite` (WS client to nemo-speech), `serde_yaml`
(config), `tracing` + `tracing-appender` (terminal + rotating file log,
replaces loguru), `obws` 0.15.0 for the OBS plugin (typed obs-websocket v5
client; research in `research/obsws-python.md`).
Consequences: the `fastapi fit: none` verdict from analyze is a false alarm
(axum covers it); `huggingface-hub` and `soundfile` are install/test-only deps
of the Python app and have no Rust counterpart.

## ADR-006: Bug fixes in the port + XDG layout
Status: accepted (2026-11-23)
Context: four issues found while reading the original; plus the original's
CWD-relative paths make a bare-binary install impossible (no repo root to
anchor config, model and logs against).
Decision: fix in the Rust port:
1. `WordStream._finalized` grows unbounded → prune finalized indices that
   left the history window.
2. `/health` `words_total` counted interim words → report finalized count.
3. Triggers mapping to unknown plugin actions were warned about at startup
   but still fired and errored at runtime → actually skip them.
4. **XDG Base Directory layout** (software-standards skill, section 1):
   config in `$XDG_CONFIG_HOME/logos` (default `~/.config/logos/`), data
   (ASR model) in `$XDG_DATA_HOME/logos` (default `~/.local/share/logos/`),
   state (logs) in `$XDG_STATE_HOME/logos` (default `~/.local/state/logos/`);
   `XDG_*_HOME` overrides honored; `--config PATH` flag for an explicit
   config location; relative `model_path` values resolve against the XDG
   data directory; overlay assets embedded in the binary; a missing config
   file is created from the embedded example on first run.
Consequences: the Rust app differs from the Python original in ways 1-3;
way 4 changes file locations (interface unchanged) and makes the bare
binary self-contained.

## ADR-007: Checkpoints and cutover
Status: accepted (2026-11-23)
Context: long-running real-time app; a bad cutover mid-stream is disruptive.
Decision: stop for approval at 3 milestones (pure logic / I/O layer / E2E
verified). Before cutover the Rust app runs in parallel on port 8766 (second
config file) alongside the Python app on 8765, verified with OBS; then it
takes over 8765.
Consequences: two config files during the transition period.

## ADR-008: Verification without the front-door flow
Status: accepted (2026-11-23)
Context: rust-anything's whole-app flow (front door with fallback to the
original, wire/lift) assumes request/response apps; a realtime audio server
cannot hand a live mic stream back to the Python app. Additionally the
tool's unit model does not fit: `analyze --whole-app` groups `core/` as one
unit and finds 0 bridgeable exports (every class mixes async methods and
state), and `bridge core/ --force` marks every export as "stays in Python".
Decision: port directly into `app/`. Proof of equivalence:
- pure logic (config, wordstream, keywords): characterization harness — a
  Python script imports the original from `~/logos/` and records its outputs
  on generated + edge-case inputs (JSONL); Rust integration tests replay the
  same cases against the port and must match exactly (record→diff→gate
  spirit, scripted).
- E2E: a `--test-wav PATH` mode feeds a WAV through the audio pipeline
  (mirrors `scripts/phase3_e2e_test.py`); compare the Rust word stream against
  the Python app's word stream on the same WAV.
- live: parallel run on 8766 with OBS before cutover.
Consequences: no `app record`/`app replay`/`app lift` steps; `cargo test` +
the harnesses are the proof.

## ADR-009: Fuzzy trigger matching
Status: accepted (2026-11-24)
Context: trigger matching in the original (spec §5) is an exact
case-insensitive substring match. ASR mis-hearings break it: saying
"full camera" was transcribed as "ful camera" and the trigger did not
fire — the same would have happened in the Python original (verified:
`keywords.py` does `trigger in normalized`, no fuzzy).
Decision: new optional config key `keywords.fuzzy_distance` (integer,
default 0 = exact match = original behavior). When `d > 0`, a trigger also
fires when a consecutive run of window words is within per-word Levenshtein
distance `d` of the trigger words (word-boundary aware: "classe" never
matches "camera"). Production config sets `fuzzy_distance: 2`.
Consequences: documented divergence from the original (Rust-only feature);
the equivalence harness keeps exercising exact-match semantics (d=0).