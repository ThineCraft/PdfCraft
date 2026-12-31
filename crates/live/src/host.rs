//! What a host of PdfCraft's live seat does around the app, the same in the browser
//! (`apps/pdfcraft-web`) and on the desktop (`apps/pdfcraft`), so the two cannot drift (D599).
//! Each host carries the seat's messages its own way ([`SeatHost`]) and maps what is here to its
//! screen; nothing here knows the screen.
//!
//! Nothing here logs a name, a frame, a payload or file bytes.

use live_seat::{LiveCore, LiveEditorMsg, LiveSeat, Refused, SeatError};
use pdfcraft_engine::{DocId, Edit, Session};

use crate::editor::{HeldKind, PdfLiveEditor};
use crate::seat::{MediaPut, PdfSeatAdapter, media_to_fetch, submit_edit, submit_recalculation, submit_undo, submit_upkeep, take_media_puts};

/// PdfCraft's live seat.
pub type Seat = LiveSeat<PdfSeatAdapter>;
/// What sends work that falls due without a screen action.
pub type Due = fn(&mut Seat, u64) -> Result<Option<Vec<LiveEditorMsg>>, Refused>;

/// The text of the editor's refusal for a command not available while editing together.
pub const NOT_AVAILABLE_TEXT: &str = "not available while editing together";

/// How a host carries the seat's messages and live media.
pub trait SeatHost {
    fn core(&self) -> &LiveCore<PdfSeatAdapter>;
    /// The host's clock, in milliseconds.
    fn now_ms(&self) -> u64;
    /// Sends what the seat produced.
    fn post_all(&self, out: &[LiveEditorMsg]);
    /// Gives the room this person's live media to keep (D520).
    fn put_media(&self, put: MediaPut);
    /// Asks the room for live media someone else added.
    fn get_media(&self, sha256: [u8; 32]);
    /// Counts the bases loaded, so the screen knows the shown document was replaced.
    fn bases(&self) -> u64;
}

/// Sends what is due without a screen action: what the form calculated, when the seat asked this
/// person to, and the release of holds after a quiet while.
pub fn send_due(host: &(impl SeatHost + ?Sized), now: u64, due: Due) {
    let Ok(mut seat) = host.core().seat().try_borrow_mut() else { return };
    let out = match due(&mut seat, now) {
        Ok(Some(out)) => out,
        Ok(None) => return,
        Err(refused) => refused.out,
    };
    drop(seat);
    host.post_all(&out);
}

/// Gives the room this person's live media to keep, and asks for what others added (D520).
pub fn send_media(host: &(impl SeatHost + ?Sized), now: u64) {
    let (puts, fetches) = {
        let Ok(mut seat) = host.core().seat().try_borrow_mut() else { return };
        (take_media_puts(&mut seat), media_to_fetch(&mut seat, now))
    };
    for put in puts {
        host.put_media(put);
    }
    for hash in fetches {
        host.get_media(hash);
    }
}

/// Runs one call into the app with the room's session lent to it, and takes the session back
/// after the call, as [`LiveCore::during`] does: a hidden window may skip drawing, and the seat must
/// keep the session between calls to apply frames. First sends what fell due: the form's
/// calculations, then the holds' release, then live media. `call` is told whether the session is
/// lent (it is not while the seat cannot lend it).
pub fn lend<A, T>(host: &(impl SeatHost + ?Sized), app: &mut A, session_of: fn(&mut A) -> &mut Session, call: impl FnOnce(&mut A, bool) -> T) -> T {
    let now = host.now_ms();
    send_due(host, now, submit_recalculation);
    send_due(host, now, submit_upkeep);
    send_media(host, now);
    let mut shown = std::mem::take(session_of(app));
    let (before, result) = host.core().during(&mut shown, now, |session| {
        std::mem::swap(session, session_of(app));
        let result = call(app, host.core().is_lent());
        std::mem::swap(session, session_of(app));
        result
    });
    *session_of(app) = shown;
    host.post_all(&before);
    result
}

/// Why the seat refused a change from the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostRefusal {
    /// The command is not available while editing together.
    NotAvailable,
    /// Said to the person as it is.
    Text(String),
}

fn refusal(error: &SeatError) -> HostRefusal {
    match error {
        SeatError::Editor(text) if text == NOT_AVAILABLE_TEXT => HostRefusal::NotAvailable,
        SeatError::Editor(text) => HostRefusal::Text(text.clone()),
        SeatError::Local(_) => HostRefusal::Text("You can only view this document now.".into()),
        SeatError::NotLive | SeatError::Client(_) => HostRefusal::Text("The document is reconnecting; try again in a moment.".into()),
    }
}

