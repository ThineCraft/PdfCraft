//! PdfCraft's editor in a live room: it runs a person's edit without keeping it, sends what the
//! edit changed, and applies every change, its own included, in the room's order.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use collab_live::client::{Crash, Effect, EntryView, LiveEditor, Outcome};
use collab_live::ids::{IdMaker, LiveId};
use pdfcraft_cos::{Document, Object};
use pdfcraft_engine::{DocId, Edit, EditError, RefreshScope, Session, Stamp, StampSource};
use protocol::live::ParticipantNo;
use thiserror::Error;

use crate::apply::{Refusal, Versions, apply_change, kept_text};
use crate::body::{INLINE_STREAM_MAX, MediaSource, sha256};
use crate::diff::{DiffError, diff};
use crate::entry::{Entry, EntryError, Target, Version, parse, write};
use crate::holds::{Holds, Sender, Verdict};
use crate::ids::{IdTable, comment_name};
use crate::routes::{Route, route_edit};

/// Why a PDF opens read-only in a live room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// Certified with no changes allowed (DocMDP P=1, D528).
    Certified,
    /// A dynamic XFA form, laid out from its template at every open (D529).
    DynamicXfa,
}

/// Why an edit was not sent.
#[derive(Debug, Error)]
pub enum PrepareError {
    #[error("the document is read-only while editing together")]
    ReadOnly(ReadOnly),
    /// "Not available while editing together" (D524).
    #[error("not available while editing together")]
    NotAvailable,
    #[error("the edit changed nothing")]
    NoChange,
    #[error("this editor has no place in the room yet")]
    NoPlace,
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error(transparent)]
    Diff(#[from] DiffError),
    #[error(transparent)]
    Entry(#[from] EntryError),
}

/// A change ready to send: the payload, and the live media its bodies name (D520), to upload
/// first.
#[derive(Debug)]
pub struct Prepared {
    pub payload: String,
    pub media: Vec<[u8; 32]>,
}

/// The time and the names a live document's edits use: the room's clock, and comment names made
/// from identities, never from the clock (D507, D518).
struct Clock {
    document: String,
    now: i64,
    maker: Option<IdMaker>,
}

struct LiveStamps(Arc<Mutex<Clock>>);

impl StampSource for LiveStamps {
    fn now(&self) -> Stamp {
        Stamp(self.0.lock().unwrap_or_else(PoisonError::into_inner).now)
    }

    fn annotation_name(&mut self) -> String {
        let mut clock = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let id = clock.maker.as_mut().and_then(|maker| maker.take(1).ok()).unwrap_or(LiveId(0, 0));
        comment_name(&clock.document, id)
    }
}

/// Live media this editor has: what it sent, and what it fetched before applying.
#[derive(Default)]
pub struct MediaStore(pub HashMap<[u8; 32], Vec<u8>>);

impl MediaSource for MediaStore {
    fn media(&self, sha256: &[u8; 32]) -> Option<Vec<u8>> {
        self.0.get(sha256).cloned()
    }
}

/// What the editor tells its own person, beside what changes did: wording is the page's.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveNotice {
    /// Someone of lower rank changed what this person was editing at the same moment and won:
    /// participant `winner`, of rank `rank`. `kept_text` is what this person had typed.
    RaceLost { winner: u32, rank: u32, kept_text: Option<String> },
}

/// People's text stays out of logs.
impl std::fmt::Debug for LiveNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiveNotice::RaceLost { winner, rank, kept_text } => f
                .debug_struct("RaceLost")
                .field("winner", winner)
                .field("rank", rank)
                .field("kept_text", &kept_text.as_ref().map(|t| t.chars().count()))
                .finish(),
        }
    }
}

/// A copy of what is shown, to go back to.
#[derive(Clone)]
pub struct Snapshot {
    pub(crate) objects: Option<Document>,
    pub(crate) ids: IdTable,
    pub(crate) versions: Versions,
    pub(crate) holds: Holds,
    pub(crate) log_ms: i64,
    /// The file checkpoints are written over: the room's base, or the last full rewrite.
    pub(crate) base: Arc<Vec<u8>>,
    /// A change since `base` applied redactions, so the next checkpoint rewrites the file.
    pub(crate) redacted: bool,
}

/// PdfCraft's live editor: one document, its identities and versions.
pub struct PdfLiveEditor {
    session: Session,
    doc: DocId,
    ids: IdTable,
    versions: Versions,
    clock: Arc<Mutex<Clock>>,
    /// Identities of objects this person adds; comment names have their own counter.
    maker: Option<IdMaker>,
    next_action: u64,
    read_only: Option<ReadOnly>,
    pub media: MediaStore,
    holds: Holds,
    participant: Option<ParticipantNo>,
    rank: Option<u32>,
    /// The log time of the last change applied: the time a change still waiting for the server
    /// is judged at.
    log_ms: i64,
    notices: Vec<LiveNotice>,
    base: Arc<Vec<u8>>,
    redacted: bool,
}

