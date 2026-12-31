//! Checkpoints: the agreed state written as a PDF the room stores, the same bytes on every
//! editor (D518).
//!
//! A checkpoint is the room's base file with one incremental update that holds every object
//! changed since that base, so it depends only on the base and the agreed objects, never on
//! when an editor joined or which checkpoint it loaded. After redactions the whole file is
//! written again instead, so the redacted text is nowhere in it; that file becomes the base
//! later checkpoints are written over. Dates and the file identifier come from the log: no
//! clock and no randomness.
//!
//! Beside the bytes goes the session data: the identities, versions and holds an editor
//! needs to carry on from the checkpoint.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::Stamp;
use collab_live::ids::LiveId;
use pdfcraft_cos::{Document, ObjRef, Object, PdfString, SaveOptions, pdf_date, reachable_objects, write_full, write_incremental};
use protocol::live::ParticipantNo;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::apply::{Versions, is_saved_index};
use crate::body::{Body, encode, sha256};
use crate::editor::{Restored, Snapshot};
use crate::entry::{FORMAT, Target, Version};
use crate::holds::{Holder, Holds};
use crate::ids::{IdTable, Stored};

/// The most session data a checkpoint may carry.
pub const MAX_SESSION_DATA: usize = 8 * 1024 * 1024;

/// A checkpoint ready to upload.
#[derive(Clone)]
pub struct CheckpointOut {
    pub bytes: Vec<u8>,
    pub session_data: Vec<u8>,
    pub sha256: [u8; 32],
    pub session_sha256: [u8; 32],
}

/// Why a checkpoint could not be written or read.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CheckpointError {
    #[error("the document is not open")]
    NoDocument,
    #[error("the checkpoint could not be written: {0}")]
    Write(String),
    #[error("the checkpoint's session data is {0} bytes, over the limit")]
    TooLarge(usize),
    #[error("the checkpoint's session data can't be used: {0}")]
    Malformed(&'static str),
    /// Live media is still a placeholder: the agreed state is not all here.
    #[error("live media is still missing")]
    MissingMedia,
}

/// The session data, as JSON.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionData {
    format: String,
    /// How much of the checkpoint is the file later checkpoints are written over.
    base_len: u64,
    ids: Stored,
    versions: Vec<(LiveId, Version)>,
    removed: Vec<LiveId>,
    holds: Vec<StoredHold>,
    log_ms: i64,
    /// The file was rewritten after a redaction: every later checkpoint is a rewrite too, so an
    /// editor that joins from it writes what the others do.
    #[serde(default)]
    rewritten: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredHold {
    target: Target,
    participant: u32,
    rank: u32,
    since: u64,
    at_ms: i64,
    last_ms: i64,
    kept_text: Option<String>,
}

