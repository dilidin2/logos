# logos-rust — Port map

Goal: standalone Rust port of `~/logos` (Python). The Python original stays in
`~/logos/` as reference and keeps working; nothing is duplicated here.

Binary: `target/release/logos` — drop-in replacement (same config file, same
routes, same port, same WS event schema, same exit codes).

## Units

| Unit       | Source                  | State | Notes |
|------------|-------------------------|-------|-------|
| config     | core/config.py          | done  | validation messages byte-identical (43 cases); XDG layout + embedded example (ADR-006 #4) |
| wordstream | core/wordstream.py      | done  | 8 recorded cases match; fix #1 (finalized pruning) applied |
| keywords   | core/keywords.py        | done  | 15 normalize + 6 matching cases match (Unicode traps included); ADR-009 fuzzy matching (`keywords.fuzzy_distance`, production = 2) |
| audio      | core/audio.py           | done  | cpal capture + stall watchdog (owner thread: cpal Stream is not Send) |
| asr        | core/asr.py             | done  | nemo-speech spawn + WS client + send/word-stall watchdogs; single-task session (select! over frames/events) |
| server     | core/server.py          | done  | axum: /, /overlay.css, /overlay.js, /health, /ws + monitors; fix #2 (finalized-only words_total) |
| obs        | plugins/obs_plugin/     | done  | obws 0.15.0 (obs-websocket v5); fix #3 (unknown action skipped) |
| main       | main.py                 | done  | logging setup, --config/--test-wav flags, exit codes 0/1 |
| overlay    | core/overlay/           | keep  | static HTML/CSS/JS assets, embedded in the binary |

## Open questions

- Where the bare-binary user downloads the GGUF model from (README note:
  Hugging Face `nvidia/nemotron-3.5-asr-streaming-0.6b`, file
  `nemotron-3.5-asr-streaming-0.6b.q8_0.gguf`, into
  `~/.local/share/logos/models/`).

## Out of scope

- nemo-speech model/runtime (external child process, unchanged).
- OBS itself.
- SPEC §10 non-goals: device selection UI, multi-mic, remote access,
  transcript persistence, plugin hot-reload.

## Verification results

- WAV harness (2026-11-23): JFK clip (11 s) fed through both apps on
  CPU (GPU occupied by the local LLM; `--device cpu` via PATH wrapper).
  35 word events recorded from each app via an external WS recorder —
  **identical** event-by-event (index, text, is_final). Transcript:
  "And so my fellow Americans ask not what your country can do for you".
  Harness: `tests/wav_harness/` (ws_recorder.py, run_python.py,
  compare_words.py, wav_test_config.yaml).
- Fuzzy triggers (ADR-009, 2026-11-24): `keywords.fuzzy_distance: 2` in
  production — "ful camera" (ASR mis-hearing of "full camera") now fires
  the trigger; per-word Levenshtein, word-boundary aware; d=0 keeps the
  original exact behavior (unit-tested).

## Checkpoints (stop + report, wait for go-ahead)

1. Pure logic (config, wordstream, keywords) + characterization cases. — **done, approved**
2. I/O layer (audio, asr, server, obs, main) builds + unit tests. — **done, reported 2026-11-23**
3. E2E verified (WAV harness vs original, live parallel run on 8766) → cutover. — **done, verified 2026-11-24**: Rust on 8765, Python stopped; model + config physically moved to XDG dirs; live trigger ("full camera" → OBS scene change) confirmed working