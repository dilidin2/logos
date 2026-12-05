//! Port of `core/keywords.py` — keyword engine: trigger matching, cooldown,
//! dispatch.
//!
//! Watches the finalized rolling window text and fires configured triggers
//! (spec section 5). Matching is case-insensitive whole-phrase substring
//! over space-normalized text of finalized words only. Each trigger has an
//! independent cooldown. Dispatch is fire-and-forget: a failing plugin
//! action is logged, never raised.
//!
//! Divergence from the original (ADR-009): when `fuzzy_distance > 0`, a
//! trigger also fires on a consecutive run of window words whose per-word
//! Levenshtein distance from the trigger words is at most `fuzzy_distance`
//! — this accepts ASR mis-hearings like "ful camera" for "full camera".
//! `fuzzy_distance = 0` (default) keeps the original exact behavior.
//!
//! The matching core (`normalize`, `check`, `poll`) is pure and takes the
//! clock explicitly, so it is testable without a running event loop; the
//! async polling task is wired in `server.rs`.

use std::collections::HashMap;

use serde_yaml::Value;

/// One configured trigger, pre-normalized at construction.
#[derive(Debug, Clone)]
pub struct Trigger {
    /// Normalized trigger text (what is matched against the window).
    pub normalized: String,
    /// Trigger text exactly as written in the config (logs, badges).
    pub raw: String,
    /// Namespaced action, `<plugin>.<action>`.
    pub action: String,
    /// Action arguments from the config (absent when not given).
    pub args: Option<Value>,
}

/// A trigger that matched and passed its cooldown, ready to dispatch.
#[derive(Debug, Clone)]
pub struct FiredTrigger {
    pub raw: String,
    pub action: String,
    pub plugin: String,
    pub action_name: String,
    pub args: Option<Value>,
}

/// Matches configured triggers against the finalized word window.
pub struct KeywordEngine {
    triggers: Vec<Trigger>,
    cooldown_s: f64,
    pub show_triggers: bool,
    last_fired: HashMap<String, f64>,
    last_text: String,
    /// Max per-word Levenshtein distance for fuzzy matching (0 = exact).
    fuzzy_distance: u32,
}

/// `" ".join(text.split()).lower()` — collapse whitespace runs, lowercase.
pub fn normalize(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `trigger_phrase` occurs in `window`: an exact substring match
/// (the original behavior) or — when `distance > 0` — a consecutive run of
/// `window` words whose per-word Levenshtein distance from the trigger
/// words is at most `distance` (ADR-009).
fn matches(window: &str, trigger_phrase: &str, distance: u32) -> bool {
    if window.contains(trigger_phrase) {
        return true;
    }
    if distance == 0 {
        return false;
    }
    let trigger_words: Vec<&str> = trigger_phrase.split(' ').collect();
    let window_words: Vec<&str> = window.split(' ').collect();
    let n = trigger_words.len();
    window_words.windows(n).any(|run| {
        run.iter()
            .zip(&trigger_words)
            .all(|(w, t)| levenshtein(w, t) <= distance as usize)
    })
}

/// Levenshtein edit distance (insertions, deletions, substitutions).
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        cur.reserve(b.len());
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur.push(std::cmp::min(
                std::cmp::min(prev[j] + 1, cur[j - 1] + 1),
                prev[j - 1] + cost,
            ));
        }
        prev = cur;
    }
    prev[b.len()]
}

impl KeywordEngine {
    pub fn new(
        triggers: Vec<Trigger>,
        cooldown_s: f64,
        show_triggers: bool,
        fuzzy_distance: u32,
    ) -> Self {
        Self {
            triggers,
            cooldown_s,
            show_triggers,
            last_fired: HashMap::new(),
            last_text: String::new(),
            fuzzy_distance,
        }
    }

    /// One matching pass over `text` at monotonic time `now`.
    /// Returns the triggers that fired (cooldown applied, state updated).
    pub fn check(&mut self, text: &str, now: f64) -> Vec<FiredTrigger> {
        let normalized = normalize(text);
        if normalized.is_empty() {
            return Vec::new();
        }
        let mut fired = Vec::new();
        for trigger in &self.triggers {
            if !matches(&normalized, &trigger.normalized, self.fuzzy_distance) {
                continue;
            }
            let last = self
                .last_fired
                .get(&trigger.normalized)
                .copied()
                .unwrap_or(0.0);
            if now - last < self.cooldown_s {
                continue;
            }
            self.last_fired.insert(trigger.normalized.clone(), now);
            // `action.partition(".")`: first dot splits plugin from action.
            let (plugin, action_name) = trigger
                .action
                .split_once('.')
                .unwrap_or((trigger.action.as_str(), ""));
            fired.push(FiredTrigger {
                raw: trigger.raw.clone(),
                action: trigger.action.clone(),
                plugin: plugin.to_string(),
                action_name: action_name.to_string(),
                args: trigger.args.clone(),
            });
        }
        fired
    }