/// The label of the one change whose checkpoint must rewrite the file.
const APPLY_REDACTIONS: &str = "Apply redactions";

impl PdfLiveEditor {
    /// The room's base PDF, opened in `session` as `name`. `document` names the room's document in
    /// comment names.
    pub fn open(session: Session, name: &str, bytes: Arc<Vec<u8>>, document: &str) -> Result<Self, EditError> {
        Self::open_with(session, name, bytes.clone(), document, |objects| {
            let ids = objects.map(IdTable::from_base).unwrap_or_default();
            Ok(Restored { ids, versions: Versions::default(), holds: Holds::default(), log_ms: 0, base: bytes })
        })
    }

    /// A checkpoint the room stored, with the session data written beside it
    /// ([`crate::checkpoint::write_checkpoint`]).
    pub fn open_checkpoint(session: Session, name: &str, bytes: Arc<Vec<u8>>, session_data: &[u8], document: &str) -> Result<Self, EditError> {
        let restored = crate::checkpoint::read_session_data(&bytes, session_data).map_err(|e| EditError::Invalid(e.to_string()))?;
        Self::open_with(session, name, bytes, document, |_| Ok(restored))
    }

    fn open_with(
        mut session: Session,
        name: &str,
        bytes: Arc<Vec<u8>>,
        document: &str,
        state: impl FnOnce(Option<&Document>) -> Result<Restored, EditError>,
    ) -> Result<Self, EditError> {
        let doc = session.open_new(name, bytes).map_err(|e| EditError::Invalid(e.to_string()))?;
        let objects = session.live_snapshot(doc);
        let Restored { ids, versions, holds, log_ms, base } = state(objects.as_ref())?;
        let clock = Arc::new(Mutex::new(Clock { document: document.to_owned(), now: 0, maker: None }));
        session.set_stamp_source(doc, Box::new(LiveStamps(clock.clone())));
        session.set_live_undo(doc, true);
        let read_only = read_only_of(&session, doc, objects.as_ref());
        Ok(Self {
            session,
            doc,
            ids,
            versions,
            clock,
            maker: None,
            next_action: 0,
            read_only,
            media: MediaStore::default(),
            holds,
            participant: None,
            rank: None,
            log_ms,
            notices: Vec::new(),
            base,
            redacted: false,
        })
    }

    /// Why the document is read-only while editing together, if it is.
    pub fn read_only(&self) -> Option<ReadOnly> {
        self.read_only
    }

    /// This person's place in the room, once the server gives it.
    pub fn set_participant(&mut self, participant: ParticipantNo) {
        self.participant = Some(participant);
        self.maker = Some(IdMaker::new(participant));
        // Comment names use the far end of the counter range, apart from object identities.
        let mut names = IdMaker::new(participant);
        let _ = names.take(1 << 31);
        self.clock.lock().unwrap_or_else(PoisonError::into_inner).maker = Some(names);
    }

    /// This person's rank (D501), once the server gives it: the lowest participant number they
    /// have had in the session.
    pub fn set_rank(&mut self, rank: u32) {
        self.rank = Some(rank);
    }

    /// The holds in force as this editor has applied the log.
    pub fn holds(&self) -> &Holds {
        &self.holds
    }

    /// The log time of the last change applied.
    pub fn log_ms(&self) -> i64 {
        self.log_ms
    }

    /// What this person should be told, since last asked.
    pub fn take_notices(&mut self) -> Vec<LiveNotice> {
        std::mem::take(&mut self.notices)
    }

    /// The entry that says this person is still editing `targets`, every [`KEEP_EVERY_MS`].
    ///
    /// [`KEEP_EVERY_MS`]: crate::holds::KEEP_EVERY_MS
    pub fn keep(&self, targets: &[Target]) -> String {
        // Targets only: far under the size limit.
        write(&Entry::Keep { targets: targets.to_vec() }).unwrap_or_default()
    }

    /// The entry that lets `targets` go: sent when the person leaves them or stays idle for
    /// [`IDLE_RELEASE_MS`].
    ///
    /// [`IDLE_RELEASE_MS`]: crate::holds::IDLE_RELEASE_MS
    pub fn release(&self, targets: &[Target]) -> String {
        write(&Entry::Release { targets: targets.to_vec() }).unwrap_or_default()
    }

