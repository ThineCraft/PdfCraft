use std::collections::BTreeSet;

use collab_live::ids::LiveId;
use pdfcraft_cos::{Document, ObjRef, Object};
use pdfcraft_live::ids::{IdTable, comment_name};

use crate::support::{corpus, named_comments};

#[test]
fn session_data_round_trips() {
    let (_, bytes) = corpus().swap_remove(2);
    let doc = Document::open(bytes).unwrap();
    let mut ids = IdTable::from_base(&doc);
    let added = ids.assign(LiveId(3, 0), 90);
    assert_eq!(added, ObjRef::new(90, 0));
    let back = IdTable::from_session_data(&ids.to_session_data()).unwrap();
    assert_eq!(back, ids);
    assert_eq!(back.num_of(LiveId(3, 0)), Some(added));
    assert_eq!(back.id_of(added), Some(LiveId(3, 0)));
    let page = doc.get(doc.root().unwrap()).as_dict().unwrap().reference(b"Pages").unwrap();
    assert_eq!(back.id_of(page), Some(LiveId(0, page.num)), "base objects are named by their first number");
    assert_eq!(back.num_of(LiveId(0, page.num)), Some(page));
    assert!(IdTable::from_session_data(br#"{"surprise":1}"#).is_err(), "unknown session data is refused");
    assert!(IdTable::from_session_data(b"not json").is_err());
}

#[test]
fn comment_names_differ_per_person() {
    assert_eq!(comment_name("doc-1", LiveId(2, 7)), "pc-doc-1-2-7");
    assert_ne!(comment_name("doc-1", LiveId(2, 0)), comment_name("doc-1", LiveId(3, 0)));
    assert_ne!(comment_name("doc-1", LiveId(2, 0)), comment_name("doc-2", LiveId(2, 0)));
}

#[test]
fn base_comments_without_or_with_duplicate_names() {
    let doc = Document::open(named_comments()).unwrap();
    let ids = IdTable::from_base(&doc);
    let pages = doc.get(doc.root().unwrap()).as_dict().unwrap().reference(b"Pages").unwrap();
    let page = doc.get(pages).as_dict().unwrap().get(b"Kids").and_then(Object::as_array).unwrap()[0].as_ref().unwrap();
    let annots: Vec<ObjRef> =
        doc.get(page).as_dict().unwrap().get(b"Annots").and_then(Object::as_array).unwrap().iter().filter_map(Object::as_ref).collect();
    assert_eq!(annots.len(), 3);
    let identities: BTreeSet<LiveId> = annots.iter().map(|r| ids.id_of(*r).expect("every comment has an identity")).collect();
    assert_eq!(identities.len(), 3, "a missing or repeated /NM does not merge comments");
}

#[test]
fn an_identity_is_assigned_one_number() {
    let doc = Document::open(named_comments()).unwrap();
    let mut ids = IdTable::from_base(&doc);
    let first = ids.assign(LiveId(5, 1), 40);
    assert_eq!(ids.assign(LiveId(5, 1), 41), first, "a repeated assignment keeps the first number");
    assert_eq!(ids.id_of(ObjRef::new(41, 0)), None, "no identity for a number never given out");
}
