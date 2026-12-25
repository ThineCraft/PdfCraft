//! PdfCraft's editor in a live room: it runs a person's edit without keeping it, sends what the
//! edit changed, and applies every change, its own included, in the room's order.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use collab_live::client::{Crash, Effect, EntryView, LiveEditor, Outcome};
use collab_live::ids::{IdMaker, LiveId};
use pdfcraft_cos::{Document, Object, Stream};
use pdfcraft_engine::{DocId, Edit, EditError, RefreshScope, Session, Stamp, StampSource};
use protocol::live::ParticipantNo;
use thiserror::Error;

use crate::apply::{Refusal, Versions, apply_change, kept_text, size_of};
use crate::body::{INLINE_STREAM_MAX, PLACEHOLDER_KEY, PLACEHOLDER_LEN_KEY, encode, placeholder_of, sha256};
use crate::calc::calculated;
use crate::diff::{DiffError, diff};
use crate::entry::{Entry, EntryError, Target, Version, parse, write};
use crate::holds::{Holds, Sender, Verdict};
use crate::ids::{IdTable, comment_name};
use crate::media::{MAX_MEDIA_BYTES, MediaStore};
use crate::routes::{Route, route_edit};
use crate::undo::{Done, Kind, PersonalHistory, Plan, UndoReport};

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
    /// Live media over [`MAX_MEDIA_BYTES`].
    #[error("Files over 32 MB can't be added while editing together.")]
    TooLarge,
}

/// What Undo or Redo found.
#[derive(Debug)]
pub enum Undo {
    /// Nothing of this person's to take back.
    Nothing,
    /// Nothing can go back now: someone else holds or changed what the action touched.
    Refused {
        left: usize,
    },
    Ready {
        prepared: Prepared,
        report: UndoReport,
    },
}

/// Why arrived media was not used.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("the media does not match its hash")]
    Mismatch,
    #[error(transparent)]
    Edit(#[from] EditError),
}

/// A change ready to send: the payload, and the live media its bodies name (D520), to upload
/// first.
pub struct Prepared {
    pub payload: String,
    pub media: Vec<[u8; 32]>,
    /// A document step, shown once the room has put it in order (D511).
    pub step: bool,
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

/// A payload holds people's text: Debug gives its length only.
impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared").field("payload_len", &self.payload.len()).field("media", &self.media.len()).field("step", &self.step).finish()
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

/// What kind of thing someone holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldKind {
    Comment,
    Field,
    Page,
    Document,
}

/// Something another person holds, and where it is: page (from 0) and, for a comment or field,
/// its rectangle in PDF user space.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldPlace {
    pub participant: u32,
    pub kind: HeldKind,
    pub page: usize,
    pub rect: Option<[f64; 4]>,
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
    /// Live media shown as placeholders: no checkpoint until it arrives.
    pub(crate) missing: Vec<[u8; 32]>,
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
    /// The lowest identity counter still free for this person: past every one the log shows
    /// them adding, so an editor that loaded again never gives one out twice (review I5).
    id_floor: u32,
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
    /// The trailer size of `base`: where objects of the log and of checkpoint saves start.
    saved_from: u32,
    base: Arc<Vec<u8>>,
    redacted: bool,
    history: PersonalHistory,
    /// Own actions sent as an Undo or a Redo, by action number.
    kinds: HashMap<u64, Kind>,
    /// Moves with every change to the shown copy ([`Self::changes`]).
    changes: u64,
}

/// The label of the one change whose checkpoint must rewrite the file.
const APPLY_REDACTIONS: &str = "Apply redactions";

