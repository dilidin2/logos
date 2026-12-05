# Glossary

Original (Python) → Rust name, so every unit calls the same thing the same
way.

| Domain term (Python)            | Meaning                                        | Rust name |
|---------------------------------|------------------------------------------------|-----------|
| `WordEvent`                     | one word: text, monotonic index, is_final     | `WordEvent` (struct) |
| `WordStream`                    | rolling window of words + finalization state   | `WordStream` (struct) |
| display window                  | most recent `window_size` words, oldest first  | `window` |
| finalized                       | word confirmed by an utterance `completed`     | `finalized` (set of indices) |
| `finalized_window_text`         | space-joined finalized words for matching      | `finalized_window_text()` |
| `Trigger`                       | keyword → action mapping from config           | `Trigger` (struct) |
| cooldown                        | per-trigger fire suppression window            | `last_fired` map |
| `AudioCapture`                  | mic capture → PCM16 frames queue               | `AudioCapture` |
| `ASREngine`                     | nemo-speech server owner + WS session          | `AsrEngine` |
| audio pump                      | forwards frames to the realtime socket         | `pump_audio` |
| word-stall watchdog             | kills a session when speech flows but no words | `word_stall_watchdog` |
| pipeline monitor                | periodic state log of every stage              | `pipeline_monitor` |
| `Core`                          | shared pipeline state + broadcast              | `App` |
| broadcast                       | push event to all overlay clients              | `broadcast()` |
| `PluginManager`                 | loads/dispatches plugins                       | `PluginManager` |
| `ObsPlugin`                     | obs-websocket v5 actions                       | `ObsPlugin` |
| `ConfigError`                   | fail-fast config validation error              | `ConfigError` |
| stale audio drain               | drop frames buffered while session was down    | `drain_stale_audio()` |