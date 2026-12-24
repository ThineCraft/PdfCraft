//! PdfCraft in ShareCraft's live seat: the bases it opens, the checkpoints it writes, the notices
//! it words and the presence note it sends. The seat runs the live client; this says what is
//! particular to a PDF.
//!
//! Nothing here logs a name, typed text, a payload or file bytes.

use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, Event, LiveEditor, Mode, Stamp, Step};
use live_seat::{Agreed, BaseKind, Checkpoint, LiveEditorMsg, LiveSeat, Refused, SeatAdapter};
use pdfcraft_engine::{Edit, Session};
use protocol::live::{LivePerson, ParticipantNo};
use serde_json::{Value as Json, json};

use crate::calc::{Person, should_recalculate};
use crate::checkpoint::{fingerprint, write_checkpoint};
use crate::editor::{PdfLiveEditor, Prepared, Snapshot, Undo};
use crate::entry::FORMAT;

/// The largest presence note sent: `{page, selected, tool}` as JSON.
pub const MAX_PRESENCE_BYTES: usize = 1024;

/// The name the room's file is opened under; the page shows the document's own name.
const FILE_NAME: &str = "document.pdf";

/// Why a change with large media was not sent: the room's media upload is not there yet.
pub const MEDIA_NOT_YET: &str = "Pictures and files can't be added while editing together yet.";
/// Undo found nothing of this person's to take back.
pub const NOTHING_TO_UNDO: &str = "There's nothing of yours to undo.";
/// Undo found that someone else changed or holds what the action touched.
pub const UNDO_REFUSED: &str = "Someone else has changed this since, so it can't be undone.";

/// PdfCraft's side of the live seat.
pub struct PdfSeatAdapter {
    document: String,
    presence: Option<String>,
    people: Vec<LivePerson>,
    placed: Option<u32>,
    recalculate: bool,
}

impl PdfSeatAdapter {
    /// The adapter for the room's document `document` (its id, which names its comments).
    pub fn new(document: &str) -> Self {
        Self { document: document.to_owned(), presence: None, people: Vec::new(), placed: None, recalculate: false }
    }

    /// The room's document, from the page's start message: it names the comments made here.
    pub fn set_document(&mut self, document: &str) {
        document.clone_into(&mut self.document);
    }

    /// The participant number the editor makes its identities under, once the room gave one.
    pub fn placed(&self) -> Option<u32> {
        self.placed
    }

    /// Where this person is now, as the note sent to the others; `None` sends nothing.
    pub fn set_presence(&mut self, note: Option<String>) {
        self.presence = note;
    }

    /// Whether this person should run the form's calculations now (once per ask).
    pub fn take_recalculate(&mut self) -> bool {
        std::mem::take(&mut self.recalculate)
    }

    fn snapshot_of(state: Agreed<'_, PdfLiveEditor>) -> Snapshot {
        match state {
            Agreed::Editor(editor) => editor.snapshot(),
            Agreed::Saved(saved) => saved.clone(),
        }
    }
}

/// A one-page blank PDF: what a room with no file yet shows until its base comes.
fn blank() -> Result<Arc<Vec<u8>>, String> {
    Session::new().with_clock(|| 0).create_blank(612.0, 792.0, 1).map_err(|e| e.to_string())
}

impl SeatAdapter for PdfSeatAdapter {
    type Editor = PdfLiveEditor;
    type Session = Session;