/// The checkpoint of the agreed `state` at log position `at`, stamped `stamp` (the stamp of the
/// entry at `at`). `full` rewrites the whole file even without redactions (compaction).
pub fn write_checkpoint(state: &Snapshot, at: Seq, stamp: Stamp, full: bool) -> Result<CheckpointOut, CheckpointError> {
    let objects = state.objects.as_ref().ok_or(CheckpointError::NoDocument)?;
    if !state.missing.is_empty() {
        return Err(CheckpointError::MissingMedia);
    }
    let write = |e: pdfcraft_cos::CosError| CheckpointError::Write(e.to_string());
    let rewrite = full || state.redacted;
    // A rewrite depends only on the agreed objects, never on the file an editor started from.
    let mut seed = if rewrite { fingerprint(state).to_vec() } else { sha256(&state.base).to_vec() };
    seed.extend_from_slice(&at.0.to_be_bytes());
    let seed = sha256(&seed);
    let mut entropy = [0u8; 16];
    entropy.copy_from_slice(&seed[..16]);
    let opts = |dated: bool| SaveOptions {
        mod_date: dated.then(|| pdf_date(stamp.at_ms.div_euclid(1000))),
        // What nobody refers to any more stays, as it does in every editor: an Undo may refer to
        // it again.
        drop_unlinked: false,
        id_entropy: Some(entropy),
        ..SaveOptions::default()
    };
    let (bytes, ids, base_len) = if rewrite {
        let mut doc = objects.clone();
        set_id(&mut doc, &entropy);
        if doc.security().is_some() {
            spell_strings_alike(&mut doc);
        }
        keep_unlinked(&mut doc, state).map_err(write)?;
        let bytes = write_full(&doc, &opts(true)).map_err(write)?;
        let written = Document::open(Arc::new(bytes.clone())).map_err(write)?;
        // Walked from the trailer as written, the kept list included.
        let ids = state.ids.renumbered(&match_numbers(&doc, &written));
        let len = bytes.len();
        (bytes, ids, len)
    } else {
        let mut doc = Document::open(state.base.clone()).map_err(write)?;
        // The date goes only into an information dictionary the file already has: a new one
        // would be an object of this checkpoint alone, which an editor that opens the checkpoint
        // holds and one that kept editing does not, and their next new objects would part.
        let dated = doc.trailer().get(b"Info").is_some();
        doc.overlay_changes_from(&without_saved_index(objects, &doc)).map_err(write)?;
        set_id(&mut doc, &entropy);
        (write_incremental(&doc, &opts(dated)).map_err(write)?, state.ids.clone(), state.base.len())
    };
    let data = SessionData {
        format: FORMAT.to_owned(),
        base_len: base_len as u64,
        ids: ids.stored(),
        versions: state.versions.of.iter().map(|(id, v)| (*id, *v)).collect(),
        removed: state.versions.removed.iter().copied().collect(),
        holds: state
            .holds
            .held
            .iter()
            .map(|(target, h)| StoredHold {
                target: *target,
                participant: h.participant.0,
                rank: h.rank,
                since: h.since.0,
                at_ms: h.at_ms,
                last_ms: h.last_ms,
                kept_text: h.kept_text.clone(),
            })
            .collect(),
        log_ms: state.log_ms,
        rewritten: rewrite,
    };
    let session_data = serde_json::to_vec(&data).map_err(|e| CheckpointError::Write(e.to_string()))?;
    if session_data.len() > MAX_SESSION_DATA {
        return Err(CheckpointError::TooLarge(session_data.len()));
    }
    Ok(CheckpointOut { sha256: sha256(&bytes), session_sha256: sha256(&session_data), bytes, session_data })
}

/// What an editor opening the checkpoint `bytes` starts from, from its session data.
pub(crate) fn read_session_data(bytes: &Arc<Vec<u8>>, session_data: &[u8]) -> Result<Restored, CheckpointError> {
    if session_data.len() > MAX_SESSION_DATA {
        return Err(CheckpointError::TooLarge(session_data.len()));
    }
    let data: SessionData = serde_json::from_slice(session_data).map_err(|_| CheckpointError::Malformed("not session data"))?;
    if data.format != FORMAT {
        return Err(CheckpointError::Malformed("another format"));
    }
    let base_len =
        usize::try_from(data.base_len).ok().filter(|&n| n > 0 && n <= bytes.len()).ok_or(CheckpointError::Malformed("the base is out of place"))?;
    let base = if base_len == bytes.len() { bytes.clone() } else { Arc::new(bytes[..base_len].to_vec()) };
    let ids = IdTable::from_stored(data.ids).map_err(|_| CheckpointError::Malformed("the identities"))?;
    let versions = Versions { of: data.versions.into_iter().collect(), removed: data.removed.into_iter().collect() };
    let mut holds = Holds::default();
    for h in data.holds {
        let holder = Holder {
            participant: ParticipantNo(h.participant),
            rank: h.rank,
            since: Seq(h.since),
            at_ms: h.at_ms,
            last_ms: h.last_ms,
            kept_text: h.kept_text,
        };
        if holds.held.insert(h.target, holder).is_some() {
            return Err(CheckpointError::Malformed("a target is held twice"));
        }
    }
    Ok(Restored { ids, versions, holds, log_ms: data.log_ms, base, redacted: data.rewritten })
}