    /// Poll the word stream: match only when the finalized window text
    /// changed since the last poll (mirrors the original's loop).
    pub fn poll(&mut self, text: &str, now: f64) -> Vec<FiredTrigger> {
        if text == self.last_text {
            return Vec::new();
        }
        self.last_text = text.to_string();
        self.check(text, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_engine(fuzzy_distance: u32) -> KeywordEngine {
        let triggers = vec![Trigger {
            normalized: normalize("change scene"),
            raw: "change scene".into(),
            action: "obs.change_scene".into(),
            args: None,
        }];
        KeywordEngine::new(triggers, 3.0, true, fuzzy_distance)
    }

    #[test]
    fn normalize_collapses_whitespace_and_lowercases() {
        assert_eq!(normalize("  Hello   WORLD  "), "hello world");
        assert_eq!(normalize("tab\there\nand\nnewline"), "tab here and newline");
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("càffè"), "càffè");
    }

    #[test]
    fn fires_on_substring_match() {
        let mut engine = make_engine(0);
        let fired = engine.check("please Change   Scene now", 100.0);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].plugin, "obs");
        assert_eq!(fired[0].action_name, "change_scene");
    }

    #[test]
    fn levenshtein_distances() {
        assert_eq!(levenshtein("camera", "camera"), 0);
        assert_eq!(levenshtein("ful", "full"), 1); // dropped letter
        assert_eq!(levenshtein("fulll", "full"), 1); // doubled letter
        assert_eq!(levenshtein("clap", "clip"), 1); // vowel swap
        assert_eq!(levenshtein("camre", "camera"), 2); // transposed letters
        assert_eq!(levenshtein("", "a"), 1);
        assert_eq!(levenshtein("abc", ""), 3);
    }

    #[test]
    fn fuzzy_accepts_misheard_phrase() {
        let full_cam_engine = |d: u32| {
            let triggers = vec![Trigger {
                normalized: normalize("full camera"),
                raw: "full camera".into(),
                action: "obs.change_scene".into(),
                args: None,
            }];
            KeywordEngine::new(triggers, 3.0, true, d)
        };
        // "ful camera" is distance 1 from "full camera": fires at d=1 and d=2.
        for d in [1u32, 2] {
            let mut engine = full_cam_engine(d);
            assert_eq!(engine.check("ful camera", 100.0).len(), 1);
        }
        // At d=0 (original behavior) the same window does not fire.
        let mut engine = full_cam_engine(0);
        assert_eq!(engine.check("ful camera", 100.0).len(), 0);
    }

    #[test]
    fn fuzzy_respects_word_boundaries() {
        let cam_engine = |d: u32| {
            let triggers = vec![Trigger {
                normalized: normalize("camera"),
                raw: "camera".into(),
                action: "obs.toggle_source".into(),
                args: None,
            }];
            KeywordEngine::new(triggers, 3.0, true, d)
        };
        // "camre" is distance 2 from "camera": fires at d=2, not at d=1.
        let mut engine = cam_engine(1);
        assert_eq!(engine.check("la camre e spenta", 100.0).len(), 0);
        let mut engine = cam_engine(2);
        assert_eq!(engine.check("la camre e spenta", 100.0).len(), 1);
        // "classe" is distance 5 from "camera": never fires.
        let mut engine = cam_engine(2);
        assert_eq!(engine.check("questo e la classe", 100.0).len(), 0);
    }

    #[test]
    fn cooldown_suppresses_second_fire() {
        let triggers = vec![Trigger {
            normalized: normalize("clip"),
            raw: "clip".into(),
            action: "obs.record_clip".into(),
            args: None,
        }];
        let mut engine = KeywordEngine::new(triggers, 3.0, true, 0);
        assert_eq!(engine.check("save the clip", 100.0).len(), 1);
        assert_eq!(engine.check("save the clip again", 101.0).len(), 0);
        assert_eq!(engine.check("save the clip again", 103.5).len(), 1);
    }

    #[test]
    fn poll_only_matches_on_text_change() {
        let triggers = vec![Trigger {
            normalized: normalize("clip"),
            raw: "clip".into(),
            action: "obs.record_clip".into(),
            args: None,
        }];
        let mut engine = KeywordEngine::new(triggers, 0.0, true, 0);
        assert_eq!(engine.poll("clip", 100.0).len(), 1);
        // Same text again: no re-match even with zero cooldown.
        assert_eq!(engine.poll("clip", 101.0).len(), 0);
        assert_eq!(engine.poll("clip something", 102.0).len(), 1);
    }
}
