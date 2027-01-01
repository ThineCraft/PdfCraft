//! The live file's window holds its one document: no route adds a tab beside it, or closes it.

use pdfcraft_engine::{DocId, Edit, Session};

use crate::PdfCraftApp;
use crate::live::{HeldMark, LiveLink, LiveRefusal, OtherPlace};
use crate::workflows::files::ExtractOptions;

/// A joined room that takes every change, as the one a live window will have.
struct Room;

impl LiveLink for Room {
    fn may_edit(&self) -> bool {
        true
    }
    fn submit(&self, session: &mut Session, id: DocId, edit: Edit) -> Result<(), LiveRefusal> {
        session.apply(id, edit).map_err(|e| LiveRefusal::Text(e.to_string()))
    }
    fn history(&self, _: &mut Session, _: DocId, _: bool) -> Result<(), LiveRefusal> {
        Ok(())
    }
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn holds(&self) -> Vec<HeldMark> {
        Vec::new()
    }
    fn set_presence(&self, _: Option<String>) {}
}

/// A locked window with its two-page document open.
fn live_window() -> (PdfCraftApp, egui::Context) {
    let ctx = egui::Context::default();
    let mut app = PdfCraftApp::for_unit_tests();
    let blank = app.session.create_blank(200.0, 300.0, 2).expect("a blank document");
    app.open_bytes(&ctx, "live.pdf", None, blank.as_ref().clone()).expect("opens");
    app.lock_live_file(Box::new(Room));
    app.live_logic(&ctx);
    (app, ctx)
}

fn one_tab(app: &PdfCraftApp) {
    let names: Vec<_> = app.views.iter().filter_map(|v| app.session.get(v.id)).map(|d| d.name.clone()).collect();
    assert_eq!(names, ["live.pdf"]);
    assert_eq!(app.active, Some(0));
    assert!(app.panes.split.is_none());
}

#[test]
fn a_live_window_takes_no_duplicate_tab_or_split() {
    let (mut app, ctx) = live_window();
    app.duplicate_tab(0);
    one_tab(&app);
    app.split_tab(&ctx, 0, false);
    one_tab(&app);
    app.toggle_split(&ctx);
    one_tab(&app);
}

#[test]
fn a_live_window_extracts_into_no_tab_and_deletes_nothing() {
    let (mut app, ctx) = live_window();
    app.extract_selection(&ctx, ExtractOptions { pages: "1".to_string(), delete: true, ..Default::default() });
    one_tab(&app);
    assert_eq!(app.views[0].page_count(), 2);
    assert_eq!(app.session.get(app.views[0].id).map(|d| d.info.pages.len()), Some(2));
}

/// Attachments, portfolio files and the compare report open as bytes; Create and Combine results
/// as new documents.
#[test]
fn a_live_window_opens_no_attachment_report_or_created_document() {
    let (mut app, ctx) = live_window();
    let blank = app.session.create_blank(200.0, 300.0, 1).expect("a blank document");
    for name in ["attachment.pdf", "Compare Report.pdf", "notes.txt"] {
        assert!(app.open_bytes(&ctx, name, None, blank.as_ref().clone()).is_err(), "{name}");
        one_tab(&app);
    }
    assert!(app.open_new_document("Untitled.pdf", blank).is_err());
    one_tab(&app);
}

#[test]
fn a_live_window_opens_no_revision_or_signed_version() {
    let (mut app, _) = live_window();
    app.open_revision(1);
    one_tab(&app);
    let len = app.session.get(app.views[0].id).map_or(0, |d| d.bytes.len());
    app.view_signed_version(len, 1);
    one_tab(&app);
}

#[test]
fn a_live_window_keeps_its_documents_tab() {
    let (mut app, ctx) = live_window();
    assert!(app.keeps_tab(0));
    app.request_close_tab(&ctx, 0);
    one_tab(&app);
    app.close_tabs_to_right(&ctx, 0);
    one_tab(&app);
    app.unlock_live_file();
    app.request_close_tab(&ctx, 0);
    assert!(app.views.is_empty(), "an ordinary window closes it");
}

/// A room holding a change of this person's it has not confirmed.
struct Unconfirmed;

impl LiveLink for Unconfirmed {
    fn may_edit(&self) -> bool {
        true
    }
    fn unsaved(&self) -> bool {
        true
    }
    fn submit(&self, _: &mut Session, _: DocId, _: Edit) -> Result<(), LiveRefusal> {
        Ok(())
    }
    fn history(&self, _: &mut Session, _: DocId, _: bool) -> Result<(), LiveRefusal> {
        Ok(())
    }
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn holds(&self) -> Vec<HeldMark> {
        Vec::new()
    }
    fn set_presence(&self, _: Option<String>) {}
}

/// File › Quit works in a live file's window, through the same close question as closing it.
#[test]
fn quit_in_a_live_window_asks_as_closing_does() {
    let (mut app, ctx) = live_window();
    assert!(!app.locked_out(crate::menus::QUIT), "Quit is not greyed");
    app.live = Some(Box::new(Unconfirmed));
    assert!(!app.request_quit(&ctx), "held for the question");
    assert!(app.dialogs.is_open::<craft::ui::dialog::UnsavedChangesDialog>(), "the close question is asked");
}