/// The digest editors compare to know they agree: every object changed since the base, by
/// identity, with its version and canonical body (strings however spelled), and every object removed. An object nothing
/// refers to any more counts as absent, as a full rewrite leaves it out.
pub fn fingerprint(state: &Snapshot) -> [u8; 32] {
    let reachable = state.objects.as_ref().and_then(linked_objects).unwrap_or_default();
    let mut out = Vec::new();
    for (id, version) in &state.versions.of {
        let object =
            state.ids.num_of(*id).filter(|r| reachable.contains(&r.num)).zip(state.objects.as_ref()).and_then(|(r, doc)| doc.try_get(r.num).ok());
        let body = object.and_then(|o| encode(&o, &state.ids).ok()).map(Body::unspelled);
        let item = serde_json::to_vec(&(id, version, body)).unwrap_or_default();

        out.extend_from_slice(&(item.len() as u64).to_be_bytes());
        out.extend_from_slice(&item);
    }
    out.extend_from_slice(b"removed");
    for id in &state.versions.removed {
        out.extend_from_slice(&serde_json::to_vec(id).unwrap_or_default());
    }
    sha256(&out)
}

/// Spell every string of the encrypted `doc` in hexadecimal before a full rewrite. A save
/// encrypts each string of an object standing alone, which spells it in hexadecimal, but not
/// those of the objects it packs into object streams: they keep the spelling the editor holds,
/// which differs between one that kept editing and one that opened a save.
fn spell_strings_alike(doc: &mut Document) {
    for num in doc.object_numbers() {
        let Ok(object) = doc.try_get(num) else { continue };
        let mut spelled = (*object).clone();
        if spell_in_hex(&mut spelled) {
            doc.set(ObjRef::new(num, doc.generation(num)), spelled);
        }
    }
}

/// Spell the strings in `object` in hexadecimal; whether any was spelled otherwise.
fn spell_in_hex(object: &mut Object) -> bool {
    let dict = match object {
        Object::String(string) => return !std::mem::replace(&mut string.hex, true),
        Object::Array(items) => return items.iter_mut().fold(false, |changed, item| spell_in_hex(item) | changed),
        Object::Dict(dict) => dict,
        Object::Stream(stream) => &mut stream.dict,
        _ => return false,
    };
    let keys: Vec<_> = dict.iter().map(|(key, _)| key.clone()).collect();
    keys.iter().fold(false, |changed, key| dict.get_mut(key).is_some_and(spell_in_hex) | changed)
}

/// The trailer entry that keeps, in a rewrite, the objects the log changed that nothing refers to
/// now (an Undo took them out of their lists): a Redo may refer to them again, in every editor,
/// including one that joins from the rewrite (review I7).
const KEPT_KEY: &[u8] = b"PdfCraftKept";

/// Name in `doc`'s trailer, under [`KEPT_KEY`], every object the log changed and nothing refers
/// to, in number order; an older list is replaced.
fn keep_unlinked(doc: &mut Document, state: &Snapshot) -> Result<(), pdfcraft_cos::CosError> {
    doc.trailer_mut().remove(KEPT_KEY);
    let reachable = reachable_objects(doc)?;
    let mut kept: Vec<ObjRef> = state
        .versions
        .of
        .keys()
        .filter(|id| !state.versions.removed(**id))
        .filter_map(|id| state.ids.num_of(*id))
        .filter(|r| !reachable.contains(&r.num) && doc.try_get(r.num).is_ok())
        .collect();
    kept.sort_unstable_by_key(|r| r.num);
    kept.dedup_by_key(|r| r.num);
    if !kept.is_empty() {
        doc.trailer_mut().set(KEPT_KEY.to_vec(), Object::Array(kept.into_iter().map(Object::Ref).collect()));
    }
    Ok(())
}

