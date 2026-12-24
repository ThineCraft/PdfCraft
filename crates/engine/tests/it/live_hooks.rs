//! The hooks a live room drives the engine through: an edit run on a copy that reports the
//! objects it changed, those objects applied to another session, the stamps and names a live
//! edit takes, and the switch that turns snapshot undo off.

use std::sync::Arc;

use pdfcraft_cos::{ObjRef, Object};
use pdfcraft_engine::{ChangedObjects, DocId, Edit, EditError, NewAnnotation, NoteIcon, RefreshScope, Session, Shape, Stamp, StampSource, Style};

/// Stamps from a fixed log time and names from a per-person counter, as a live room gives them.
struct Fixed {
    at: i64,
    next: u32,
}

impl StampSource for Fixed {
    fn now(&self) -> Stamp {
        Stamp(self.at)
    }

    fn annotation_name(&mut self) -> String {
        self.next += 1;
        format!("pc-doc-2-{}", self.next)
    }
}

const SESSION_CLOCK: i64 = 1_700_000_000;
const LOG_TIME: i64 = 1_800_000_000;

fn blank(pages: usize) -> Arc<Vec<u8>> {
    Session::new().create_blank(200.0, 300.0, pages).unwrap()
}

fn open(bytes: &Arc<Vec<u8>>) -> (Session, DocId) {
    let mut session = Session::new().with_clock(|| SESSION_CLOCK);
    let id = session.open_new("live.pdf", bytes.clone()).unwrap();
    (session, id)
}

fn live(bytes: &Arc<Vec<u8>>) -> (Session, DocId) {
    let (mut session, id) = open(bytes);
    session.set_stamp_source(id, Box::new(Fixed { at: LOG_TIME, next: 0 }));
    (session, id)
}

fn note(text: &str) -> Edit {
    let shape = Shape::Note { at: [50.0, 50.0], icon: NoteIcon::Comment };
    let style = Style::default_for(&shape);
    Edit::AddAnnotation(NewAnnotation { page: 0, style, shape, contents: text.into(), author: "Ann".into() })
}

/// The objects `changes` sets and removes, as `apply_objects` takes them.
fn parts(changes: &ChangedObjects) -> (Vec<(ObjRef, Object)>, Vec<ObjRef>) {
    let set = changes.after.iter().filter_map(|(r, o)| o.as_ref().map(|o| (*r, Object::clone(o)))).collect();
    let remove = changes.after.iter().filter(|(_, o)| o.is_none()).map(|(r, _)| *r).collect();
    (set, remove)
}

fn is_annot(object: &Object) -> bool {
    object.as_dict().is_some_and(|d| d.get(b"Type").and_then(Object::as_name) == Some(b"Annot".as_slice()))
}

fn text_of(object: &Object, key: &[u8]) -> Option<String> {
    match object.as_dict()?.get(key)? {
        Object::String(s) => Some(s.to_text()),
        _ => None,
    }
}

#[test]
fn run_for_live_does_not_commit() {
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    let before = session.save_bytes(id).unwrap();
    let changes = session.run_for_live(id, note("Not yet")).unwrap();
    assert!(!changes.after.is_empty(), "the edit changed objects");
    assert_eq!(session.save_bytes(id).unwrap(), before, "the document itself is unchanged");
    assert!(session.get(id).unwrap().info.annotations.is_empty());
    assert!(matches!(session.undo(id), Err(EditError::NothingToUndo)), "nothing was kept to undo");
}

#[test]
fn run_for_live_reports_added_comment_and_annots() {
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    let changes = session.run_for_live(id, note("Added")).unwrap();
    let added: Vec<ObjRef> =
        changes.after.iter().filter(|(r, o)| changes.before[*r].is_none() && o.as_deref().is_some_and(is_annot)).map(|(r, _)| *r).collect();
    assert!(!added.is_empty(), "a new annotation (a note brings its popup): {:?}", changes.after.keys().collect::<Vec<_>>());
    let page = changes
        .after
        .iter()
        .filter(|(r, _)| changes.before[*r].is_some())
        .filter_map(|(_, o)| o.as_deref()?.as_dict())
        .find(|d| d.get(b"Type").and_then(Object::as_name) == Some(b"Page".as_slice()))
        .expect("the page changed");
    let annots = page.get(b"Annots").and_then(Object::as_array).expect("the page lists its annotations");
    assert!(added.iter().all(|a| annots.contains(&Object::Ref(*a))), "the page's /Annots holds the new comment");
    assert_eq!(changes.before.keys().collect::<Vec<_>>(), changes.after.keys().collect::<Vec<_>>(), "before and after name the same objects");
}

#[test]
fn stamp_source_sets_m_and_nm() {
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    let changes = session.run_for_live(id, note("Named")).unwrap();
    let annot = changes.after.values().flatten().find(|o| is_annot(o)).expect("a new annotation");
    assert_eq!(text_of(annot, b"NM").as_deref(), Some("pc-doc-2-1"), "the name comes from the stamp source");
    let date = text_of(annot, b"M").expect("a modification date");
    assert_eq!(date, pdfcraft_cos::pdf_date(LOG_TIME), "the date is the log's, not the clock's");
    assert_ne!(date, pdfcraft_cos::pdf_date(SESSION_CLOCK));
}