/// Moves the shown session into the seat for `call` and back, and sends what it produced.
fn local(
    host: &(impl SeatHost + ?Sized),
    session: &mut Session,
    call: impl FnOnce(&mut Seat, u64) -> Result<Vec<LiveEditorMsg>, Refused>,
) -> Result<(), HostRefusal> {
    let now = host.now_ms();
    let result = {
        let mut seat = host.core().seat().try_borrow_mut().map_err(|_| HostRefusal::Text("The document is busy; try again.".into()))?;
        seat.with_session(session, |seat| call(seat, now))
    };
    match result {
        Ok(out) => {
            host.post_all(&out);
            // A change that waits for its media asks for the upload now, not next frame.
            send_media(host, now);
            Ok(())
        }
        Err(refused) => {
            // Frames the client's flush took go out with the refusal.
            host.post_all(&refused.out);
            Err(refusal(&refused.error))
        }
    }
}

/// The screen's change, through the room.
pub fn submit(host: &(impl SeatHost + ?Sized), session: &mut Session, edit: Edit) -> Result<(), HostRefusal> {
    local(host, session, |seat, now| submit_edit(seat, now, edit))
}

/// The screen's Undo (or Redo), of this person's own changes.
pub fn history(host: &(impl SeatHost + ?Sized), session: &mut Session, redo: bool) -> Result<(), HostRefusal> {
    local(host, session, |seat, now| submit_undo(seat, now, redo))
}

pub fn may_edit(host: &(impl SeatHost + ?Sized)) -> bool {
    host.core().seat().try_borrow().is_ok_and(|seat| seat.may_edit())
}

/// Another person's place, as the screen shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub name: String,
    pub initials: String,
    /// `None` when the room's colour is not `#rrggbb`.
    pub colour: Option<[u8; 3]>,
    pub page: Option<usize>,
}

/// Other people's places, as they last said.
pub fn others(host: &(impl SeatHost + ?Sized)) -> Vec<Place> {
    let Ok(seat) = host.core().seat().try_borrow() else { return Vec::new() };
    seat.others()
        .into_iter()
        .map(|other| Place {
            name: other.person.name.clone(),
            initials: other.person.initials.clone(),
            colour: rgb(&other.person.colour),
            page: presence_page(&other.note),
        })
        .collect()
}

/// What someone else holds, as the screen marks it.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub page: usize,
    pub rect: Option<[f64; 4]>,
    pub name: String,
    pub initials: String,
    /// `None` when the person is unknown or their colour is not `#rrggbb`.
    pub colour: Option<[u8; 3]>,
    pub kind: HeldKind,
}

/// What others hold, from the seat's cache: while the screen runs, the room's session is lent to it.
pub fn holds(host: &(impl SeatHost + ?Sized)) -> Vec<Held> {
    let Ok(seat) = host.core().seat().try_borrow() else { return Vec::new() };
    let people = seat.people();
    seat.adapter()
        .held()
        .iter()
        .map(|place| {
            let person = people.iter().find(|p| p.participant == place.participant);
            Held {
                page: place.page,
                rect: place.rect,
                name: person.map_or_else(|| format!("Person {}", place.participant), |p| p.name.clone()),
                initials: person.map_or_else(|| place.participant.to_string(), |p| p.initials.clone()),
                colour: person.and_then(|p| rgb(&p.colour)),
                kind: place.kind,
            }
        })
        .collect()
}

/// Where this person is now, for the others.
pub fn set_presence(host: &(impl SeatHost + ?Sized), note: Option<String>) {
    if let Ok(mut seat) = host.core().seat().try_borrow_mut() {
        seat.adapter_mut().set_presence(note);
    }
}

/// The room's document and how many bases were loaded.
pub fn document(host: &(impl SeatHost + ?Sized)) -> Option<(DocId, u64)> {
    let seat = host.core().seat().try_borrow().ok()?;
    seat.editor().map(|editor| (editor.doc(), host.bases()))
}

/// Counts the changes applied to the room's document.
pub fn changes(host: &(impl SeatHost + ?Sized)) -> u64 {
    let Ok(seat) = host.core().seat().try_borrow() else { return 0 };
    seat.editor().map_or(0, PdfLiveEditor::changes)
}

/// A room colour (`#rrggbb`); `None` for anything else.
pub fn rgb(text: &str) -> Option<[u8; 3]> {
    let hex = text.trim().trim_start_matches('#');
    let channel = |at: usize| hex.get(at..at + 2).and_then(|c| u8::from_str_radix(c, 16).ok());
    match (hex.len(), channel(0), channel(2), channel(4)) {
        (6, Some(r), Some(g), Some(b)) => Some([r, g, b]),
        _ => None,
    }
}

/// The page another person said they look at, from their presence note.
pub fn presence_page(note: &str) -> Option<usize> {
    let note: serde_json::Value = serde_json::from_str(note).ok()?;
    note.get("page")?.as_u64().and_then(|page| usize::try_from(page).ok())
}

/// A SHA-256 as the room names it: 64 lowercase hexadecimal digits.
pub fn hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A SHA-256 from the room, only in the form [`hex`] writes.
pub fn unhex(text: &str) -> Option<[u8; 32]> {
    let digits = text.as_bytes();
    if digits.len() != 64 || !digits.iter().all(|d| d.is_ascii_digit() || (b'a'..=b'f').contains(d)) {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
