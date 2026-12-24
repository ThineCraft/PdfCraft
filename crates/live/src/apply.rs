//! Applying a change to an editor's copy: all of it or none of it (D490), the same way on every
//! editor, the author's own included (D530).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use collab_live::ids::LiveId;
use pdfcraft_cos::{Document, ObjRef, Object};
use pdfcraft_engine::{DocId, RefreshScope, Session};
use serde::Serialize;

use crate::body::{Body, BodyError, MediaSource, decode};
use crate::entry::{Change, Target, Version};
use crate::ids::IdTable;
use crate::lists;

/// Which change last made each object what it is, and the objects removed since the base.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Versions {
    pub(crate) of: BTreeMap<LiveId, Version>,
    pub(crate) removed: BTreeSet<LiveId>,
}

impl Versions {
    /// The version `id` is at: [`Version::BASE`] until a change sets it.
    pub fn of(&self, id: LiveId) -> Version {
        self.of.get(&id).copied().unwrap_or(Version::BASE)
    }

    /// Whether a change removed `id`.
    pub fn removed(&self, id: LiveId) -> bool {
        self.removed.contains(&id)
    }
}

/// Why a change did nothing, the same on every editor. Written as the outcome's reason (JSON),
/// which the editor's seat turns into a notice for the person who made the change.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum Refusal {
    /// It is not a `pdfcraft/1` change this editor understands.
    Malformed,
    /// Something it changes was deleted first; `kept_text` is what the person typed, to copy.
    Gone { kept_text: Option<String> },
    /// Someone else changed the same object first (D509).
    Stale { kept_text: Option<String> },
    /// Someone else is editing it (D500): participant `by`.
    Held { by: u32, kept_text: Option<String> },
    /// A document step waits until these participants let go of what they hold (D511).
    Waiting { by: Vec<u32> },
    /// The page it goes on was deleted first.
    PageDeleted { kept_text: Option<String> },
    /// The engine could not show the result.
    Invalid,
    /// Stream data it names is not here yet: the editor stops and loads again (D520).
    MissingMedia,
}

/// The text a person typed stays out of debug output: its length only.
impl std::fmt::Debug for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kept = |kept: &Option<String>| kept.as_ref().map(String::len);
        match self {
            Refusal::Malformed => f.write_str("Malformed"),
            Refusal::Gone { kept_text } => f.debug_struct("Gone").field("kept_len", &kept(kept_text)).finish(),
            Refusal::Stale { kept_text } => f.debug_struct("Stale").field("kept_len", &kept(kept_text)).finish(),
            Refusal::Held { by, kept_text } => f.debug_struct("Held").field("by", by).field("kept_len", &kept(kept_text)).finish(),
            Refusal::Waiting { by } => f.debug_struct("Waiting").field("by", by).finish(),
            Refusal::PageDeleted { kept_text } => f.debug_struct("PageDeleted").field("kept_len", &kept(kept_text)).finish(),
            Refusal::Invalid => f.write_str("Invalid"),
            Refusal::MissingMedia => f.write_str("MissingMedia"),
        }
    }
}