/// The objects a full save reaches from the document's own entries, leaving out what only
/// [`KEPT_KEY`] keeps: an unlinked object counts as absent however the editor came by it.
fn linked_objects(doc: &Document) -> Option<std::collections::HashSet<u32>> {
    if doc.trailer().get(KEPT_KEY).is_none() {
        return reachable_objects(doc).ok();
    }
    let mut doc = doc.clone();
    doc.trailer_mut().remove(KEPT_KEY);
    reachable_objects(&doc).ok()
}

/// `objects` without the cross-reference stream a checkpoint's save wrote, and with `base`'s
/// trailer size: an editor that opened a checkpoint holds that index, and a trailer size that
/// counts it, where an editor that kept editing holds neither. Neither is a change of the log's,
/// so neither goes into a later checkpoint or moves its numbers. The base's own indexes stay as
/// they are: a signed revision must not change.
fn without_saved_index(objects: &Document, base: &Document) -> Document {
    let size = base.trailer().int(b"Size").map_or(0, |n| n.clamp(0, i64::from(u32::MAX)) as u32);
    let mut out = objects.clone();
    out.trailer_mut().set(b"Size".to_vec(), Object::Int(i64::from(size)));
    for num in objects.object_numbers() {
        if is_saved_index(objects, num, size) {
            out.free(ObjRef::new(num, objects.generation(num)));
        }
    }
    out
}

/// The file identifier: the base's first string, which an encrypted file's key comes from, and
/// a second one from the base and the log position.
fn set_id(doc: &mut Document, entropy: &[u8; 16]) {
    let fresh = Object::String(PdfString { bytes: entropy.to_vec(), hex: true });
    let first = match doc.trailer().get(b"ID") {
        Some(Object::Array(pair)) => pair.first().filter(|s| matches!(s, Object::String(_))).cloned(),
        _ => None,
    };
    let first = first.unwrap_or_else(|| fresh.clone());
    doc.trailer_mut().set(b"ID".to_vec(), Object::Array(vec![first, fresh]));
}

/// The number each object of `old` has in `written`, its full rewrite: both are walked from the
/// trailer together, and a reference in one stands where the other has its renumbered one.
fn match_numbers(old: &Document, written: &Document) -> BTreeMap<u32, u32> {
    let mut moved = BTreeMap::new();
    let mut queue = VecDeque::new();
    for key in [&b"Root"[..], b"Info", KEPT_KEY] {
        if let (Some(a), Some(b)) = (old.trailer().get(key), written.trailer().get(key)) {
            pair(a, b, &mut moved, &mut queue);
        }
    }
    while let Some((a, b)) = queue.pop_front() {
        if let (Ok(x), Ok(y)) = (old.try_get(a), written.try_get(b)) {
            pair(&x, &y, &mut moved, &mut queue);
        }
    }
    moved
}

fn pair(x: &Object, y: &Object, moved: &mut BTreeMap<u32, u32>, queue: &mut VecDeque<(u32, u32)>) {
    match (x, y) {
        (Object::Ref(a), Object::Ref(b)) => {
            if let std::collections::btree_map::Entry::Vacant(slot) = moved.entry(a.num) {
                slot.insert(b.num);
                queue.push_back((a.num, b.num));
            }
        }
        (Object::Array(p), Object::Array(q)) => {
            for (a, b) in p.iter().zip(q) {
                pair(a, b, moved, queue);
            }
        }
        _ => {
            if let (Some(p), Some(q)) = (x.as_dict(), y.as_dict()) {
                for (key, a) in p.iter() {
                    if let Some(b) = q.get(key) {
                        pair(a, b, moved, queue);
                    }
                }
            }
        }
    }
}
