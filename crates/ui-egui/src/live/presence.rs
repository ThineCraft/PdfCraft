//! Where this person is, for the others, and how often typing goes.

use serde_json::json;

/// The largest presence note: `{page, selected, tool}` as JSON.
pub const MAX_PRESENCE_BYTES: usize = 1024;

/// The least time between two sends of the same typing (D515).
pub const TYPING_INTERVAL_MS: u64 = 500;

/// The longest text kept for the selection's or the tool's name in a note.
const MAX_NAME_CHARS: usize = 200;

/// Where this person is: the page shown, the comment or field selected, the tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presence {
    pub page: usize,
    pub selected: Option<String>,
    pub tool: String,
}

fn cut(text: &str) -> String {
    text.chars().take(MAX_NAME_CHARS).collect()
}

impl Presence {
    /// The note sent, at most [`MAX_PRESENCE_BYTES`]: long names are cut.
    pub fn encode(&self) -> String {
        let note = json!({ "page": self.page, "selected": self.selected.as_deref().map(cut), "tool": cut(&self.tool) }).to_string();
        if note.len() <= MAX_PRESENCE_BYTES {
            return note;
        }
        // Names of many-byte characters can still be too long: the page alone then.
        json!({ "page": self.page, "selected": null, "tool": "" }).to_string()
    }
}

/// Paces typing: the first keystroke goes at once, later ones at most every
/// [`TYPING_INTERVAL_MS`]; what waits goes once its time comes.
#[derive(Clone, Copy, Debug, Default)]
pub struct TypingThrottle {
    last_sent: Option<u64>,
    waiting: bool,
}

impl TypingThrottle {
    /// A keystroke at `now_ms`: whether it goes now. When it doesn't, it waits.
    pub fn typed(&mut self, now_ms: u64) -> bool {
        if self.last_sent.is_none_or(|sent| now_ms < sent || now_ms - sent >= TYPING_INTERVAL_MS) {
            self.last_sent = Some(now_ms);
            self.waiting = false;
            true
        } else {
            self.waiting = true;
            false
        }
    }

    /// Whether typing waits and its time has come at `now_ms`; it is then counted as sent.
    pub fn due(&mut self, now_ms: u64) -> bool {
        if self.waiting && self.last_sent.is_none_or(|sent| now_ms < sent || now_ms - sent >= TYPING_INTERVAL_MS) {
            self.last_sent = Some(now_ms);
            self.waiting = false;
            true
        } else {
            false
        }
    }

    /// Typing done: the next keystroke goes at once.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}
