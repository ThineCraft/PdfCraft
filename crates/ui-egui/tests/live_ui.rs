//! PdfCraft editing together: what the screen shows and sends while the document is live.

use std::cell::RefCell;
use std::rc::Rc;

use egui_kittest::{Harness, kittest::Queryable};
use pdfcraft_engine::{DocId, Edit, Session};
use pdfcraft_ui_egui::PdfCraftApp;
use pdfcraft_ui_egui::live::{
    HeldMark, HeldWhat, LiveLink, LiveRefusal, MAX_PRESENCE_BYTES, NOT_AVAILABLE, OtherPlace, Presence, TYPING_INTERVAL_MS, TypingThrottle,
};

mod support;
use support::new_app;

/// What the fake room saw, and what it answers.
#[derive(Default)]
struct Room {
    submitted: Vec<Edit>,
    refuse: Option<LiveRefusal>,
    holds: Vec<HeldMark>,
    presence: Vec<Option<String>>,
    history: Vec<bool>,
}

#[derive(Clone, Default)]
struct FakeLink(Rc<RefCell<Room>>);

impl LiveLink for FakeLink {
    fn may_edit(&self) -> bool {
        true
    }
    fn submit(&self, session: &mut Session, id: DocId, edit: Edit) -> Result<(), LiveRefusal> {
        let mut room = self.0.borrow_mut();
        if let Some(refusal) = room.refuse.clone() {
            return Err(refusal);
        }
        room.submitted.push(edit.clone());
        // The room shows its own changes at once, as the seat does.
        session.apply(id, edit).map_err(|e| LiveRefusal::Text(e.to_string()))
    }
    fn history(&self, _session: &mut Session, _id: DocId, redo: bool) -> Result<(), LiveRefusal> {
        self.0.borrow_mut().history.push(redo);
        Err(LiveRefusal::Text("There's nothing of yours to undo.".into()))
    }
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn holds(&self) -> Vec<HeldMark> {
        self.0.borrow().holds.clone()
    }
    fn set_presence(&self, note: Option<String>) {
        self.0.borrow_mut().presence.push(note);
    }
}

fn harness(link: &FakeLink) -> Harness<'static, PdfCraftApp> {
    let link = link.clone();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.session = app.session.with_clock(|| 1_700_000_000);
        app.set_option(&egui::Context::default(), "language", "en").unwrap();
        app.open_bytes(&egui::Context::default(), "pages.pdf", None, pdf()).unwrap();
        app.live = Some(Box::new(link.clone()));
        app.live_now_override = Some(0);
        app
    });
    h.run_steps(3);
    h
}

fn rotation(h: &Harness<'static, PdfCraftApp>) -> u16 {
    let id = h.state().views[0].id;
    h.state().session.get(id).unwrap().info.pages[0].rotation
}

#[test]
fn refused_command_shows_not_available() {
    let link = FakeLink::default();
    link.0.borrow_mut().refuse = Some(LiveRefusal::NotAvailable);
    let mut h = harness(&link);
    let ctx = h.ctx.clone();
    assert!(!h.state_mut().apply_edit(&ctx, Edit::RotatePages { pages: vec![0], degrees: 90 }), "the room refused it");
    h.run_steps(3);
    assert_eq!(rotation(&h), 0, "nothing changed on the page");
    assert!(h.query_by_label_contains(NOT_AVAILABLE).is_some(), "the person is told the command isn't available");
}

#[test]
fn undo_and_redo_go_to_the_room_while_live() {
    let link = FakeLink::default();
    let mut h = harness(&link);
    let ctx = h.ctx.clone();
    let id = h.state().views[0].id;
    // As the live seat does: no snapshot undo, which would take back other people's work.
    h.state_mut().session.set_live_undo(id, true);
    assert!(h.state_mut().apply_edit(&ctx, Edit::RotatePages { pages: vec![0], degrees: 90 }));
    h.run_steps(2);
    assert!(h.state_mut().execute(&ctx, "edit.undo"));
    assert!(h.state_mut().execute(&ctx, "edit.redo"));
    h.run_steps(3);
    assert_eq!(link.0.borrow().history, vec![false, true], "Undo and Redo were asked of the room");
    assert!(h.query_by_label_contains("There's nothing of yours to undo.").is_some(), "the room's answer is shown");
}