    fn prefix(&self) -> &'static str {
        "pdfcraft"
    }

    fn format(&self) -> &'static str {
        FORMAT
    }

    fn load_base(&mut self, base: BaseKind<'_>) -> Result<PdfLiveEditor, String> {
        // A new editor makes its identities under the number the room gives it next.
        self.placed = None;
        let editor = match base {
            BaseKind::Empty => PdfLiveEditor::open(Session::new(), FILE_NAME, blank()?, &self.document),
            BaseKind::File { bytes } => PdfLiveEditor::open(Session::new(), FILE_NAME, Arc::new(bytes.to_vec()), &self.document),
            BaseKind::Checkpoint { bytes, session_data, .. } => {
                PdfLiveEditor::open_checkpoint(Session::new(), FILE_NAME, Arc::new(bytes.to_vec()), session_data, &self.document)
            }
        };
        editor.map_err(|e| e.to_string())
    }

    fn checkpoint(&self, state: Agreed<'_, PdfLiveEditor>, at: Seq) -> Result<Checkpoint, String> {
        let snapshot = Self::snapshot_of(state);
        let stamp = Stamp { at_ms: snapshot.log_ms, seed: 0 };
        let out = write_checkpoint(&snapshot, at, stamp, false).map_err(|e| e.to_string())?;
        Ok(Checkpoint {
            bytes: out.bytes,
            session_data: out.session_data,
            sha256: out.sha256,
            session_sha256: out.session_sha256,
            entered: fingerprint(&snapshot),
        })
    }

    fn entered(&self, state: Agreed<'_, PdfLiveEditor>, _at: Seq) -> Option<[u8; 32]> {
        Some(fingerprint(&Self::snapshot_of(state)))
    }

    fn placed(&mut self, editor: &mut PdfLiveEditor, participant: u32) {
        if self.placed != Some(participant) {
            editor.set_participant(ParticipantNo(participant));
            self.placed = Some(participant);
        }
    }

    fn presence(&self, _editor: &PdfLiveEditor) -> Option<String> {
        self.presence.clone().filter(|note| note.len() <= MAX_PRESENCE_BYTES)
    }

    fn after(&mut self, editor: &mut PdfLiveEditor, step: &Step, notices: &mut Vec<Json>) {
        let mut others_changed = false;
        for event in &step.events {
            match event {
                Event::People(people) => self.people = people.clone(),
                Event::Applied { own: true, effect: Effect::NoEffect { reason }, .. } => notices.push(refusal_notice(reason)),
                Event::Applied { own: false, effect: Effect::Applied, .. } => others_changed = true,
                _ => {}
            }
        }
        for notice in editor.take_notices() {
            if let Ok(notice) = serde_json::to_value(&notice) {
                notices.push(notice);
            }
        }
        if others_changed && let Some(me) = self.placed {
            // Rank is the participant number here: the seat's people list carries no rank.
            let people: Vec<Person> = self
                .people
                .iter()
                .map(|p| Person { participant: p.participant, rank: p.participant.0, connected: p.connected, may_edit: p.can_edit })
                .collect();
            if should_recalculate(ParticipantNo(me), &people) {
                self.recalculate = true;
            }
        }
    }

    fn session_mut(editor: &mut PdfLiveEditor) -> &mut Session {
        editor.session_mut()
    }

    fn into_session(editor: PdfLiveEditor) -> Session {
        editor.into_session()
    }
}

/// The notice for this person's own change that did nothing, by its kind: only the kind and
/// what the person typed (to copy back), which the page words.
fn refusal_notice(reason: &str) -> Json {
    let reason: Json = serde_json::from_str(reason).unwrap_or(Json::Null);
    let kept = reason.get("kept_text").cloned().unwrap_or(Json::Null);
    match reason.get("why").and_then(Json::as_str) {
        Some("held") => json!({ "kind": "held", "by": reason.get("by").cloned().unwrap_or(Json::Null), "kept_text": kept }),
        Some("waiting") => json!({ "kind": "waiting", "by": reason.get("by").cloned().unwrap_or(Json::Null) }),
        Some("page_deleted") => json!({ "kind": "page_deleted", "kept_text": kept }),
        Some("stale") => json!({ "kind": "race_lost", "kept_text": kept }),
        Some("gone") => json!({ "kind": "gone", "kept_text": kept }),
        _ => json!({ "kind": "not_applied" }),
    }
}

fn mode(prepared: &Prepared) -> Mode {
    // A document step is shown once the room has put it in order (D511).
    if prepared.step { Mode::WaitForServer } else { Mode::ShowAtOnce }
}

fn sendable(prepared: Prepared) -> Result<(String, Mode), String> {
    if !prepared.media.is_empty() {
        return Err(MEDIA_NOT_YET.to_owned());
    }
    let mode = mode(&prepared);
    Ok((prepared.payload, mode))
}

/// Sends one edit made on the screen through the seat.
pub fn submit_edit(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, edit: Edit) -> Result<Vec<LiveEditorMsg>, Refused> {
    seat.submit(now_ms, move |editor, _| editor.prepare(edit).map_err(|e| e.to_string()).and_then(sendable))
}

/// Sends this person's Undo (or Redo, with `redo`) through the seat.
pub fn submit_undo(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, redo: bool) -> Result<Vec<LiveEditorMsg>, Refused> {
    seat.submit(now_ms, move |editor, _| {
        let undo = if redo { editor.redo() } else { editor.undo() };
        match undo.map_err(|e| e.to_string())? {
            Undo::Nothing => Err(NOTHING_TO_UNDO.to_owned()),
            Undo::Refused { .. } => Err(UNDO_REFUSED.to_owned()),
            Undo::Ready { prepared, .. } => sendable(prepared),
        }
    })
}

/// Runs the form's calculations when the seat asked this person to, and sends what they
/// derived. `Ok(None)` when there was nothing to do.
pub fn submit_recalculation(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64) -> Result<Option<Vec<LiveEditorMsg>>, Refused> {
    if !seat.adapter_mut().take_recalculate() || !seat.may_edit() {
        return Ok(None);
    }
    let prepared = match seat.editor_mut().map(PdfLiveEditor::recalculate) {
        Some(Ok(Some(prepared))) => prepared,
        _ => return Ok(None),
    };
    let sendable = sendable(prepared);
    seat.submit(now_ms, move |_, _| sendable).map(Some)
}
