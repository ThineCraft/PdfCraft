//! Lists several people add to at once, merged instead of replaced (D510): a page's `/Annots`,
//! the form's `/Fields`, a field's `/Kids`. Two people adding a comment to one page each add
//! theirs; neither replaces the other's list.
//!
//! The log puts every entry in one order and every editor applies them in that order, so a
//! list change needs no merging cleverness: it says which item goes in after which, or which
//! comes out, and is applied to the list as it is by then.

use collab_live::ids::LiveId;
use pdfcraft_cos::{Dict, ObjRef, Object};

use crate::body::Text;
use crate::entry::ListOp;
use crate::ids::IdTable;

/// The paths (keys from the object down) of the merged lists `object` holds.
pub fn list_paths(object: &Object) -> Vec<Vec<Vec<u8>>> {
    let Some(dict) = object.as_dict() else { return Vec::new() };
    let mut paths = Vec::new();
    let kind = dict.name(b"Type");
    if kind == Some(b"Page".as_slice()) {
        paths.push(vec![b"Annots".to_vec()]);
    }
    if kind == Some(b"Catalog".as_slice()) && dict.get(b"AcroForm").and_then(Object::as_dict).is_some() {
        paths.push(vec![b"AcroForm".to_vec(), b"Fields".to_vec()]);
    }
    // The form's dictionary, when it is an object of its own.
    if kind.is_none() && dict.get(b"Fields").is_some() {
        paths.push(vec![b"Fields".to_vec()]);
    }
    // A field with widgets or child fields (the page tree has /Kids too, with /Type).
    if kind.is_none() && dict.get(b"Kids").is_some() && (dict.contains(b"FT") || dict.contains(b"T")) {
        paths.push(vec![b"Kids".to_vec()]);
    }
    paths
}

/// The references in the array at `path` of `object`: `Some(empty)` when there is no array,
/// `None` when there is something other than an array of references (it is then changed as
/// part of the object, not merged).
pub fn refs_at(object: &Object, path: &[Vec<u8>]) -> Option<Vec<ObjRef>> {
    let mut here = object;
    for key in path {
        match here.as_dict().and_then(|d| d.get(key)) {
            Some(next) => here = next,
            None => return Some(Vec::new()),
        }
    }
    let items = here.as_array()?;
    items.iter().map(Object::as_ref).collect()
}

/// `object` without the array at `path` (what is sent for an object whose list is merged).
pub fn without(object: &Object, path: &[Vec<u8>]) -> Object {
    let mut out = object.clone();
    remove_at(&mut out, path);
    out
}

fn remove_at(object: &mut Object, path: &[Vec<u8>]) {
    let Some((last, parents)) = path.split_last() else { return };
    let mut here = object;
    for key in parents {
        match here.as_dict_mut().and_then(|d| d.get_mut(key)) {
            Some(next) => here = next,
            None => return,
        }
    }
    if let Some(dict) = here.as_dict_mut() {
        dict.remove(last);
    }
}

/// Put `items` at `path` of `object`, making the dictionaries on the way; an empty list leaves
/// no array behind where there was none.
pub fn put_at(object: &mut Object, path: &[Vec<u8>], items: Vec<ObjRef>) {
    let Some((last, parents)) = path.split_last() else { return };
    let mut here = object;
    for key in parents {
        let Some(dict) = here.as_dict_mut() else { return };
        if dict.get(key).and_then(Object::as_dict).is_none() {
            dict.set(key.clone(), Object::Dict(Dict::new()));
        }
        let Some(next) = dict.get_mut(key) else { return };
        here = next;
    }
    let Some(dict) = here.as_dict_mut() else { return };
    if items.is_empty() && !dict.contains(last) {
        return;
    }
    dict.set(last.clone(), Object::Array(items.into_iter().map(Object::Ref).collect()));
}

/// The changes that turn the list `before` into `after`, as identities: removals, then
/// insertions, each after the item before it, except that new items ending the list are appended
/// (so what two people add at the end comes in log order). A reordering of items both lists hold
/// is not sent.
pub fn ops(before: &[ObjRef], after: &[ObjRef], ids: &IdTable) -> Option<Vec<ListOp>> {
    let id = |r: &ObjRef| ids.id_of(*r);
    let before: Vec<LiveId> = before.iter().map(id).collect::<Option<_>>()?;
    let after: Vec<LiveId> = after.iter().map(id).collect::<Option<_>>()?;
    let mut out: Vec<ListOp> = before.iter().filter(|i| !after.contains(i)).map(|&item| ListOp::Remove { item }).collect();
    // The new items that end the list.
    let tail = after.iter().rev().take_while(|item| !before.contains(item)).count();
    let appended_from = after.len() - tail;
    for (at, item) in after.iter().enumerate() {
        if at >= appended_from {
            out.push(ListOp::Append { item: *item });
        } else if !before.contains(item) {
            out.push(ListOp::Insert { item: *item, after: at.checked_sub(1).map(|p| after[p]) });
        }
    }
    Some(out)
}

/// `list` with `op` applied.
pub fn apply(list: &mut Vec<LiveId>, op: &ListOp) {
    match op {
        ListOp::Remove { item } => list.retain(|i| i != item),
        ListOp::Append { item } => {
            if !list.contains(item) {
                list.push(*item);
            }
        }
        ListOp::Insert { item, after } => {
            if list.contains(item) {
                return;
            }
            let at = match after {
                None => 0,
                Some(anchor) => list.iter().position(|i| i == anchor).map_or(list.len(), |p| p + 1),
            };
            list.insert(at, *item);
        }
    }
}

/// A path as sent.
pub fn to_text(path: &[Vec<u8>]) -> Vec<Text> {
    path.iter().map(|k| Text(k.clone())).collect()
}

/// A path as received, if it is one of the lists `object` merges.
pub fn from_text(object: &Object, path: &[Text]) -> Option<Vec<Vec<u8>>> {
    let path: Vec<Vec<u8>> = path.iter().map(|t| t.0.clone()).collect();
    list_paths(object).into_iter().find(|p| *p == path)
}
