//! PdfCraft in ShareCraft's live seat: the bases it opens, the checkpoints it writes, the notices
//! it words and the presence note it sends. The seat runs the live client; this says what is
//! particular to a PDF.
//!
//! Nothing here logs a name, typed text, a payload or file bytes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, Event, LiveEditor, Mode, Stamp, Step};
use live_seat::{Agreed, BaseKind, Checkpoint, LiveEditorMsg, LiveSeat, Refused, SeatAdapter, SeatError};
use pdfcraft_engine::{Edit, Session};
use protocol::live::{LiveBuild, LivePerson, ParticipantNo};
use serde_json::{Value as Json, json};

use crate::calc::{Person, should_recalculate};
use crate::checkpoint::{fingerprint, write_checkpoint};
use crate::editor::{HeldPlace, LiveNotice, PdfLiveEditor, Prepared, Snapshot, Undo};
use crate::entry::FORMAT;
use crate::holds::IDLE_RELEASE_MS;

/// The largest presence note sent: `{page, selected, tool}` as JSON.
pub const MAX_PRESENCE_BYTES: usize = 1024;

/// The name the room's file is opened under; the page shows the document's own name.
const FILE_NAME: &str = "document.pdf";

/// The reason of the `change_refused` notice for a change whose live media could not be
/// stored; ShareCraft's page words it ("Your change couldn't be shared, so it wasn't kept.").
pub const MEDIA_FAILED: &str = "media_failed";
/// How long a failed fetch of live media waits before it is asked for again.
pub const MEDIA_RETRY_MS: u64 = 10_000;
/// How many times live media is asked for before the placeholder stays.
pub const MEDIA_FETCH_TRIES: u32 = 3;
/// The type live media is uploaded as: ShareCraft keeps any PDF stream data under it.
pub const MEDIA_TYPE: &str = "application/octet-stream";
/// What the editor gives back when a change waits for its media (never shown).
const PARKED: &str = "\u{0}waiting for live media";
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
    /// When this person last changed something (the page's clock), until their holds are let
    /// go after [IDLE_RELEASE_MS] without one (D514).
    last_change_ms: Option<u64>,
    /// What others hold, as of the last step or upkeep: the screen reads it while the seat's
    /// session is lent to it (review I3).
    held: Vec<HeldPlace>,
    /// Where a new editor's action numbers start ([`PdfLiveEditor::set_action_floor`]).
    action_floor: u64,
    /// Live media going up and coming down (D520).
    media: MediaTraffic,
    /// What the host does to every session it opens a base in (D598).
    setup: Option<SessionSetup>,
}

/// What a host does to each session the room's document is opened in, before it is opened: the
/// desktop gives it the person's trust store, so signatures are judged as in their own windows.
pub type SessionSetup = Box<dyn Fn(&mut Session)>;

/// A change waiting for its live media to be stored before it is sent (D520).
struct Parked {
    payload: String,
    mode: Mode,
    media: Vec<[u8; 32]>,
}

/// Live media to upload: its SHA-256 and data.
pub struct MediaPut {
    pub sha256: [u8; 32],
    pub bytes: Vec<u8>,
}

/// The data is a person's file: Debug gives its length only.
impl std::fmt::Debug for MediaPut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaPut").field("bytes", &self.bytes.len()).finish()
    }
}

/// One fetch of live media: when it was last asked for, how often, and whether the answer is
/// still on its way.
struct Fetch {
    at_ms: u64,
    tries: u32,
    asked: bool,
}

#[derive(Default)]
struct MediaTraffic {
    /// This person's changes waiting for their media, in the order they were made.
    parked: VecDeque<Parked>,
    /// Media the room has stored, so it is not uploaded again.
    stored: BTreeSet<[u8; 32]>,
    /// Asked to upload, with no answer yet.
    putting: BTreeSet<[u8; 32]>,
    /// To be posted for upload.
    puts: Vec<MediaPut>,
    fetches: BTreeMap<[u8; 32], Fetch>,
}

impl PdfSeatAdapter {
    /// The adapter for the room's document `document` (its id, which names its comments).
    pub fn new(document: &str) -> Self {
        Self {
            document: document.to_owned(),
            presence: None,
            people: Vec::new(),
            placed: None,
            recalculate: false,
            last_change_ms: None,
            held: Vec::new(),
            action_floor: 0,
            media: MediaTraffic::default(),
            setup: None,
        }
    }