impl PdfLiveEditor {
    /// The room's base PDF, opened in `session` as `name`. `document` names the room's document in
    /// comment names.
    pub fn open(session: Session, name: &str, bytes: Arc<Vec<u8>>, document: &str) -> Result<Self, EditError> {
        Self::open_with(session, name, bytes.clone(), document, |objects| {
            let ids = objects.map(IdTable::from_base).unwrap_or_default();
            Ok(Restored { ids, versions: Versions::default(), holds: Holds::default(), log_ms: 0, base: bytes, redacted: false })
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
        let Restored { ids, versions, holds, log_ms, base, redacted } = state(objects.as_ref())?;
        let clock = Arc::new(Mutex::new(Clock { document: document.to_owned(), now: 0, maker: None }));
        session.set_stamp_source(doc, Box::new(LiveStamps(clock.clone())));
        session.set_live_undo(doc, true);
        // Only the room changes it: a screen path that commits straight to the session would
        // change this person's copy and nobody else's (review C2).
        session.set_live_only(doc, true);
        let read_only = read_only_of(&session, doc, objects.as_ref());
        Ok(Self {
            session,
            doc,
            ids,
            versions,
            clock,
            maker: None,
            id_floor: 0,
            next_action: 0,
            read_only,
            media: MediaStore::default(),
            holds,
            participant: None,
            rank: None,
            log_ms,
            notices: Vec::new(),
            saved_from: size_of(&base),
            base,
            redacted,
            history: PersonalHistory::default(),
            kinds: HashMap::new(),
            changes: 0,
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

    /// What this person holds now, to let go once they have been quiet a while (D514).
    pub fn own_holds(&self) -> Vec<Target> {
        let Some(me) = self.participant else { return Vec::new() };
        let now_ms = self.log_ms.max(self.clock.lock().unwrap_or_else(PoisonError::into_inner).now.saturating_mul(1000));
        self.holds.all(now_ms).filter(|(_, holder)| holder.participant == me).map(|(target, _)| *target).collect()
    }

    /// What others hold now, and where on the pages, for the screen to mark (D500). A hold
    /// lapses by the room's time or the clock set by [`Self::set_now`], whichever is later.
    pub fn held_places(&self) -> Vec<HeldPlace> {
        let Some(cos) = self.objects() else { return Vec::new() };
        let now_ms = self.log_ms.max(self.clock.lock().unwrap_or_else(PoisonError::into_inner).now.saturating_mul(1000));
        let pages = pdfcraft_annot::page_refs(&cos).unwrap_or_default();
        let resolve = |o: &Object| -> Option<Object> {
            match o {
                Object::Ref(r) => cos.try_get(r.num).ok().map(|a| (*a).clone()),
                other => Some(other.clone()),
            }
        };
        let number = |o: &Object| match o {
            Object::Int(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        };
        let rect_of = |num: u32| -> Option<[f64; 4]> {
            let object = cos.try_get(num).ok()?;
            let rect = object.as_dict()?.get(b"Rect").and_then(resolve)?;
            let Object::Array(values) = rect else { return None };
            let v: Vec<f64> = values.iter().filter_map(|o| resolve(o).as_ref().and_then(number)).collect();
            let [a, b, c, d] = v.as_slice() else { return None };
            Some([a.min(*c), b.min(*d), a.max(*c), b.max(*d)])
        };
        // The page whose /Annots lists object `num`.
        let page_listing = |num: u32| -> Option<usize> {
            pages.iter().position(|page| {
                let annots = cos.try_get(page.num).ok().and_then(|p| p.as_dict().and_then(|d| d.get(b"Annots")).and_then(resolve));
                matches!(annots, Some(Object::Array(items)) if items.iter().any(|i| matches!(i, Object::Ref(r) if r.num == num)))
            })
        };
        // A field's first widget: the field itself, or its first kid.
        let widget_of = |num: u32| -> Option<u32> {
            let object = cos.try_get(num).ok()?;
            let dict = object.as_dict()?;
            if dict.contains(b"Rect") {
                return Some(num);
            }
            match dict.get(b"Kids").and_then(resolve)? {
                Object::Array(kids) => kids.iter().find_map(|k| if let Object::Ref(r) = k { Some(r.num) } else { None }),
                _ => None,
            }
        };
        let me = self.participant.map(|p| p.0);
        let mut out = Vec::new();
        for (target, holder) in self.holds.all(now_ms) {
            if Some(holder.participant.0) == me {
                continue;
            }
            let participant = holder.participant.0;
            let place = match target {
                Target::Document => Some(HeldPlace { participant, kind: HeldKind::Document, page: 0, rect: None }),
                Target::Page(id) => self.ids.num_of(*id).and_then(|r| pages.iter().position(|p| p.num == r.num)).map(|page| HeldPlace {
                    participant,
                    kind: HeldKind::Page,
                    page,
                    rect: None,
                }),
                Target::Comment(id) => self.ids.num_of(*id).and_then(|r| {
                    let page = page_listing(r.num)?;
                    Some(HeldPlace { participant, kind: HeldKind::Comment, page, rect: rect_of(r.num) })
                }),
                Target::Field(id) => self.ids.num_of(*id).and_then(|r| widget_of(r.num)).and_then(|widget| {
                    let page = page_listing(widget)?;
                    Some(HeldPlace { participant, kind: HeldKind::Field, page, rect: rect_of(widget) })
                }),
            };
            out.extend(place);
        }
        out
    }

    /// Number this person's next actions from `floor` on, at the least: the web host passes its
    /// clock in milliseconds, so actions made before a reload and never sent stay apart from
    /// those made after it (a version is the participant and the action).
    pub fn set_action_floor(&mut self, floor: u64) {
        self.next_action = self.next_action.max(floor);
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    /// A count that moves whenever the shown copy changed: a change applied, a copy put back or
    /// media filled in. The screen draws its pages again when it moves.
    pub fn changes(&self) -> u64 {
        self.changes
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
        let too_large = match &edit {
            Edit::AddAttachment { bytes, .. } => bytes.len() > MAX_MEDIA_BYTES,
            Edit::AddImage { bytes, .. } => bytes.len() > MAX_MEDIA_BYTES,
            _ => false,
        };
        if too_large {
            return Err(PrepareError::TooLarge);
        }
        let floor = self.id_floor;
        let Some(maker) = self.maker.as_mut() else { return Err(PrepareError::NoPlace) };
        let changed = self.session.run_for_live(self.doc, edit)?;
        if changed.is_empty() {
            return Err(PrepareError::NoChange);
        }
        let objects = self.session.live_snapshot(self.doc).ok_or(PrepareError::NoChange)?;
        let action = self.next_action;
        let mut change =
            diff(&changed, &objects, &self.ids, &mut |count| fresh_ids(maker, floor, count), &self.versions, action, changed.label.as_str())?;
        // What the form calculated from this change goes with it as derived values, under no hold
        // (D516), so two people filling two fields don't collide on a total.
        let (roots, derived) = calculated(&objects, &self.ids, &change);
        let touched = change.set.iter().map(|s| s.id).chain(change.add.iter().map(|a| a.id)).collect::<Vec<_>>();
        let calculated_count = touched.iter().filter(|id| derived.contains(id)).count();
        if calculated_count > 0 && calculated_count < touched.len() {
            let (calculated, own): (Vec<_>, Vec<_>) = std::mem::take(&mut change.set).into_iter().partition(|s| derived.contains(&s.id));
            change.set = own;
            change.derived = calculated;
            change.holds.retain(|t| !matches!(t, Target::Field(id) if roots.contains(id)));
        }
        let media = self.keep_media(&changed)?;
        self.next_action += 1;
        let document_wide = route == Route::Step || change.holds.contains(&Target::Document);
        let entry = if document_wide { Entry::Step(Change { holds: vec![Target::Document], ..change }) } else { Entry::Objects(change) };
        Ok(Prepared { payload: write(&entry)?, media, step: document_wide })
    }

    /// Keep the large stream data an edit made, to upload before its change; refused over
    /// [`MAX_MEDIA_BYTES`].
    fn keep_media(&mut self, changed: &pdfcraft_engine::ChangedObjects) -> Result<Vec<[u8; 32]>, PrepareError> {
        let large = changed.after.values().flatten().filter_map(|object| match &**object {
            Object::Stream(stream) if stream.raw.len() > INLINE_STREAM_MAX && placeholder_of(&stream.dict).is_none() => Some(stream),
            _ => None,
        });
        let large: Vec<&Stream> = large.collect();
        if large.iter().any(|s| s.raw.len() > MAX_MEDIA_BYTES) {
            return Err(PrepareError::TooLarge);
        }
        Ok(large.into_iter().map(|stream| self.media.insert(stream.raw.to_vec())).collect())
    }

    /// Take back this person's last action, as far as nobody else has changed or holds it
    /// since (D517). Nothing changes until the change is applied.
    pub fn undo(&mut self) -> Result<Undo, PrepareError> {
        self.undo_or_redo(false)
    }

    /// Do again what this person's last Undo took back.
    pub fn redo(&mut self) -> Result<Undo, PrepareError> {
        self.undo_or_redo(true)
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Run the form's calculations again, for the person who recalculates
    /// ([`crate::calc::should_recalculate`]): the change of what they derived, or `None` when
    /// nothing changes.
    pub fn recalculate(&mut self) -> Result<Option<Prepared>, PrepareError> {
        if self.read_only.is_some() {
            return Ok(None);
        }
        let names: Vec<String> = match self.session.get(self.doc) {
            Some(doc) => doc.calculation_order().fields.iter().map(|f| f.name.clone()).collect(),
            None => return Ok(None),
        };
        if names.is_empty() {
            return Ok(None);
        }
        let floor = self.id_floor;
        let Some(maker) = self.maker.as_mut() else { return Err(PrepareError::NoPlace) };
        let changed = self.session.run_for_live(self.doc, Edit::SetCalculationOrder { names })?;
        if changed.is_empty() {
            return Ok(None);
        }
        let objects = self.session.live_snapshot(self.doc).ok_or(PrepareError::NoChange)?;
        let action = self.next_action;
        let mut change = diff(&changed, &objects, &self.ids, &mut |count| fresh_ids(maker, floor, count), &self.versions, action, "Calculate")?;
        // Only what draws the calculated fields: the order itself stays as it is.
        let (_, derived) = calculated(&objects, &self.ids, &change);
        change.set.retain(|s| derived.contains(&s.id));
        change.add.retain(|a| derived.contains(&a.id));
        change.remove.retain(|r| derived.contains(&r.id));
        change.lists.clear();
        change.holds.clear();
        if change.set.is_empty() && change.add.is_empty() && change.remove.is_empty() {
            return Ok(None);
        }
        let media = self.keep_media(&changed)?;
        self.next_action += 1;
        Ok(Some(Prepared { payload: write(&Entry::Derived(change))?, media, step: false }))
    }

    /// The live media shown as placeholders, to fetch.
    pub fn missing_media(&self) -> Vec<[u8; 32]> {
        self.media.missing()
    }

    /// Live media fetched: the placeholders standing for it are filled in.
    pub fn media_arrived(&mut self, hash: [u8; 32], bytes: Vec<u8>) -> Result<(), MediaError> {
        if sha256(&bytes) != hash {
            return Err(MediaError::Mismatch);
        }
        let mut set = Vec::new();
        if let Some(objects) = self.session.live_snapshot(self.doc) {
            for id in self.versions.of.keys() {
                let Some(r) = self.ids.num_of(*id) else { continue };
                let Ok(object) = objects.try_get(r.num) else { continue };
                if let Object::Stream(stream) = &*object
                    && placeholder_of(&stream.dict).is_some_and(|(h, _)| h == hash)
                {
                    let mut dict = stream.dict.clone();
                    dict.remove(PLACEHOLDER_KEY);
                    dict.remove(PLACEHOLDER_LEN_KEY);
                    set.push((r, Object::Stream(Stream::from_raw(dict, bytes.clone()))));
                }
            }
        }
        self.media.insert(bytes);
        if !set.is_empty() {
            self.session.apply_objects(self.doc, set, Vec::new(), RefreshScope::Document)?;
            self.changes = self.changes.wrapping_add(1);
        }
        Ok(())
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
            missing: self.media.missing(),
        }
    }

    fn restore(&mut self, snapshot: &Snapshot) {
        if let Some(objects) = &snapshot.objects {
            // The copy was shown before, so it shows again.
            let _ = self.session.live_restore(self.doc, objects.clone(), RefreshScope::Document);
            self.changes = self.changes.wrapping_add(1);
        }
        self.ids = snapshot.ids.clone();
        self.versions = snapshot.versions.clone();
        self.holds = snapshot.holds.clone();
        self.log_ms = snapshot.log_ms;
        self.base = snapshot.base.clone();
        self.saved_from = size_of(&self.base);
        self.redacted = snapshot.redacted;
        self.media.set_missing(&snapshot.missing);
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
        // The room stamps this person's own entries with their rank (D501).
        if entry.own
            && let Some(rank) = entry.rank
        {
            self.rank = Some(rank);
        }
        let rank = entry.rank.or(if entry.own { self.rank } else { None }).unwrap_or(entry.participant.0);
        let sender = Sender { participant: entry.participant, rank };
        let applied = Ok(Outcome { effect: Effect::Applied, read_stamp });
        let refused = |refusal: Refusal| Ok(Outcome { effect: Effect::NoEffect { reason: refusal.reason() }, read_stamp });
        if entry.seq.is_some() {
            self.log_ms = at_ms;
            // New comments are dated by the room's time, never earlier (review I2).
            let mut clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
            clock.now = clock.now.max(at_ms.div_euclid(1000));
        }
        if Some(entry.participant) == self.participant {
            self.note_own(&entry_parsed);
        }
        // An own change in its place in the log goes into this person's Undo history.
        let recorded = entry.own && entry.seq.is_some();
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
                return match self.apply_with(&change, &sender, true, recorded.then_some(true)) {
                    Ok(()) => {
                        self.apply_derived(&change, &sender);
                        applied
                    }
                    Err(refusal) => self.refusal(refusal, read_stamp),
                };
            }
            // What calculations derived: no hold, the last one wins (D516).
            Entry::Derived(change) => {
                return match self.apply_with(&change, &sender, false, None) {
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
        if let Err(refusal) = self.apply_with(&change, &sender, losers.is_empty(), recorded.then_some(false)) {
            return self.refusal(refusal, read_stamp);
        }
        self.apply_derived(&change, &sender);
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

/// `count` new identities from `maker`, none below `floor`.
fn fresh_ids(maker: &mut IdMaker, floor: u32, count: u32) -> Result<LiveId, collab_live::ids::IdError> {
    let first = maker.take(count)?;
    if first.1 >= floor {
        return Ok(first);
    }
    let skip = floor.saturating_sub(first.1.saturating_add(count));
    if skip > 0 {
        maker.take(skip)?;
    }
    maker.take(count)
}

impl PdfLiveEditor {
    /// Keep this person's numbers past an entry of theirs in the log: their actions and the
    /// identities they added (review I5).
    fn note_own(&mut self, entry: &Entry) {
        let (Entry::Objects(change) | Entry::Step(change) | Entry::Derived(change)) = entry else { return };
        self.next_action = self.next_action.max(change.action.saturating_add(1));
        let me = self.participant.map(|p| p.0);
        for add in &change.add {
            if Some(add.id.0) == me {
                self.id_floor = self.id_floor.max(add.id.1.saturating_add(1));
            }
        }
    }

    /// The values the form calculated from `change`: no hold, no version check, not in the
    /// Undo history; a refusal (an object gone since) leaves the rest as it is.
    fn apply_derived(&mut self, change: &Change, sender: &Sender) {
        if change.derived.is_empty() {
            return;
        }
        let derived = Change { action: change.action, label: change.label.clone(), set: change.derived.clone(), ..Change::default() };
        let _ = self.apply_with(&derived, sender, false, None);
    }

    /// Apply `change` from `sender`. With `record` (whether it is a step), it is this person's
    /// own change in its place in the log, and goes into their Undo history.
    fn apply_with(&mut self, change: &Change, sender: &Sender, check_versions: bool, record: Option<bool>) -> Result<(), Refusal> {
        let version = Version(sender.participant.0, change.action);
        let before = record.map(|_| self.before(change));
        apply_change(&mut self.session, self.doc, &mut self.ids, &mut self.versions, &self.media, change, version, check_versions, self.saved_from)?;
        self.changes = self.changes.wrapping_add(1);
        self.redacted |= change.label == APPLY_REDACTIONS;
        if let (Some(step), Some(sets)) = (record, before) {
            let bytes = sets.iter().map(|(_, _, body)| serde_json::to_vec(body).map_or(0, |b| b.len())).sum::<usize>()
                + change.lists.len() * 64
                + change.add.len() * 32;
            let done = Done {
                label: change.label.clone(),
                step,
                version,
                targets: change.holds.clone(),
                sets,
                adds: change.add.iter().map(|a| a.id).collect(),
                lists: change.lists.clone(),
                bytes,
            };
            let kind = self.kinds.remove(&change.action).unwrap_or(Kind::New);
            self.history.record(done, kind);
        }
        Ok(())
    }

    /// The objects `change` sets, as they are before it: their versions and bodies. Large
    /// stream data is kept as live media, so an Undo can send it again.
    fn before(&mut self, change: &Change) -> Vec<(LiveId, Version, crate::body::Body)> {
        let Some(objects) = self.session.live_snapshot(self.doc) else { return Vec::new() };
        let mut out = Vec::new();
        for set in &change.set {
            let Some(object) = self.ids.num_of(set.id).and_then(|r| objects.try_get(r.num).ok()) else { continue };
            if let Object::Stream(stream) = &*object
                && stream.raw.len() > INLINE_STREAM_MAX
            {
                self.media.insert(stream.raw.to_vec());
            }
            if let Ok(body) = encode(&object, &self.ids) {
                out.push((set.id, self.versions.of(set.id), body));
            }
        }
        out
    }

    fn undo_or_redo(&mut self, redo: bool) -> Result<Undo, PrepareError> {
        if let Some(why) = self.read_only {
            return Err(PrepareError::ReadOnly(why));
        }
        let Some(me) = self.participant else { return Err(PrepareError::NoPlace) };
        let rank = self.rank.unwrap_or(me.0);
        let action = self.next_action;
        match self.history.plan(redo, &self.versions, &self.holds, (me.0, rank), self.log_ms, action) {
            Plan::Nothing => Ok(Undo::Nothing),
            Plan::Refused { left, .. } => Ok(Undo::Refused { left }),
            Plan::Ready { change, report, step } => {
                self.next_action += 1;
                self.kinds.insert(action, if redo { Kind::Redo } else { Kind::Undo });
                let media = change.set.iter().flat_map(|s| s.body.media()).collect();
                let entry = if step { Entry::Step(change) } else { Entry::Objects(change) };
                Ok(Undo::Ready { prepared: Prepared { payload: write(&entry)?, media, step }, report })
            }
        }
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
    /// The checkpoint was a rewrite: later ones are rewrites too.
    pub(crate) redacted: bool,
}