    /// The room's time, in seconds, for the edits made from now on.
    pub fn set_now(&mut self, seconds: i64) {
        self.clock.lock().unwrap_or_else(PoisonError::into_inner).now = seconds;
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn doc(&self) -> DocId {
        self.doc
    }

    pub fn into_session(self) -> Session {
        self.session
    }

    /// The document's objects as this editor has them.
    pub fn objects(&self) -> Option<Document> {
        self.session.live_snapshot(self.doc)
    }

    /// Run `edit` without keeping it and make the change it would send. Nothing is shown until the
    /// change is applied ([`LiveEditor::apply`]), as everyone else's is (D530).
    pub fn prepare(&mut self, edit: Edit) -> Result<Prepared, PrepareError> {
        if let Some(why) = self.read_only {
            return Err(PrepareError::ReadOnly(why));
        }
        let route = route_edit(&edit);
        if matches!(route, Route::Refused | Route::Local) {
            return Err(PrepareError::NotAvailable);
        }
        let Some(maker) = self.maker.as_mut() else { return Err(PrepareError::NoPlace) };
        let changed = self.session.run_for_live(self.doc, edit)?;
        if changed.is_empty() {
            return Err(PrepareError::NoChange);
        }
        let objects = self.session.live_snapshot(self.doc).ok_or(PrepareError::NoChange)?;
        let action = self.next_action;
        let change = diff(&changed, &objects, &self.ids, maker, &self.versions, action, changed.label.as_str())?;
        self.next_action += 1;
        let mut media = Vec::new();
        for object in changed.after.values().flatten() {
            if let Object::Stream(stream) = &**object
                && stream.raw.len() > INLINE_STREAM_MAX
            {
                let hash = sha256(&stream.raw);
                self.media.0.insert(hash, stream.raw.to_vec());
                media.push(hash);
            }
        }
        let document_wide = route == Route::Step || change.holds.contains(&Target::Document);
        let entry = if document_wide { Entry::Step(Change { holds: vec![Target::Document], ..change }) } else { Entry::Objects(change) };
        Ok(Prepared { payload: write(&entry)?, media })
    }
}

use crate::entry::Change;

impl LiveEditor for PdfLiveEditor {
    type Snapshot = Snapshot;

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            objects: self.session.live_snapshot(self.doc),
            ids: self.ids.clone(),
            versions: self.versions.clone(),
            holds: self.holds.clone(),
            log_ms: self.log_ms,
            base: self.base.clone(),
            redacted: self.redacted,
        }
    }

    fn restore(&mut self, snapshot: &Snapshot) {
        if let Some(objects) = &snapshot.objects {
            // The copy was shown before, so it shows again.
            let _ = self.session.live_restore(self.doc, objects.clone(), RefreshScope::Document);
        }
        self.ids = snapshot.ids.clone();
        self.versions = snapshot.versions.clone();
        self.holds = snapshot.holds.clone();
        self.log_ms = snapshot.log_ms;
        self.base = snapshot.base.clone();
        self.redacted = snapshot.redacted;
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        let entry_parsed = match parse(entry.payload) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(Outcome { effect: Effect::NoEffect { reason: Refusal::Malformed.reason() }, read_stamp: false }),
        };
        // A change still waiting for the server is judged as of the last change applied, and
        // judged again once the server has put it in order.
        let read_stamp = entry.stamp.is_none();
        let at_ms = entry.stamp.map_or(self.log_ms, |stamp| stamp.at_ms.max(self.log_ms));
        let rank = entry.rank.or(if entry.own { self.rank } else { None }).unwrap_or(entry.participant.0);
        let sender = Sender { participant: entry.participant, rank };
        let applied = Ok(Outcome { effect: Effect::Applied, read_stamp });
        let refused = |refusal: Refusal| Ok(Outcome { effect: Effect::NoEffect { reason: refusal.reason() }, read_stamp });
        if entry.seq.is_some() {
            self.log_ms = at_ms;
        }
        let change = match entry_parsed {
            Entry::Keep { targets } => {
                self.holds.keep(&targets, &sender, at_ms);
                return applied;
            }
            Entry::Release { targets } => {
                self.holds.release(&targets, &sender);
                return applied;
            }
            Entry::Step(change) => {
                let by = self.holds.step_blocked_by(&sender, at_ms);
                if !by.is_empty() {
                    return refused(Refusal::Waiting { by: by.iter().map(|h| h.participant.0).collect() });
                }
                return match self.apply_with(&change, &sender, true) {
                    Ok(()) => applied,
                    Err(refusal) => self.refusal(refusal, read_stamp),
                };
            }
            // What calculations derived: no hold, the last one wins (D516).
            Entry::Derived(change) => {
                return match self.apply_with(&change, &sender, false) {
                    Ok(()) => applied,
                    Err(refusal) => self.refusal(refusal, read_stamp),
                };
            }
            Entry::Objects(change) => change,
        };
        let mut losers = Vec::new();
        for target in &change.holds {
            match self.holds.judge(target, &sender, entry.seen, at_ms) {
                Verdict::Free | Verdict::Yours => {}
                Verdict::RaceWon { loser } => losers.push(loser),
                Verdict::Held { by } => return refused(Refusal::Held { by: by.participant.0, kept_text: kept_text(&change) }),
            }
        }
        // A won race overwrites the loser's change, whatever version it left.
        if let Err(refusal) = self.apply_with(&change, &sender, losers.is_empty()) {
            return self.refusal(refusal, read_stamp);
        }
        let seq = entry.seq.unwrap_or(collab_core::ids::Seq(u64::MAX));
        let text = kept_text(&change);
        for target in &change.holds {
            self.holds.take(*target, &sender, seq, at_ms, text.clone());
        }
        if entry.seq.is_some() {
            for loser in losers {
                if Some(loser.participant) == self.participant {
                    self.notices.push(LiveNotice::RaceLost { winner: sender.participant.0, rank: sender.rank, kept_text: loser.kept_text });
                }
            }
        }
        applied
    }
}

