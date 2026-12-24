//! From what an edit changed to the change that is sent: objects named by identity, with the
//! version each was at, merged lists as insertions and removals (D510), and the targets the
//! change holds (D500).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use collab_live::ids::{IdError, LiveId};
use pdfcraft_cos::{Document, ObjRef, Object};
use pdfcraft_engine::ChangedObjects;
use thiserror::Error;

use crate::apply::Versions;
use crate::body::{BodyError, encode};
use crate::entry::{AddObject, Change, ListChange, RemoveObject, SetObject, Target};
use crate::ids::IdTable;
use crate::lists;

/// Why an edit can't be sent.
#[derive(Debug, Error)]
pub enum DiffError {
    /// The edit changed the trailer (encryption, the document's ids): not shared while editing
    /// together.
    #[error("the edit changes the file's trailer")]
    TrailerChanged,
    /// An object the edit changed has no identity, which a consistent editor never meets.
    #[error("an object the edit changed has no identity")]
    NoIdentity,
    #[error("no identities left: {0}")]
    Ids(#[from] IdError),
    #[error(transparent)]
    Body(#[from] BodyError),
}

/// The change `changed` makes to `doc` (the state the edit ran on), as `action` number `action`
/// labelled `label`. New objects get consecutive identities from `new_ids` (a count in, the
/// first of that many out): the live client's allocator, which survives the editor loading again.
pub fn diff(
    changed: &ChangedObjects,
    doc: &Document,
    ids: &IdTable,
    new_ids: &mut dyn FnMut(u32) -> Result<LiveId, IdError>,
    versions: &Versions,
    action: u64,
    label: &str,
) -> Result<Change, DiffError> {
    if changed.trailer_changed {
        return Err(DiffError::TrailerChanged);
    }
    // New objects, in number order, get consecutive identities; bodies name them by those.
    let added: Vec<ObjRef> =
        changed.after.iter().filter(|(r, after)| after.is_some() && !matches!(changed.before.get(r), Some(Some(_)))).map(|(r, _)| *r).collect();
    let mut local = ids.clone();
    if !added.is_empty() {
        let count = u32::try_from(added.len()).map_err(|_| IdError::Exhausted)?;
        let first = new_ids(count)?;
        for (offset, reference) in (0u32..).zip(&added) {
            local.assign(LiveId(first.0, first.1 + offset), reference.num);
        }
    }
    let id = |r: ObjRef| local.id_of(r).ok_or(DiffError::NoIdentity);
    let mut change = Change {
        action,
        label: label.to_owned(),
        holds: Vec::new(),
        set: Vec::new(),
        add: Vec::new(),
        remove: Vec::new(),
        lists: Vec::new(),
        derived: Vec::new(),
    };
    for reference in &added {
        let Some(Some(object)) = changed.after.get(reference) else { continue };
        change.add.push(AddObject { id: id(*reference)?, body: encode(object, &local)? });
    }
    for (reference, after) in &changed.after {
        let before = changed.before.get(reference).cloned().flatten();
        // A freed object reads as null.
        let after = after.as_ref().filter(|o| !matches!(***o, Object::Null));
        match (before, after) {
            (Some(_), None) => {
                let id = id(*reference)?;
                change.remove.push(RemoveObject { id, base: versions.of(id) });
            }
            (Some(before), Some(after)) => {
                let id = id(*reference)?;
                let mut paths = lists::list_paths(after);
                for path in lists::list_paths(&before) {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
                let mut stripped_before = (*before).clone();
                let mut stripped_after = (**after).clone();
                for path in &paths {
                    let (Some(old), Some(new)) = (lists::refs_at(&before, path), lists::refs_at(after, path)) else { continue };
                    let ops = lists::ops(&old, &new, &local).ok_or(DiffError::NoIdentity)?;
                    change.lists.extend(ops.into_iter().map(|op| ListChange { owner: id, path: lists::to_text(path), op }));
                    stripped_before = lists::without(&stripped_before, path);
                    stripped_after = lists::without(&stripped_after, path);
                }
                if stripped_before != stripped_after {
                    change.set.push(SetObject { id, base: versions.of(id), body: encode(&stripped_after, &local)? });
                }
            }
            _ => {}
        }
    }
    change.holds = holds(changed, doc, &local, &change);
    Ok(change)
}

/// The targets a change holds: the comments, fields and pages it touches, or the whole document
/// when it touches anything that belongs to none of them.
fn holds(changed: &ChangedObjects, doc: &Document, ids: &IdTable, change: &Change) -> Vec<Target> {
    let object = |r: ObjRef| -> Option<Arc<Object>> {
        match changed.after.get(&r) {
            Some(Some(o)) => Some(o.clone()),
            Some(None) => changed.before.get(&r).cloned().flatten(),
            None => doc.try_get(r.num).ok().filter(|o| !matches!(**o, Object::Null)),
        }
    };
    // Objects whose only change is to a merged list hold nothing of their own.
    let list_only: BTreeSet<LiveId> = change.lists.iter().map(|l| l.owner).collect::<BTreeSet<_>>();
    let set_ids: BTreeSet<LiveId> = change.set.iter().map(|s| s.id).collect();
    let mut targets = BTreeSet::new();
    let mut unplaced = Vec::new();
    // The form's own dictionary, its default fonts and the catalog's link to it: what adding a
    // field may make, part of a field change and of nothing else.
    let mut form_support = false;
    for reference in changed.after.keys() {
        let Some(id) = ids.id_of(*reference) else {
            targets.insert(Target::Document);
            continue;
        };
        if list_only.contains(&id) && !set_ids.contains(&id) {
            continue;
        }
        let Some(obj) = object(*reference) else { continue };
        let before = changed.before.get(reference).cloned().flatten();
        if is_form_dict(&obj) || before.is_some_and(|before| only_form_link_changed(&before, &obj)) {
            form_support = true;
            continue;
        }
        match classify(&obj, *reference, &object, ids) {
            Some(target) => {
                targets.insert(target);
            }
            None => unplaced.push(*reference),
        }
    }
    // What a merged list gains or loses is held as well: a comment taken off its page is that
    // comment's change, though its object stays.
    for list in &change.lists {
        let (crate::entry::ListOp::Insert { item, .. } | crate::entry::ListOp::Append { item } | crate::entry::ListOp::Remove { item }) = list.op;
        let found = ids.num_of(item).and_then(|r| object(r).map(|o| (r, o)));
        match found.and_then(|(r, obj)| classify(&obj, r, &object, ids)) {
            Some(target) => targets.insert(target),
            None => targets.insert(Target::Document),
        };
    }
    // A stream, font or other part belongs to what refers to it: a changed annotation or field
    // (its appearance), or a page (its contents and resources).
    if !unplaced.is_empty() {
        let owners = referrers(changed, doc, &object);
        for reference in unplaced {
            // Up through parts of parts to the first comment, field or page that holds them.
            let mut here = reference;
            let mut target = Some(Target::Document);
            for _ in 0..16 {
                let Some(owner) = owners.get(&here).copied() else { break };
                let Some(obj) = object(owner) else { break };
                if is_form_dict(&obj) {
                    form_support = true;
                    target = None;
                    break;
                }
                if let Some(found) = classify(&obj, owner, &object, ids) {
                    target = Some(found);
                    break;
                }
                here = owner;
            }
            targets.extend(target);
        }
    }
    if form_support && !targets.iter().any(|t| matches!(t, Target::Field(_))) {
        targets.insert(Target::Document);
    }
    if targets.contains(&Target::Document) {
        return vec![Target::Document];
    }
    targets.into_iter().collect()
}

/// What `obj` itself belongs to: a comment, a field or a page; `None` for a part of something
/// (a stream, a font, a dictionary it refers to).
fn classify(obj: &Object, reference: ObjRef, object: &dyn Fn(ObjRef) -> Option<Arc<Object>>, ids: &IdTable) -> Option<Target> {
    let dict = obj.as_dict()?;
    let id = ids.id_of(reference)?;
    let kind = dict.name(b"Type");
    if kind == Some(b"Page".as_slice()) {
        return Some(Target::Page(id));
    }
    let subtype = dict.name(b"Subtype");
    let is_annot = kind == Some(b"Annot".as_slice()) || (subtype.is_some() && dict.contains(b"Rect") && kind.is_none());
    let is_field = dict.contains(b"FT") || (kind.is_none() && dict.contains(b"T") && (dict.contains(b"Kids") || dict.contains(b"Parent")));
    if is_field || (is_annot && subtype == Some(b"Widget".as_slice())) {
        return Some(Target::Field(field_root(reference, object, ids)?));
    }
    if is_annot {
        if subtype == Some(b"Popup".as_slice())
            && let Some(parent) = dict.reference(b"Parent")
        {
            return Some(Target::Comment(ids.id_of(parent)?));
        }
        return Some(Target::Comment(id));
    }
    None
}

/// Whether `obj` is the interactive form's dictionary (`/AcroForm`), without XFA.
fn is_form_dict(obj: &Object) -> bool {
    obj.as_dict().is_some_and(|d| d.name(b"Type").is_none() && d.contains(b"Fields") && !d.contains(b"XFA") && !d.contains(b"FT"))
}

/// Whether the catalog `before` became `after` by gaining or changing its `/AcroForm` only.
fn only_form_link_changed(before: &Object, after: &Object) -> bool {
    let (Some(before), Some(after)) = (before.as_dict(), after.as_dict()) else { return false };
    if after.name(b"Type") != Some(b"Catalog".as_slice()) {
        return false;
    }
    let keys: BTreeSet<&[u8]> = before.iter().chain(after.iter()).map(|(k, _)| k.as_slice()).collect();
    keys.into_iter().all(|key| key == b"AcroForm" || before.get(key) == after.get(key))
}

/// The top field of the field or widget `reference`: fields nest through `/Parent`.
fn field_root(reference: ObjRef, object: &dyn Fn(ObjRef) -> Option<Arc<Object>>, ids: &IdTable) -> Option<LiveId> {
    let mut here = reference;
    for _ in 0..64 {
        let Some(parent) = object(here).and_then(|o| o.as_dict().and_then(|d| d.reference(b"Parent"))) else { break };
        // A page is not a field's parent; only fields are.
        if object(parent).and_then(|o| o.as_dict().and_then(|d| d.name(b"Type").map(<[u8]>::to_vec))).is_some() {
            break;
        }
        here = parent;
    }
    ids.id_of(here)
}

/// For each object the edit changed, an object that refers to it: first among the changed
/// objects, then the pages of `doc` (contents, resources, annotations' appearances).
fn referrers(changed: &ChangedObjects, doc: &Document, object: &dyn Fn(ObjRef) -> Option<Arc<Object>>) -> BTreeMap<ObjRef, ObjRef> {
    let mut owners = BTreeMap::new();
    for (reference, after) in &changed.after {
        if let Some(obj) = after {
            for found in refs_in(obj, 0) {
                owners.entry(found).or_insert(*reference);
            }
        }
    }

    let missing: Vec<ObjRef> = changed.after.keys().filter(|r| !owners.contains_key(r)).copied().collect();
    if missing.is_empty() {
        return owners;
    }
    // Parts nothing changed refers to: a page's own content stream edited in place, or an
    // appearance of an annotation whose dictionary is unchanged.
    if let Ok(pages) = pdfcraft_annot::page_refs(doc) {
        for page in pages {
            let Some(page_obj) = object(page) else { continue };
            // Each part, with what holds it: the page, or the annotation it was reached through.
            let mut queue: Vec<(ObjRef, ObjRef)> = refs_in(&page_obj, 0).into_iter().map(|r| (r, page)).collect();
            let mut seen: BTreeSet<ObjRef> = queue.iter().map(|(r, _)| *r).collect();
            while let Some((next, holder)) = queue.pop() {
                if seen.len() > 4096 {
                    break;
                }
                if missing.contains(&next) {
                    owners.entry(next).or_insert(holder);
                }
                let Some(obj) = object(next) else { continue };
                let dict = obj.as_dict();
                // Another page is not a part of this one.
                if dict.and_then(|d| d.name(b"Type")) == Some(b"Page".as_slice()) {
                    continue;
                }
                let is_annot = dict.is_some_and(|d| d.name(b"Type") == Some(b"Annot".as_slice()) || (d.contains(b"Subtype") && d.contains(b"Rect")));
                let holder = if is_annot { next } else { holder };
                for found in refs_in(&obj, 0) {
                    if seen.insert(found) {
                        queue.push((found, holder));
                    }
                }
            }
        }
    }
    owners
}

/// The references inside `obj`, not following them; a `/Parent` or `/P` back to the page tree
/// is not a part.
fn refs_in(obj: &Object, depth: usize) -> BTreeSet<ObjRef> {
    let mut out = BTreeSet::new();
    if depth > 32 {
        return out;
    }
    match obj {
        Object::Ref(r) => {
            out.insert(*r);
        }
        Object::Array(items) => {
            for item in items {
                out.extend(refs_in(item, depth + 1));
            }
        }
        Object::Dict(_) | Object::Stream(_) => {
            if let Some(dict) = obj.as_dict() {
                for (key, value) in dict.iter() {
                    if matches!(key.as_slice(), b"Parent" | b"P" | b"Popup" | b"IRT" | b"Dest" | b"A") {
                        continue;
                    }
                    out.extend(refs_in(value, depth + 1));
                }
            }
        }
        _ => {}
    }
    out
}
