# Research: obsws-python → Rust replacement

Topic: which Rust crate replaces `obsws-python` (obs-websocket 5.x client)
for the OBS plugin.

## Candidates (crates.io, checked 2026-11-23)

| Crate | Version | Notes |
|---|---|---|
| `obws` | 0.15.0 | "The obws (obvious) remote control library for OBS". MIT, tokio-based, rust-version 1.89. Typed requests/responses for the obs-websocket v5 protocol. |
| `obsr` | 0.1.0 | "An async obs-websocket 5.x client, built on Tokio". Very early (0.1.0), unknown maintenance. |
| `obs-ws` | 0.1.0 | "Optimised OBS WebSocket client implementation". Early. |

## Decision: `obws` 0.15.0

Source inspected: `~/.cargo/registry/src/index.crates.io-*/obws-0.15.0/src/`
(primary source: the crate's own code + README).

API coverage for the three logos actions:

- `Client::connect(host, port, password: Option<&str>)` — authentication
  handshake (Identify op 1 with password, per the obs-websocket v5 protocol).
- `client.general().version()` — `GetVersion`, used by the Python plugin as
  the cheap liveness poll.
- `client.scenes().current_program_scene()` →
  `responses::CurrentProgramScene { id: SceneId }` — `GetCurrentProgramScene`.
- `client.scenes().set_current_program_scene(scene)` —
  `SetCurrentProgramScene`.
- `client.replay_buffer().save()` — `SaveReplayBuffer`.
- `client.scene_items().list(scene)` → `Vec<responses::SceneItem>` with
  `id`, `source_name`, `sceneItemEnabled` — `GetSceneItemList`.
- `client.scene_items().set_enabled(SetEnabled { scene, id, enabled })` —
  `SetSceneItemEnabled`.

Semantic traps found:

1. `SceneId` is an enum (name or UUID); logos only uses scene names, so
   `SceneId::Name(...)` / string conversion applies.
2. The client returns `Err` when `requestStatus.result` is not true —
   matches the Python plugin's `_check_response` behavior (raise on failed
   request), so the plugin's "log and return" wrapping stays equivalent.
3. `obws` uses `tokio-websockets` internally; connection drops surface as
   `Err` on the next request — the Python plugin's "poll GetVersion every 5 s
   to detect silent disconnects" pattern carries over unchanged.

Consequence: no hand-rolled protocol client needed; `obws` covers all five
request types the Python plugin uses.