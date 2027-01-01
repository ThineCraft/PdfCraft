//! Editing together: the app's side of a live room. The host (the web app) gives the app a
//! [`LiveLink`]; while it is set, edits, Undo and Redo go through the room instead of straight
//! to the document, and the screen shows who else is where and what they hold.
//!
//! Nothing here logs a name, typed text or a payload.

mod holds_view;
mod presence;
#[cfg(test)]
mod tests;

pub use holds_view::{HeldMark, HeldWhat, paint_marks};
pub use presence::{MAX_PRESENCE_BYTES, Presence, TYPING_INTERVAL_MS, TypingThrottle};

use pdfcraft_engine::{DocId, Edit, Session};

/// What a refused command says (D524).
pub const NOT_AVAILABLE: &str = "Not available while editing together.";

/// What Save says in a live file's window when a change of this person's cannot reach the room now.
pub const NOT_SAVED: &str = "Not saved yet: your changes have not reached ShareCraft.";

/// What Save says in a live file's window once the room is over.
pub const NO_LONGER_LIVE: &str = "This document is no longer live. Reopen it from DriveCraft, or use Save As to keep a copy.";

/// How the window of a live file saves, set by its host (the desktop): the room keeps the file, so
/// no save of the window writes it (D591). Save As writes a copy elsewhere and the window stays on
/// the live document.
pub enum LiveSave {
    /// In the room, which stores the document on its own. Save asks whether every change of this
    /// person's can reach the room now (`true`), and from then on the host shows when a stored
    /// version holds them.
    Room(Box<dyn Fn() -> bool>),
    /// The room is over: the window is read-only on its copy, and Save writes nothing.
    Ended,
    /// As [`Self::Ended`], and the close question's Save has kept this window's work in a copy
    /// elsewhere: nothing here is left unsaved.
    Kept,
}

/// Why the room did not take a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveRefusal {
    /// The command can't run while editing together.
    NotAvailable,
    /// Anything else, in words the person can read.
    Text(String),
}

impl LiveRefusal {
    /// What the person is told.
    pub fn text(&self) -> String {
        match self {
            Self::NotAvailable => NOT_AVAILABLE.to_owned(),
            Self::Text(text) => text.clone(),
        }
    }
}

/// Another person in the room, where they are.
#[derive(Clone, Debug, PartialEq)]
pub struct OtherPlace {
    pub name: String,
    pub initials: String,
    pub colour: egui::Color32,
    /// The page they look at (from 0), when they said.
    pub page: Option<usize>,
}

/// The app's link to the room, set by the host while the document is live.
pub trait LiveLink {
    /// Whether this person may make changes now.
    fn may_edit(&self) -> bool;
    /// Sends `edit` to document `id` through the room. The room's own copy is shown in
    /// `session` at once, or once the room has put it in order.
    fn submit(&self, session: &mut Session, id: DocId, edit: Edit) -> Result<(), LiveRefusal>;
    /// This person's own Undo (or Redo, with `redo`).
    fn history(&self, session: &mut Session, id: DocId, redo: bool) -> Result<(), LiveRefusal>;
    /// The others, where they are.
    fn others(&self) -> Vec<OtherPlace>;
    /// What others hold now.
    fn holds(&self) -> Vec<HeldMark>;
    /// Where this person is now, for the others; `None` says nothing.
    fn set_presence(&self, note: Option<String>);
    /// The room's document in the lent session, and a count that changes whenever the room
    /// replaced it (a new base): the screen shows that document and no other. `None` keeps the
    /// app's own views.
    fn document(&self) -> Option<(DocId, u64)> {
        None
    }
    /// A count that changes whenever the room changed the shown document: someone else's change,
    /// or this person's own put in its place. The screen draws its pages again when it moves.
    fn changes(&self) -> u64 {
        0
    }
    /// Whether this person changed something the room may never get, which only this window
    /// holds now: closing asks about it.
    fn unsaved(&self) -> bool {
        false
    }
}

/// Whether `edit` is typing that goes at most every [`TYPING_INTERVAL_MS`] (D515): a comment's
/// text or a text field's value. Its key says which comment or field.
pub(crate) fn typing_key(edit: &Edit) -> Option<String> {
    match edit {
        Edit::SetAnnotationContents { page, index, .. } => Some(format!("comment {page} {index}")),
        Edit::SetFieldValue { name, value: pdfcraft_engine::FieldValue::Text(_) } => Some(format!("field {name}")),
        _ => None,
    }
}

/// The edit typing waits to send, with its key.
#[derive(Default)]
pub(crate) struct WaitingTyping {
    pub(crate) throttle: TypingThrottle,
    pub(crate) waiting: Option<(String, DocId, Edit)>,
    pub(crate) key: Option<String>,
}