impl Refusal {
    pub fn reason(&self) -> String {
        // A tag and an optional string: serialising cannot fail.
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The trailer `/Size` of the file checkpoints are written over: an object numbered from here on
/// came from the log or from a checkpoint's save.
pub(crate) fn size_of(base: &Arc<Vec<u8>>) -> u32 {
    Document::open(base.clone()).ok().and_then(|doc| doc.trailer().int(b"Size")).map_or(0, |n| n.clamp(0, i64::from(u32::MAX)) as u32)
}

/// Whether object `num` of `cos` is a cross-reference stream a checkpoint's save wrote: one
/// numbered from `saved_from`, the base file's size, on. The base's own stay as objects.
pub(crate) fn is_saved_index(cos: &Document, num: u32, saved_from: u32) -> bool {
    num >= saved_from
        && cos.try_get(num).is_ok_and(
            |object| matches!(&*object, Object::Stream(stream) if stream.dict.get(b"Type").and_then(Object::as_name) == Some(&b"XRef"[..])),
        )
}

/// Where numbers for objects added from the room start: past every object `cos` holds or has
/// changed, leaving out a checkpoint's own index. An editor that opened a checkpoint holds it and
/// one that kept editing does not, and both must number the next objects alike.
fn next_number(cos: &Document, saved_from: u32) -> u32 {
    let held = cos.object_numbers().into_iter().rev().find(|&num| !is_saved_index(cos, num, saved_from)).unwrap_or(0);
    let changed = cos.modified_objects().last().copied().unwrap_or(0);
    held.max(changed).saturating_add(1)
}

/// Apply `change`, made as `version`, to document `doc` of `session`. With `check_versions`
/// off, what it sets replaces whatever is there: a race the change won, or a derived value.
/// `saved_from` is the size of the file checkpoints are written over ([`size_of`]).
#[allow(clippy::too_many_arguments)]
pub fn apply_change(
    session: &mut Session,
    doc: DocId,
    ids: &mut IdTable,
    versions: &mut Versions,
    media: &dyn MediaSource,
    change: &Change,
    version: Version,
    check_versions: bool,
    saved_from: u32,
) -> Result<(), Refusal> {
    let cos = session.live_snapshot(doc).ok_or(Refusal::Invalid)?;
    let current = |id: LiveId| -> Option<(ObjRef, Object)> {
        if versions.removed(id) {
            return None;
        }
        let reference = ids.num_of(id)?;
        let object = cos.try_get(reference.num).ok()?;
        (!matches!(*object, Object::Null)).then(|| (ObjRef::new(reference.num, cos.generation(reference.num)), (*object).clone()))
    };
    let kept = || kept_text(change);
    // Every check first: a change that can't apply in full applies not at all.
    for (id, base) in change.set.iter().map(|s| (s.id, s.base)).chain(change.remove.iter().map(|r| (r.id, r.base))) {
        if current(id).is_none() {
            return Err(Refusal::Gone { kept_text: kept() });
        }
        if check_versions && versions.of(id) != base {
            return Err(Refusal::Stale { kept_text: kept() });
        }
    }
    for list in &change.lists {
        if current(list.owner).is_none() {
            // Only a page has `/Annots`.
            if list.path.len() == 1 && list.path[0].0 == b"Annots" {
                return Err(Refusal::PageDeleted { kept_text: kept() });
            }
            return Err(Refusal::Gone { kept_text: kept() });
        }
    }
    let mut next_ids = ids.clone();
    let mut next = next_number(&cos, saved_from);
    for added in &change.add {
        if ids.num_of(added.id).is_some() || versions.removed(added.id) || added.id.0 == 0 {
            return Err(Refusal::Malformed);
        }
        next_ids.assign(added.id, next);
        next = next.checked_add(1).ok_or(Refusal::Invalid)?;
    }
    let decoded = |body: &Body| decode(body, &next_ids, media).map_err(refusal_of);
    let mut out: BTreeMap<ObjRef, Object> = BTreeMap::new();
    for added in &change.add {
        let reference = next_ids.num_of(added.id).ok_or(Refusal::Invalid)?;
        out.insert(reference, decoded(&added.body)?);
    }
    for set in &change.set {
        let (reference, now) = current(set.id).ok_or(Refusal::Invalid)?;
        let mut object = decoded(&set.body)?;
        // The body comes without its merged lists: they stay as they are here.
        for path in lists::list_paths(&now) {
            if lists::refs_at(&object, &path).is_some_and(|items| items.is_empty())
                && let Some(items) = lists::refs_at(&now, &path)
            {
                lists::put_at(&mut object, &path, items);
            }
        }
        out.insert(reference, object);
    }
    for list in &change.lists {
        let (reference, now) = current(list.owner).ok_or(Refusal::Invalid)?;
        let mut object = out.remove(&reference).unwrap_or(now);
        let path = lists::from_text(&object, &list.path).ok_or(Refusal::Malformed)?;
        let items = lists::refs_at(&object, &path).ok_or(Refusal::Malformed)?;
        let mut order: Vec<LiveId> = items.iter().filter_map(|r| next_ids.id_of(*r)).collect();
        if let crate::entry::ListOp::Insert { item, .. } | crate::entry::ListOp::Append { item } = &list.op
            && next_ids.num_of(*item).is_none()
        {
            return Err(Refusal::Gone { kept_text: kept() });
        }
        lists::apply(&mut order, &list.op);
        let refs: Vec<ObjRef> = order.iter().filter_map(|id| next_ids.num_of(*id)).collect();
        lists::put_at(&mut object, &path, refs);
        out.insert(reference, object);
    }
    // A comment for a page someone deleted first goes nowhere: it does nothing, and the person
    // keeps their text.
    let pages = pdfcraft_annot::page_refs(&cos).unwrap_or_default();
    let on_a_page = |r: ObjRef| pages.iter().any(|p| p.num == r.num);
    for (reference, object) in &out {
        let Some(dict) = object.as_dict() else { continue };
        let is_page = dict.name(b"Type") == Some(b"Page".as_slice());
        let lost = if is_page {
            !on_a_page(*reference) && change.lists.iter().any(|l| next_ids.num_of(l.owner) == Some(*reference))
        } else {
            dict.reference(b"P").is_some_and(|p| !on_a_page(p))
        };
        if lost {
            return Err(Refusal::PageDeleted { kept_text: kept() });
        }
    }
    let mut remove = Vec::new();
    for removed in &change.remove {
        let (reference, _) = current(removed.id).ok_or(Refusal::Invalid)?;
        out.remove(&reference);
        remove.push(reference);
    }
    let scope = scope_of(change, &cos, &next_ids, &out);
    session.apply_objects(doc, out.into_iter().collect(), remove, scope).map_err(|_| Refusal::Invalid)?;
    *ids = next_ids;
    for id in change.set.iter().map(|s| s.id).chain(change.add.iter().map(|a| a.id)) {
        versions.of.insert(id, version);
    }
    for removed in &change.remove {
        versions.of.insert(removed.id, version);
        versions.removed.insert(removed.id);
    }
    Ok(())
}

fn refusal_of(error: BodyError) -> Refusal {
    match error {
        BodyError::MissingMedia(_) | BodyError::BadMedia => Refusal::MissingMedia,
        BodyError::UnknownIdentity(_) | BodyError::UnknownObject(_) => Refusal::Gone { kept_text: None },
        _ => Refusal::Malformed,
    }
}

/// What the screen reads again: one page's comments, the form, one page, or everything (D534).
fn scope_of(change: &Change, cos: &Document, ids: &IdTable, out: &BTreeMap<ObjRef, Object>) -> RefreshScope {
    let pages = pdfcraft_annot::page_refs(cos).unwrap_or_default();
    let page_of = |id: LiveId| ids.num_of(id).and_then(|r| pages.iter().position(|p| p.num == r.num));
    let kinds: BTreeSet<u8> = change
        .holds
        .iter()
        .map(|t| match t {
            Target::Comment(_) => 0,
            Target::Field(_) => 1,
            Target::Page(_) => 2,
            Target::Document => 3,
        })
        .collect();
    match kinds.iter().copied().collect::<Vec<_>>().as_slice() {
        [0] => {
            // The page a comment is on: its /P, or the page whose list it joins.
            let mut on: BTreeSet<usize> = BTreeSet::new();
            for list in &change.lists {
                if let Some(page) = page_of(list.owner) {
                    on.insert(page);
                }
            }
            for object in out.values() {
                if let Some(p) = object.as_dict().and_then(|d| d.reference(b"P"))
                    && let Some(page) = pages.iter().position(|q| q.num == p.num)
                {
                    on.insert(page);
                }
            }
            match on.iter().copied().collect::<Vec<_>>().as_slice() {
                [page] => RefreshScope::Comment { page: *page },
                _ => RefreshScope::Document,
            }
        }
        [1] => RefreshScope::Field,
        [2] => match change.holds.as_slice() {
            [Target::Page(id)] => page_of(*id).map_or(RefreshScope::Document, |page| RefreshScope::Page { page }),
            _ => RefreshScope::Document,
        },
        _ => RefreshScope::Document,
    }
}

/// What the person typed in the change, to offer back when it did nothing: a comment's text or
/// a field's value.
pub fn kept_text(change: &Change) -> Option<String> {
    let bodies = change.set.iter().map(|s| &s.body).chain(change.add.iter().map(|a| &a.body));
    for body in bodies {
        let Body::Dict(entries) = body else { continue };
        for (key, value) in entries {
            if matches!(key.0.as_slice(), b"Contents" | b"V")
                && let Body::Str(text) | Body::Hex(text) = value
            {
                return Some(pdf_text(&text.0));
            }
        }
    }
    None
}

/// A PDF text string: UTF-16BE after its byte order mark, else PDFDocEncoding (read as Latin-1,
/// which agrees on every printable character people type).
fn pdf_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    bytes.iter().map(|&b| char::from(b)).collect()
}