#[test]
fn held_comment_shows_holder() {
    let link = FakeLink::default();
    link.0.borrow_mut().holds = vec![HeldMark {
        page: 0,
        rect: Some([20.0, 20.0, 40.0, 40.0]),
        name: "Ben".into(),
        initials: "BG".into(),
        colour: egui::Color32::from_rgb(200, 60, 60),
        what: HeldWhat::Comment,
    }];
    let mut h = harness(&link);
    h.run_steps(3);
    assert!(h.query_by_label_contains("Ben is editing a comment on page 1").is_some(), "who holds the comment is shown");
}

#[test]
fn typing_sends_at_most_every_500_ms() {
    assert_eq!(TYPING_INTERVAL_MS, 500);
    let mut throttle = TypingThrottle::default();
    let sent: Vec<u64> = (0..=10).map(|i| i * 100).filter(|now| throttle.typed(*now)).collect();
    assert_eq!(sent, vec![0, 500, 1000], "keystrokes go at most every 500 ms");
    assert!(!throttle.typed(1100), "a keystroke soon after waits");
    assert!(!throttle.due(1499));
    assert!(throttle.due(1500), "what waited goes once 500 ms have passed");

    // Through the app: the first change of a comment's text goes, the next two wait, and the
    // last text goes once its time comes.
    let link = FakeLink::default();
    let mut h = harness(&link);
    let ctx = h.ctx.clone();
    for (now, text) in [(0, "H"), (100, "He"), (200, "Hel")] {
        h.state_mut().live_now_override = Some(now);
        h.state_mut().apply_edit(&ctx, Edit::SetAnnotationContents { page: 0, index: 0, text: text.into() });
    }
    assert_eq!(link.0.borrow().submitted.len(), 1, "typing within 500 ms waits");
    h.state_mut().live_now_override = Some(499);
    h.run_steps(1);
    assert_eq!(link.0.borrow().submitted.len(), 1);
    h.state_mut().live_now_override = Some(500);
    h.run_steps(1);
    let submitted = link.0.borrow().submitted.clone();
    assert_eq!(submitted.len(), 2, "what waited goes once");
    assert!(matches!(&submitted[1], Edit::SetAnnotationContents { text, .. } if text == "Hel"), "the latest text goes");
}

#[test]
fn presence_under_1024_bytes() {
    assert_eq!(MAX_PRESENCE_BYTES, 1024);
    let place = Presence { page: 3, selected: Some("x".repeat(5_000)), tool: "comment".repeat(500) };
    let note = place.encode();
    assert!(note.len() <= MAX_PRESENCE_BYTES, "{} bytes", note.len());
    let json: serde_json::Value = serde_json::from_str(&note).unwrap();
    assert_eq!(json["page"], 3);

    let link = FakeLink::default();
    let mut h = harness(&link);
    h.run_steps(2);
    let sent = link.0.borrow().presence.clone();
    let last = sent.last().cloned().flatten().expect("the app says where the person is");
    assert!(last.len() <= MAX_PRESENCE_BYTES);
    let json: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(json["page"], 0, "the page shown");
}

/// A three-page PDF with a note on its first page.
fn pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 /MediaBox [0 0 300 400] >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /Annots [6 0 R] >>".to_string(),
        "<< /Type /Page /Parent 2 0 R >>".to_string(),
        "<< /Type /Page /Parent 2 0 R >>".to_string(),
        "<< /Type /Annot /Subtype /Text /Rect [20 20 40 40] /Contents (Note) >>".to_string(),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    bytes
}

fn install_runtime(ctx: &egui::Context) {
    let spec = craft::ui::InstallSpec::new(craft::host::target::ShellInfo::default(), std::sync::Arc::new(craft::window::system::NoWindows));
    craft::ui::shell::embed::install(ctx, spec, &pdfcraft_ui_egui::fonts::ui_fonts(pdfcraft_ui_egui::i18n::Lang::EN))
        .expect("the runtime installs on a fresh context");
}