/// The milliseconds since the app first asked, for pacing typing.
fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<web_time::Instant> = std::sync::OnceLock::new();
    u64::try_from(START.get_or_init(web_time::Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl crate::PdfCraftApp {
    fn live_now(&self) -> u64 {
        self.live_now_override.unwrap_or_else(monotonic_ms)
    }

    /// Applies `edit` to document `id`: through the room while it is live, typing at most every
    /// [`TYPING_INTERVAL_MS`]; straight to the document otherwise.
    pub(crate) fn apply_routed(&mut self, id: DocId, edit: Edit) -> Result<(), pdfcraft_engine::EditError> {
        if self.live.is_none() {
            return self.session.apply(id, edit);
        }
        if let Some(key) = typing_key(&edit) {
            let now = self.live_now();
            if self.live_typing.key.as_deref() != Some(key.as_str()) {
                // Typing somewhere else: what waited for the last box goes first.
                self.send_waiting_typing();
                self.live_typing.throttle.reset();
                self.live_typing.key = Some(key.clone());
            }
            if !self.live_typing.throttle.typed(now) {
                self.live_typing.waiting = Some((key, id, edit));
                return Ok(());
            }
            self.live_typing.waiting = None;
        }
        self.send_live(id, edit)
    }

    fn send_live(&mut self, id: DocId, edit: Edit) -> Result<(), pdfcraft_engine::EditError> {
        let Some(link) = self.live.as_ref() else { return self.session.apply(id, edit) };
        link.submit(&mut self.session, id, edit).map_err(|refusal| {
            let text = refusal.text();
            self.live_refused = Some(text.clone());
            pdfcraft_engine::EditError::ReadOnly(text)
        })
    }

    /// Sends the typing that waited, now; a refusal is told.
    pub(crate) fn send_waiting_typing(&mut self) -> Option<DocId> {
        let (_, id, edit) = self.live_typing.waiting.take()?;
        if let Err(error) = self.send_live(id, edit) {
            let text = self.live_refused.take().unwrap_or_else(|| error.to_string());
            self.notify(text);
        }
        Some(id)
    }

    /// Undo or Redo of this person's own last action, through the room.
    pub(crate) fn live_history(&mut self, ctx: &egui::Context, i: usize, id: DocId, redo: bool) {
        self.send_waiting_typing();
        let Some(link) = self.live.as_ref() else { return };
        match link.history(&mut self.session, id, redo) {
            Ok(()) => {
                if let (Some(doc), Some(view)) = (self.session.get(id), self.views.get_mut(i)) {
                    view.document_changed(ctx, &doc.info);
                }
            }
            Err(refusal) => self.notify(refusal.text()),
        }
    }

    /// Each pass while live: typing whose time came goes, this person's place is told, and
    /// what others hold is handed to the pages.
    pub(crate) fn live_logic(&mut self, ctx: &egui::Context) {
        if self.live.is_none() {
            return;
        }
        // In a live file's own window nothing changes a document past the room, whatever path
        // (a script, a tool) tries to.
        if self.live_window {
            for view in &self.views {
                self.session.set_live_only(view.id, true);
            }
        }
        let now = self.live_now();
        if self.live_typing.waiting.is_some() {
            if self.live_typing.throttle.due(now) {
                if let Some(id) = self.send_waiting_typing()
                    && let (Some(doc), Some(view)) = (self.session.get(id), self.views.iter_mut().find(|v| v.id == id))
                {
                    view.document_changed(ctx, &doc.info);
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(TYPING_INTERVAL_MS));
            }
        }
        if let Some(shown) = self.live.as_ref().and_then(|link| link.document())
            && self.live_doc != Some(shown)
        {
            self.live_doc = Some(shown);
            self.show_live_document(shown.0);
        }
        // Someone else's change, or this person's own put in its place, changed the room's copy
        // outside the screen's own edit paths: the pages are drawn again from it.
        let changes = self.live.as_ref().map_or(0, |link| link.changes());
        if changes != self.live_changes {
            self.live_changes = changes;
            for view in &mut self.views {
                if let Some(doc) = self.session.get(view.id) {
                    view.document_changed(ctx, &doc.info);
                }
            }
            ctx.request_repaint();
        }
        let Some(link) = self.live.as_ref() else { return };
        let place = self.active.and_then(|i| self.views.get(i)).map(|view| Presence {
            page: view.current(),
            selected: None,
            tool: format!("{:?}", self.quick_tool).to_lowercase(),
        });
        let note = place.map(|place| place.encode());
        if note != self.live_presence {
            link.set_presence(note.clone());
            self.live_presence = note;
        }
        let marks = link.holds();
        for view in &mut self.views {
            if view.session.live_marks != marks {
                view.session.live_marks = marks.clone();
                ctx.request_repaint();
            }
        }
    }

    /// Shows the room's document `id`, alone: the room's document is the only one while live.
    fn show_live_document(&mut self, id: DocId) {
        let Some(doc) = self.session.get(id) else { return };
        let view = crate::DocView::new(id, &doc.info, self.view_defaults, self.highlight_fields);
        self.views.clear();
        self.views.push(view);
        self.active = Some(0);
        // A live file's window saves the room's document, and only that one.
        if self.live_window {
            self.host_doc = Some(id);
        }
    }

    /// The strip saying who else is here and what they hold.
    pub(crate) fn live_strip(&self, ctx: &egui::Context) {
        let Some(link) = self.live.as_ref() else { return };
        let others = link.others();
        let marks = self.active.and_then(|i| self.views.get(i)).map(|v| v.session.live_marks.clone()).unwrap_or_default();
        if others.is_empty() && marks.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("pdfcraft_live_people")).anchor(egui::Align2::LEFT_BOTTOM, [8.0, -40.0]).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| people_strip(ui, &others, &marks));
        });
    }
}

/// The strip that says who else is here and what they hold.
pub(crate) fn people_strip(ui: &mut egui::Ui, others: &[OtherPlace], marks: &[HeldMark]) {
    ui.horizontal_wrapped(|ui| {
        for other in others {
            let text = egui::RichText::new(&other.initials).color(egui::Color32::WHITE).background_color(other.colour).strong();
            let response = ui.label(text);
            let place = match other.page {
                Some(page) => format!("{} · page {}", other.name, page + 1),
                None => other.name.clone(),
            };
            response.on_hover_text(place);
        }
        for mark in marks {
            ui.label(egui::RichText::new(mark.holder_text()).color(mark.colour));
        }
    });
}
