//! The screen's side of the room's changes.

use std::cell::Cell;
use std::rc::Rc;

use pdfcraft_engine::{DocId, Edit, Session};

use super::{HeldMark, LiveLink, LiveRefusal, OtherPlace};
use crate::PdfCraftApp;

/// A room whose copy changes behind the screen, as the seat's does when another person's change
/// arrives.
#[derive(Clone, Default)]
struct Room(Rc<Cell<u64>>);

impl LiveLink for Room {
    fn may_edit(&self) -> bool {
        true
    }
    fn submit(&self, session: &mut Session, id: DocId, edit: Edit) -> Result<(), LiveRefusal> {
        session.apply(id, edit).map_err(|e| LiveRefusal::Text(e.to_string()))
    }
    fn history(&self, _session: &mut Session, _id: DocId, _redo: bool) -> Result<(), LiveRefusal> {
        Ok(())
    }
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn holds(&self) -> Vec<HeldMark> {
        Vec::new()
    }
    fn set_presence(&self, _note: Option<String>) {}
    fn changes(&self) -> u64 {
        self.0.get()
    }
}

#[test]
fn a_change_someone_else_made_draws_the_pages_again() {
    let ctx = egui::Context::default();
    let mut app = PdfCraftApp::for_unit_tests();
    let blank = app.session.create_blank(200.0, 300.0, 2).expect("a blank document");
    app.open_bytes(&ctx, "two.pdf", None, blank.as_ref().clone()).expect("opens");
    let room = Room::default();
    app.live = Some(Box::new(room.clone()));
    app.live_logic(&ctx);
    let id = app.views[0].id;
    let before = app.views[0].revisions.of(0);

    // Another person's change lands in the room's copy, outside the screen.
    app.session.apply(id, Edit::RotatePages { pages: vec![0], degrees: 90 }).expect("the room's copy changes");
    room.0.set(room.0.get() + 1);
    app.live_logic(&ctx);

    assert_ne!(app.views[0].revisions.of(0), before, "the page is drawn again from the room's copy");
    let settled = app.views[0].revisions.of(0);
    app.live_logic(&ctx);
    assert_eq!(app.views[0].revisions.of(0), settled, "nothing new, nothing drawn again");
}

/// The room keeps every change it took, so leaving the page loses none of them: no warning for
/// the shared document's changes. Typing the room hasn't been sent yet still counts.
#[test]
fn leaving_a_shared_document_warns_only_about_what_was_not_sent() {
    let ctx = egui::Context::default();
    let mut app = PdfCraftApp::for_unit_tests();
    let blank = app.session.create_blank(200.0, 300.0, 2).expect("a blank document");
    app.open_bytes(&ctx, "two.pdf", None, blank.as_ref().clone()).expect("opens");
    app.live = Some(Box::new(Room::default()));
    app.live_logic(&ctx);
    let id = app.views[0].id;

    app.apply_routed(id, Edit::RotatePages { pages: vec![0], degrees: 90 }).expect("the room takes it");
    assert!(app.session.get(id).expect("open").dirty, "the copy differs from the file it opened");
    assert!(!app.work_at_risk(), "the room keeps the change: leaving loses nothing");

    app.live_typing.waiting = Some(("comment 0 0".into(), id, Edit::RotatePages { pages: vec![1], degrees: 90 }));
    assert!(app.work_at_risk(), "typing not yet sent would be lost");
}
