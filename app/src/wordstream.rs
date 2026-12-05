//! Port of `core/wordstream.py` — word events and sliding window state.
//!
//! A `WordStream` assigns a monotonic index to every word, keeps a rolling
//! display window of the most recent `window_size` words, and tracks which
//! words are finalized (spec section 4). Keyword matching uses finalized
//! words only, via `finalized_window_text`.
//!
//! Deliberate deviation from the original (ADR-006 #1): the finalized set
//! is pruned of indices that left the event history, so it cannot grow
//! unbounded over a long-running stream.

use std::collections::BTreeSet;

/// A single word in the stream.
///
/// Interim events (`is_final = false`) are emitted as tokens are produced;
/// a final event (`is_final = true`) reuses the same index and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordEvent {
    pub text: String,
    pub index: u64,
    pub is_final: bool,
}

/// Rolling window of words with monotonic indexing and finalization.
/// `+ Send + Sync`: the stream is shared between tasks through
/// `Arc<Mutex<WordStream>>`.
pub type WordCallback = Box<dyn Fn(&WordEvent) + Send + Sync>;

pub struct WordStream {
    window_size: usize,
    history_size: usize,
    events: Vec<WordEvent>,
    finalized: BTreeSet<u64>,
    next_index: u64,
    on_word: Option<WordCallback>,
    /// Every word ever added (interim and final), matching the original's
    /// `WordStream.total_words`.
    pub total_words: u64,
}

impl WordStream {
    pub fn new(window_size: usize, on_word: Option<WordCallback>) -> Self {
        Self::with_history(window_size, on_word, 64)
    }

    pub fn with_history(
        window_size: usize,
        on_word: Option<WordCallback>,
        history_size: usize,
    ) -> Self {
        Self {
            window_size,
            history_size: history_size.max(window_size),
            events: Vec::new(),
            finalized: BTreeSet::new(),
            next_index: 0,
            on_word,
            total_words: 0,
        }
    }

    /// The current display window, oldest first.
    pub fn window(&self) -> Vec<WordEvent> {
        let start = self.events.len().saturating_sub(self.window_size);
        self.events[start..].to_vec()
    }

    /// Space-joined text of the display window (oldest first).
    pub fn window_text(&self) -> String {
        let start = self.events.len().saturating_sub(self.window_size);
        self.events[start..]
            .iter()
            .map(|e| e.text.clone())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Space-joined text of the most recent finalized words, limited to
    /// `window_size` (the stable text used for keyword matching).
    pub fn finalized_window_text(&self) -> String {
        let finalized: Vec<&WordEvent> = self
            .events
            .iter()
            .filter(|e| self.finalized.contains(&e.index))
            .collect();
        let start = finalized.len().saturating_sub(self.window_size);
        finalized[start..]
            .iter()
            .map(|e| e.text.clone())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Set the word callback. Done once at startup, before any word is
    /// added (the original passes a bound method at construction; the
    /// Rust Core wires it after construction because the callback
    /// captures the Core itself).
    pub fn set_on_word(&mut self, cb: WordCallback) {
        self.on_word = Some(cb);
    }

    /// Register a new word and emit its (interim) event.
    pub fn add_word(&mut self, text: &str, is_final: bool) -> WordEvent {
        let event = WordEvent {
            text: text.to_string(),
            index: self.next_index,
            is_final,
        };
        self.next_index += 1;
        self.total_words += 1;
        self.events.push(event.clone());
        // Keep at most `history_size` events (oldest dropped).
        let excess = self.events.len().saturating_sub(self.history_size);
        if excess > 0 {
            self.events.drain(..excess);
        }
        if is_final {
            self.finalized.insert(event.index);
        }
        // Prune finalized indices that can no longer re-enter the event
        // history (fix #1: the original kept them forever).
        let floor = self.next_index.saturating_sub(self.history_size as u64);
        self.finalized.retain(|&i| i >= floor);
        if let Some(cb) = &self.on_word {
            cb(&event);
        }
        event
    }

    /// Mark a previously interim word as finalized and emit a final event.
    /// Works even if the word already slid out of the display window (it is
    /// then only tracked, not re-broadcast).
    pub fn mark_final(&mut self, index: u64) -> Option<WordEvent> {
        if self.finalized.contains(&index) {
            return None;
        }
        self.finalized.insert(index);
        let event = self.events.iter().find(|e| e.index == index)?;
        let final_event = WordEvent {
            text: event.text.clone(),
            index,
            is_final: true,
        };
        if let Some(cb) = &self.on_word {
            cb(&final_event);
        }
        Some(final_event)
    }
}