    /// Runs `setup` on every session a base is opened in, before the base is opened (D598).
    #[must_use]
    pub fn with_session_setup(mut self, setup: SessionSetup) -> Self {
        self.setup = Some(setup);
        self
    }

    /// A new session for a base, as the host sets it up.
    fn session(&self) -> Session {
        let mut session = Session::new();
        if let Some(setup) = &self.setup {
            setup(&mut session);
        }
        session
    }

    /// The room's document, from the page's start message: it names the comments made here.
    pub fn set_document(&mut self, document: &str) {
        document.clone_into(&mut self.document);
    }

    /// Where the action numbers of the editors this loads start, at the least: the web host
    /// gives its wall clock in milliseconds (review I5).
    pub fn set_action_floor(&mut self, floor: u64) {
        self.action_floor = floor;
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

    /// The name the page shows for participant `participant`; "Someone" for one it doesn't know.
    fn name_of(&self, participant: u32) -> String {
        self.people.iter().find(|p| p.participant.0 == participant && !p.name.is_empty()).map_or_else(|| SOMEONE.to_owned(), |p| p.name.clone())
    }

    /// This person changed something at `now_ms`: their holds stay until they have been quiet
    /// for [`IDLE_RELEASE_MS`].
    pub fn changed_at(&mut self, now_ms: u64) {
        self.last_change_ms = Some(now_ms);
    }

    /// What to send now that time has passed: this person's holds are let go once they have
    /// changed nothing for [`IDLE_RELEASE_MS`] (D514).
    pub fn upkeep(&mut self, editor: &PdfLiveEditor, now_ms: u64) -> Option<Upkeep> {
        let last = self.last_change_ms?;
        if now_ms.saturating_sub(last) < IDLE_RELEASE_MS.unsigned_abs() {
            return None;
        }
        self.last_change_ms = None;
        self.held = editor.held_places();
        let targets = editor.own_holds();
        (!targets.is_empty()).then(|| Upkeep::Release(editor.release(&targets)))
    }

    /// Where others hold comments, fields, pages or the document, for the screen to mark.
    pub fn held(&self) -> &[HeldPlace] {
        &self.held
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

    fn engine(&self) -> Option<String> {
        Some(crate::ENGINE_ID.to_owned())
    }

    fn build(&self) -> LiveBuild {
        if cfg!(target_arch = "wasm32") { LiveBuild::Browser } else { LiveBuild::Desktop }
    }

    fn load_base(&mut self, base: BaseKind<'_>) -> Result<PdfLiveEditor, String> {
        // A new editor makes its identities under the number the room gives it next.
        self.placed = None;
        let editor = match base {
            BaseKind::Empty => PdfLiveEditor::open(self.session(), FILE_NAME, blank()?, &self.document),
            BaseKind::File { bytes } => PdfLiveEditor::open(self.session(), FILE_NAME, Arc::new(bytes.to_vec()), &self.document),
            BaseKind::Checkpoint { bytes, session_data, .. } => {
                PdfLiveEditor::open_checkpoint(self.session(), FILE_NAME, Arc::new(bytes.to_vec()), session_data, &self.document)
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
            editor.set_action_floor(self.action_floor);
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
                Event::Applied { seq, own: true, effect: Effect::NoEffect { reason } } => {
                    notices.push(refusal_notice(reason, seq.0, &|p| self.name_of(p)));
                }
                Event::Applied { own: false, effect: Effect::Applied, .. } => others_changed = true,
                _ => {}
            }
        }
        for notice in editor.take_notices() {
            notices.push(notice_json(&notice, &|p| self.name_of(p)));
        }
        self.held = editor.held_places();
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

/// The name shown for a person the page doesn't know.
const SOMEONE: &str = "Someone";

/// The notice for this person's own change (log entry `seq`) that did nothing, in the form
/// ShareCraft's page takes (web/live-host.js cleanNotice): people by name, never by number, and
/// what the person typed, to copy back. The page words it.
fn refusal_notice(reason: &str, seq: u64, name_of: &dyn Fn(u32) -> String) -> Json {
    let reason: Json = serde_json::from_str(reason).unwrap_or(Json::Null);
    let kept = reason.get("kept_text").cloned().unwrap_or(Json::Null);
    let person = |v: &Json| v.as_u64().and_then(|p| u32::try_from(p).ok()).map_or_else(|| SOMEONE.to_owned(), name_of);
    let not_applied = |why: &str, kept: Json| json!({ "kind": "not_applied", "seq": seq, "reason": why, "kept_text": kept });
    match reason.get("why").and_then(Json::as_str) {
        Some("held") => json!({ "kind": "held", "name": person(&reason["by"]), "kept_text": kept }),
        Some("waiting") => {
            let names: Vec<String> = reason["by"].as_array().into_iter().flatten().map(person).collect();
            json!({ "kind": "waiting", "names": names })
        }
        Some("page_deleted") => json!({ "kind": "page_deleted", "kept_text": kept }),
        Some("stale") => not_applied("changed_first", kept),
        Some("gone") => not_applied("deleted_first", kept),
        _ => not_applied("failed", Json::Null),
    }
}

/// What the seat's upkeep sends.
pub enum Upkeep {
    /// The entry letting this person's holds go.
    Release(String),
}

/// The page's form of an editor notice: the winner of a race by name.
pub fn notice_json(notice: &LiveNotice, name_of: &dyn Fn(u32) -> String) -> Json {
    match notice {
        LiveNotice::RaceLost { winner, rank, kept_text } => {
            json!({ "kind": "race_lost", "name": name_of(*winner), "rank": rank, "kept_text": kept_text })
        }
    }
}

/// Sends what time passing calls for (this person's holds let go), each frame. `Ok(None)` when
/// there is nothing to send.
pub fn submit_upkeep(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64) -> Result<Option<Vec<LiveEditorMsg>>, Refused> {
    if !seat.may_edit() {
        return Ok(None);
    }
    let Some((adapter, editor)) = seat.adapter_and_editor() else { return Ok(None) };
    let Some(Upkeep::Release(payload)) = adapter.upkeep(editor, now_ms) else { return Ok(None) };
    seat.submit(now_ms, move |_, _| Ok((payload, Mode::ShowAtOnce))).map(Some)
}

fn mode(prepared: &Prepared) -> Mode {
    // A document step is shown once the room has put it in order (D511).
    if prepared.step { Mode::WaitForServer } else { Mode::ShowAtOnce }
}

/// Sends the change `make` prepares, or, when it names live media the room has not stored or
/// an earlier change still waits for its media, parks it until its media is stored (D520).
/// The seat's checks run as for any change, so a refused one is refused at once.
fn submit_prepared(
    seat: &mut LiveSeat<PdfSeatAdapter>,
    now_ms: u64,
    make: impl FnOnce(&mut PdfLiveEditor) -> Result<Prepared, String>,
) -> Result<Vec<LiveEditorMsg>, Refused> {
    let traffic = &seat.adapter().media;
    let behind = !traffic.parked.is_empty();
    let stored = traffic.stored.clone();
    let mut parked = None;
    let result = seat.submit(now_ms, |editor, _| {
        let prepared = make(editor)?;
        if behind || prepared.media.iter().any(|hash| !stored.contains(hash)) {
            let media = prepared.media.iter().map(|hash| (*hash, editor.media.bytes(hash))).collect::<Vec<_>>();
            parked = Some((Parked { mode: mode(&prepared), media: prepared.media, payload: prepared.payload }, media));
            return Err(PARKED.to_owned());
        }
        let mode = mode(&prepared);
        Ok((prepared.payload, mode))
    });
    match result {
        Err(Refused { error: SeatError::Editor(text), out }) if text == PARKED => {
            if let Some((change, media)) = parked {
                seat.adapter_mut().media.park(change, media);
            }
            Ok(out)
        }
        other => other,
    }
}

impl MediaTraffic {
    /// Keep `change` until its media is stored, and ask to upload what is not stored or on
    /// its way.
    fn park(&mut self, change: Parked, media: Vec<([u8; 32], Option<Vec<u8>>)>) {
        for (sha256, bytes) in media {
            if self.stored.contains(&sha256) || self.putting.contains(&sha256) {
                continue;
            }
            // The editor keeps what it sends; without it the upload fails as the room's would.
            self.putting.insert(sha256);
            self.puts.push(MediaPut { sha256, bytes: bytes.unwrap_or_default() });
        }
        self.parked.push_back(change);
    }

    /// The parked changes at the front whose media is all stored, taken off.
    fn ready(&mut self) -> Vec<Parked> {
        let mut out = Vec::new();
        while self.parked.front().is_some_and(|change| change.media.iter().all(|hash| self.stored.contains(hash))) {
            out.extend(self.parked.pop_front());
        }
        out
    }
}

/// The live media to upload now, each once.
pub fn take_media_puts(seat: &mut LiveSeat<PdfSeatAdapter>) -> Vec<MediaPut> {
    std::mem::take(&mut seat.adapter_mut().media.puts)
}

/// The room stored (`ok`) or did not store the live media `sha256`: the changes waiting for it
/// are sent, in order, or dropped with a notice.
pub fn media_stored(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, sha256: [u8; 32], ok: bool) -> Vec<LiveEditorMsg> {
    let mut out = Vec::new();
    let traffic = &mut seat.adapter_mut().media;
    traffic.putting.remove(&sha256);
    if ok {
        traffic.stored.insert(sha256);
    } else {
        let before = traffic.parked.len();
        traffic.parked.retain(|change| !change.media.contains(&sha256));
        if traffic.parked.len() < before {
            out.push(LiveEditorMsg::Notice(json!({ "kind": "change_refused", "reason": MEDIA_FAILED })));
        }
    }
    for change in seat.adapter_mut().media.ready() {
        let Parked { payload, mode, .. } = change;
        match seat.submit(now_ms, move |_, _| Ok((payload, mode))) {
            Ok(sent) => out.extend(sent),
            Err(refused) => {
                out.extend(refused.out);
                out.push(LiveEditorMsg::Notice(json!({ "kind": "change_refused", "reason": MEDIA_FAILED })));
            }
        }
    }
    out
}

/// The live media shown as placeholders to ask the room for now: each once while its answer is
/// on its way, again [`MEDIA_RETRY_MS`] after a failure, [`MEDIA_FETCH_TRIES`] times at most.
pub fn media_to_fetch(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64) -> Vec<[u8; 32]> {
    let Some((adapter, editor)) = seat.adapter_and_editor() else { return Vec::new() };
    let missing = editor.missing_media();
    let fetches = &mut adapter.media.fetches;
    fetches.retain(|hash, _| missing.contains(hash));
    let mut out = Vec::new();
    for hash in missing {
        let fetch = fetches.entry(hash).or_insert(Fetch { at_ms: 0, tries: 0, asked: false });
        let due = fetch.tries == 0 || now_ms.saturating_sub(fetch.at_ms) >= MEDIA_RETRY_MS;
        if fetch.asked || fetch.tries >= MEDIA_FETCH_TRIES || !due {
            continue;
        }
        fetch.asked = true;
        fetch.tries += 1;
        fetch.at_ms = now_ms;
        out.push(hash);
    }
    out
}

/// The room's answer to a fetch of `sha256`: its data, or `None` when it had none. Data that
/// does not match the hash counts as a failure.
pub fn media_fetched(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, sha256: [u8; 32], bytes: Option<Vec<u8>>) {
    let Some((adapter, editor)) = seat.adapter_and_editor() else { return };
    let filled = bytes.is_some_and(|bytes| editor.media_arrived(sha256, bytes).is_ok());
    if filled {
        adapter.media.fetches.remove(&sha256);
    } else if let Some(fetch) = adapter.media.fetches.get_mut(&sha256) {
        fetch.asked = false;
        fetch.at_ms = now_ms;
    }
}

/// Sends one edit made on the screen through the seat.
pub fn submit_edit(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, edit: Edit) -> Result<Vec<LiveEditorMsg>, Refused> {
    let out = submit_prepared(seat, now_ms, move |editor| editor.prepare(edit).map_err(|e| e.to_string()))?;
    seat.adapter_mut().changed_at(now_ms);
    Ok(out)
}

/// Sends this person's Undo (or Redo, with `redo`) through the seat.
pub fn submit_undo(seat: &mut LiveSeat<PdfSeatAdapter>, now_ms: u64, redo: bool) -> Result<Vec<LiveEditorMsg>, Refused> {
    let out = submit_prepared(seat, now_ms, move |editor| {
        let undo = if redo { editor.redo() } else { editor.undo() };
        match undo.map_err(|e| e.to_string())? {
            Undo::Nothing => Err(NOTHING_TO_UNDO.to_owned()),
            Undo::Refused { .. } => Err(UNDO_REFUSED.to_owned()),
            Undo::Ready { prepared, .. } => Ok(prepared),
        }
    })?;
    // An Undo holds what it takes back, as an edit does: let go after the same quiet while.
    seat.adapter_mut().changed_at(now_ms);
    Ok(out)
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
    submit_prepared(seat, now_ms, move |_| Ok(prepared)).map(Some)
}