impl PdfLiveEditor {
    fn apply_with(&mut self, change: &Change, sender: &Sender, check_versions: bool) -> Result<(), Refusal> {
        let version = Version(sender.participant.0, change.action);
        apply_change(&mut self.session, self.doc, &mut self.ids, &mut self.versions, &self.media, change, version, check_versions)?;
        self.redacted |= change.label == APPLY_REDACTIONS;
        Ok(())
    }

    fn refusal(&self, refusal: Refusal, read_stamp: bool) -> Result<Outcome, Crash> {
        match refusal {
            Refusal::MissingMedia => Err(Crash),
            refusal => Ok(Outcome { effect: Effect::NoEffect { reason: refusal.reason() }, read_stamp }),
        }
    }
}

/// Whether the document must stay read-only in a live room.
fn read_only_of(session: &Session, doc: DocId, objects: Option<&Document>) -> Option<ReadOnly> {
    let opened = session.get(doc)?;
    let catalog = objects.and_then(|o| o.root().and_then(|root| o.try_get(root.num).ok()));
    let catalog_dict = catalog.as_deref().and_then(Object::as_dict);
    let needs_rendering = catalog_dict.and_then(|c| c.get(b"NeedsRendering")).is_some_and(|v| matches!(v, Object::Bool(true)));
    if opened.xfa.is_some() || needs_rendering {
        return Some(ReadOnly::DynamicXfa);
    }
    if opened.signatures.iter().any(|s| s.certify == Some(1)) || objects.is_some_and(|o| no_changes_certified(o, catalog_dict)) {
        return Some(ReadOnly::Certified);
    }
    None
}

/// Whether the catalog's `/Perms /DocMDP` signature allows no changes (`/P 1`, ISO 32000-2
/// 12.8.2.2), read from the file whether or not the signature checks out.
fn no_changes_certified(objects: &Document, catalog: Option<&pdfcraft_cos::Dict>) -> bool {
    let resolve = |o: &Object| -> Option<Object> {
        match o {
            Object::Ref(r) => objects.try_get(r.num).ok().map(|a| (*a).clone()),
            other => Some(other.clone()),
        }
    };
    let Some(perms) = catalog.and_then(|c| c.get(b"Perms")).and_then(resolve) else { return false };
    let Some(signature) = perms.as_dict().and_then(|p| p.get(b"DocMDP")).and_then(resolve) else { return false };
    let Some(references) = signature.as_dict().and_then(|s| s.get(b"Reference")).and_then(resolve) else { return false };
    references.as_array().into_iter().flatten().filter_map(resolve).any(|reference| {
        let Some(dict) = reference.as_dict() else { return false };
        if dict.name(b"TransformMethod") != Some(b"DocMDP".as_slice()) {
            return false;
        }
        // P defaults to 2 when the parameters leave it out.
        dict.get(b"TransformParams").and_then(resolve).and_then(|p| p.as_dict().and_then(|d| d.int(b"P"))) == Some(1)
    })
}

/// What an editor starts from besides the file: identities, versions and holds.
pub(crate) struct Restored {
    pub(crate) ids: IdTable,
    pub(crate) versions: Versions,
    pub(crate) holds: Holds,
    pub(crate) log_ms: i64,
    pub(crate) base: Arc<Vec<u8>>,
}