#[test]
fn apply_objects_matches_running_the_edit() {
    let bytes = blank(1);
    let (mut sender, sent) = live(&bytes);
    let changes = sender.run_for_live(sent, note("Shared")).unwrap();
    let (set, remove) = parts(&changes);

    // Everyone in the room saves with the room's time.
    let (mut other, theirs) = live(&bytes);
    other.apply_objects(theirs, set.clone(), remove.clone(), RefreshScope::Comment { page: 0 }).unwrap();
    // The sender applies its own change the same way.
    sender.apply_objects(sent, set, remove, RefreshScope::Comment { page: 0 }).unwrap();
    // A session that ran the edit itself, with the same stamps.
    let (mut direct, ran) = live(&bytes);
    direct.apply(ran, note("Shared")).unwrap();

    let expected = direct.save_bytes(ran).unwrap();
    assert_eq!(other.save_bytes(theirs).unwrap(), expected, "the applied objects give the bytes the edit gives");
    assert_eq!(sender.save_bytes(sent).unwrap(), expected);
    assert_eq!(other.get(theirs).unwrap().info.annotations.len(), 1, "the comment list is read again");
}

#[test]
fn live_undo_switch_stops_snapshots() {
    let bytes = blank(1);
    let (mut session, id) = open(&bytes);
    session.set_live_undo(id, true);
    session.apply(id, note("Mine")).unwrap();
    assert!(matches!(session.undo(id), Err(EditError::NothingToUndo)), "no snapshot is kept while live undo is on");
    session.set_live_undo(id, false);
    session.apply(id, note("Again")).unwrap();
    session.undo(id).expect("snapshots are kept again");
}

#[test]
fn remote_comment_refreshes_one_page() {
    // The largest document the tests make: many pages, so a full refresh would show.
    let bytes = blank(40);
    let (mut sender, sent) = live(&bytes);
    let changes = sender.run_for_live(sent, note("Far away")).unwrap();
    let (set, remove) = parts(&changes);
    let (mut other, theirs) = open(&bytes);
    let before = pdfcraft_engine::full_refreshes();
    other.apply_objects(theirs, set, remove, RefreshScope::Comment { page: 0 }).unwrap();
    assert_eq!(pdfcraft_engine::full_refreshes(), before, "a comment from someone else does not re-inspect the document");
    assert_eq!(other.get(theirs).unwrap().info.annotations.len(), 1);
}

#[test]
fn next_object_number_is_past_every_object() {
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    let next = session.next_object_number(id);
    let changes = session.run_for_live(id, note("Numbered")).unwrap();
    let added = changes.after.keys().filter(|r| changes.before[*r].is_none()).map(|r| r.num).min().expect("an added object");
    assert!(added >= next, "an added object takes a number at or past {next}, not {added}");
}

#[test]
fn live_restore_goes_back() {
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    let before = session.live_snapshot(id).expect("an editable document");
    let saved = session.save_bytes(id).unwrap();
    let changes = session.run_for_live(id, note("Gone again")).unwrap();
    let (set, remove) = parts(&changes);
    session.apply_objects(id, set, remove, RefreshScope::Comment { page: 0 }).unwrap();
    assert_eq!(session.get(id).unwrap().info.annotations.len(), 1);
    session.live_restore(id, before, RefreshScope::Comment { page: 0 }).unwrap();
    assert!(session.get(id).unwrap().info.annotations.is_empty(), "the view is read again");
    assert_eq!(session.save_bytes(id).unwrap(), saved, "the objects are as they were");
}

/// While a document is live, only the room changes it (review finding: screen paths such as a
/// button's picture, camera enhance, flatten on save, scripts and signing bypassed the room).
#[test]
fn live_only_refuses_direct_changes() {
    use pdfcraft_engine::LIVE_ONLY;
    let bytes = blank(1);
    let (mut session, id) = live(&bytes);
    session.set_live_only(id, true);
    let refused = |r: Result<(), EditError>| matches!(r, Err(EditError::ReadOnly(why)) if why == LIVE_ONLY);
    assert!(refused(session.apply(id, note("Direct"))), "an edit made straight on the session");
    assert!(refused(session.undo(id).map(|_| ())), "snapshot undo");
    assert!(refused(session.redo(id).map(|_| ())), "snapshot redo");
    assert!(refused(session.run_javascript(id, "1 + 1", None).map(|_| ())), "a script");
    assert!(refused(session.run_sign_event(id, "Sig", pdfcraft_engine::js::SignEvent::Before).map(|_| ())), "a signature's script");
    assert!(refused(session.mark_signed(id, bytes.clone(), None)), "a signed file replacing the document");
    let changes = session.run_for_live(id, note("Through the room")).expect("the room's path still runs");
    let (set, remove) = parts(&changes);
    session.apply_objects(id, set, remove, RefreshScope::Document).expect("and its change applies");
    session.set_live_only(id, false);
    session.apply(id, note("After")).expect("direct edits come back when the room is left");
}
