//! Editors in a simulated room: every change goes into one log, and every editor applies the log
//! in order, its own changes included.

use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, LiveEditor, Outcome, Stamp as RoomStamp};
use collab_live::ids::LiveId;
use pdfcraft_cos::{Dict, Document, Object, PdfString, SaveOptions, Stream, write_full};
use pdfcraft_engine::catalog::TOOL_GROUPS;
use pdfcraft_engine::{AddedText, Edit, FieldValue, NewField, Session};
use pdfcraft_live::editor::{PdfLiveEditor, PrepareError, ReadOnly};
use pdfcraft_live::entry::{Change, Entry, EntryError, MAX_ENTRY_BYTES, RemoveObject, Target, Version, parse, write};
use pdfcraft_live::routes::{ROUTES, Route, TargetKind, route, route_edit};
use protocol::live::ParticipantNo;

use crate::support::{dict, note, one_page};

const BASE_CLOCK: i64 = 1_700_000_000;

fn editor(bytes: &Arc<Vec<u8>>, participant: u32) -> PdfLiveEditor {
    let session = Session::new().with_clock(|| BASE_CLOCK);
    let mut editor = PdfLiveEditor::open(session, "room.pdf", bytes.clone(), "doc").unwrap();
    editor.set_participant(ParticipantNo(participant));
    editor.set_now(1_800_000_000);
    editor
}

fn blank(pages: usize) -> Arc<Vec<u8>> {
    Session::new().with_clock(|| BASE_CLOCK).create_blank(612.0, 792.0, pages).unwrap()
}

/// The log of a simulated room: entries in order, each with its sender.
#[derive(Default)]
struct Log(Vec<(u32, String)>);

impl Log {
    fn push(&mut self, participant: u32, payload: String) {
        self.0.push((participant, payload));
    }

    /// Apply entries `from..` to `editor`, sent by participant `me` or others.
    fn apply_from(&self, from: usize, editor: &mut PdfLiveEditor, me: u32) -> Vec<Outcome> {
        self.0[from..]
            .iter()
            .enumerate()
            .map(|(i, (participant, payload))| {
                let view = EntryView {
                    seq: Some(Seq((from + i + 1) as u64)),
                    participant: ParticipantNo(*participant),
                    own: *participant == me,
                    stamp: Some(RoomStamp { at_ms: 1_800_000_000_000, seed: 7 }),
                    payload,
                    rank: Some(*participant),
                    seen: Seq(0),
                };
                editor.apply(&view).expect("no editor stops")
            })
            .collect()
    }
}

fn saved(editor: &PdfLiveEditor) -> Vec<u8> {
    write_full(&editor.objects().unwrap(), &SaveOptions::default()).unwrap()
}

/// The comments on `page`, in `/Annots` order: (subtype, contents).
fn comments(editor: &PdfLiveEditor, page: usize) -> Vec<(String, Option<String>)> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.page == page).map(|a| (a.subtype.clone(), a.contents.clone())).collect()
}

/// The `/Annots` index (how edits address a comment) of the `n`th sticky note on `page`.
fn note_index(editor: &PdfLiveEditor, page: usize, n: usize) -> Option<usize> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.page == page && a.subtype == "Text").nth(n).map(|a| a.index)
}

/// The text of the comment at `/Annots` index `index` of `page`.
fn text_at(editor: &PdfLiveEditor, page: usize, index: usize) -> Option<String> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().find(|a| a.page == page && a.index == index).and_then(|a| a.contents.clone())
}

fn reason(outcome: &Outcome) -> Option<&str> {
    match &outcome.effect {
        Effect::NoEffect { reason } => Some(reason),
        Effect::Applied => None,
    }
}

#[test]
fn entry_round_trips_and_refuses_unknown_keys() {
    let mut a = editor(&blank(1), 1);
    let prepared = a.prepare(note(0, "Hello")).unwrap();
    let entry = parse(&prepared.payload).unwrap();
    assert!(matches!(&entry, Entry::Objects(change) if !change.add.is_empty()), "a note is a shared change that adds objects");
    assert_eq!(write(&entry).unwrap(), prepared.payload);
    let widened = prepared.payload.replacen("{\"action\"", "{\"extra\":1,\"action\"", 1);
    assert_ne!(widened, prepared.payload);
    assert_eq!(parse(&widened), Err(EntryError::Malformed));
    assert_eq!(parse("{\"keep\":{\"targets\":[{\"comment\":[1,2]}],\"x\":0}}"), Err(EntryError::Malformed));
}

#[test]
fn entry_over_256_kib_refused_at_send() {
    assert_eq!(MAX_ENTRY_BYTES, 256 * 1024);
    let change = Change {
        action: 0,
        label: "x".repeat(MAX_ENTRY_BYTES),
        holds: vec![Target::Document],
        set: Vec::new(),
        add: Vec::new(),
        remove: Vec::new(),
        lists: Vec::new(),
        derived: Vec::new(),
    };
    assert!(matches!(write(&Entry::Step(change)), Err(EntryError::TooLarge(_))));
    assert!(matches!(parse(&"x".repeat(MAX_ENTRY_BYTES + 1)), Err(EntryError::TooLarge(_))));
}

#[test]
fn two_comments_same_page_both_apply() {
    let base = blank(1);
    let (mut a, mut b) = (editor(&base, 1), editor(&base, 2));
    // Both made against the base, before either saw the other's.
    let from_a = a.prepare(note(0, "From Ann")).unwrap();
    let from_b = b.prepare(note(0, "From Ben")).unwrap();
    let mut log = Log::default();
    log.push(1, from_a.payload);
    log.push(2, from_b.payload);
    for outcome in log.apply_from(0, &mut a, 1).iter().chain(&log.apply_from(0, &mut b, 2)) {
        assert_eq!(outcome.effect, Effect::Applied);
    }
    assert_eq!(saved(&a), saved(&b), "every editor ends with the same file");
    let texts: Vec<Option<String>> = comments(&a, 0).into_iter().filter(|(s, _)| s == "Text").map(|(_, c)| c).collect();
    assert_eq!(texts, vec![Some("From Ann".into()), Some("From Ben".into())], "both comments, in log order");
}

#[test]
fn stale_set_has_no_effect_and_keeps_text() {
    let base = blank(1);
    let (mut a, mut b) = (editor(&base, 1), editor(&base, 2));
    let mut log = Log::default();
    log.push(1, a.prepare(note(0, "Draft")).unwrap().payload);
    log.apply_from(0, &mut a, 1);
    log.apply_from(0, &mut b, 2);
    let index = note_index(&a, 0, 0).unwrap();
    let edit = |text: &str| Edit::SetAnnotationContents { page: 0, index, text: text.into() };
    log.push(1, a.prepare(edit("Ann's words")).unwrap().payload);
    log.push(2, b.prepare(edit("Ben's words")).unwrap().payload);
    let outcomes = log.apply_from(1, &mut b, 2);
    log.apply_from(1, &mut a, 1);
    assert_eq!(outcomes[0].effect, Effect::Applied);
    let why = reason(&outcomes[1]).expect("the later change to the same comment does nothing");
    // Ann holds the comment now, so Ben meets her hold; without holds, the version check.
    assert!((why.contains("stale") || why.contains("held")) && why.contains("Ben's words"), "it keeps the text to copy: {why}");
    assert_eq!(text_at(&b, 0, index).as_deref(), Some("Ann's words"));
    assert_eq!(saved(&a), saved(&b));
}

#[test]
fn all_or_nothing() {
    let base = blank(1);
    let mut a = editor(&base, 1);
    let before = saved(&a);
    let Entry::Objects(mut change) = parse(&a.prepare(note(0, "Never shown")).unwrap().payload).unwrap() else { panic!("a shared change") };
    // The note's objects are fine; removing the page's content at a version it never had is not.
    change.remove.push(RemoveObject { id: LiveId(0, 1), base: Version(9, 9) });
    let mut log = Log::default();
    log.push(1, write(&Entry::Objects(change)).unwrap());
    let outcomes = log.apply_from(0, &mut a, 1);
    assert!(reason(&outcomes[0]).is_some());
    assert_eq!(saved(&a), before, "nothing of the change applied");
    assert!(comments(&a, 0).is_empty());
}

#[test]
fn the_change_count_moves_with_every_change_to_the_shown_copy() {
    let base = blank(1);
    let (mut a, mut b) = (editor(&base, 1), editor(&base, 2));
    let opened = b.changes();
    let snapshot = b.snapshot();
    let mut log = Log::default();
    log.push(1, a.prepare(note(0, "From Ann")).unwrap().payload);
    log.apply_from(0, &mut b, 2);
    let applied = b.changes();
    assert_ne!(applied, opened, "another person's change moved the count");
    b.restore(&snapshot);
    assert_ne!(b.changes(), applied, "a copy put back moved the count");
    let restored = b.changes();
    // Removing an object at a version it never had: refused, nothing applied.
    let bad = Entry::Objects(Change {
        action: 9,
        label: "x".into(),
        remove: vec![RemoveObject { id: LiveId(0, 1), base: Version(9, 9) }],
        ..Change::default()
    });
    let mut log = Log::default();
    log.push(1, write(&bad).unwrap());
    assert!(reason(&log.apply_from(0, &mut b, 2)[0]).is_some(), "the change does nothing");
    assert_eq!(b.changes(), restored, "a change that did nothing leaves the count");
}

#[test]
fn own_entry_applied_like_others() {
    let base = blank(1);
    let (mut a, mut b) = (editor(&base, 1), editor(&base, 2));
    let prepared = a.prepare(note(0, "Mine")).unwrap();
    assert!(comments(&a, 0).is_empty(), "preparing shows nothing until the change is applied");
    let mut log = Log::default();
    log.push(1, prepared.payload);
    assert_eq!(log.apply_from(0, &mut a, 1)[0].effect, Effect::Applied);
    log.apply_from(0, &mut b, 2);
    assert_eq!(saved(&a), saved(&b));
    assert_eq!(comments(&a, 0).len(), comments(&b, 0).len());
}

/// A small deterministic generator for the random commands.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

#[test]
fn object_numbers_match_on_every_editor() {
    let base = blank(3);
    let mut editors: Vec<PdfLiveEditor> = (1..=3).map(|p| editor(&base, p)).collect();
    let mut log = Log::default();
    let mut rng = Lcg(42);
    let mut commands = 0;
    while commands < 50 {
        // Each editor makes a change against what it shows now; then all of them go in the log.
        let from = log.0.len();
        for (i, editor) in editors.iter_mut().enumerate() {
            let page = rng.below(3);
            let notes = comments(editor, page).iter().filter(|(s, _)| s == "Text").count();
            let edit = match (rng.below(4), notes) {
                (_, 0) | (0, _) => note(page, &format!("Note {commands}")),
                (1, n) => {
                    Edit::SetAnnotationContents { page, index: note_index(editor, page, rng.below(n)).unwrap(), text: format!("Text {commands}") }
                }
                (2, n) => Edit::MoveAnnotation { page, index: note_index(editor, page, rng.below(n)).unwrap(), dx: 5.0, dy: -3.0 },
                (_, n) => Edit::DeleteAnnotation { page, index: note_index(editor, page, rng.below(n)).unwrap() },
            };
            log.push(i as u32 + 1, editor.prepare(edit).unwrap().payload);
            commands += 1;
        }
        for (i, editor) in editors.iter_mut().enumerate() {
            log.apply_from(from, editor, i as u32 + 1);
        }
    }
    let first = saved(&editors[0]);
    for editor in &editors[1..] {
        assert!(saved(editor) == first, "every editor serialises the same document");
    }
}

#[test]
fn unlisted_command_refused() {
    assert_eq!(route("no.such.command"), Route::Refused);
    let mut catalogue = Vec::new();
    for group in TOOL_GROUPS {
        catalogue.push(group.id);
        for section in group.sections {
            for item in section.items {
                catalogue.push(item.command);
                catalogue.extend(item.actions.iter().copied());
            }
        }
    }
    let unlisted: Vec<&str> = catalogue.iter().copied().filter(|id| !ROUTES.iter().any(|(listed, _)| listed == id)).collect();
    assert!(unlisted.is_empty(), "every catalogue command has a route: {unlisted:?}");
}

/// A one-page PDF whose catalog has `extra` entries.
fn with_catalog(extra: Dict, objects: impl FnOnce(&mut Document) -> Dict) -> Arc<Vec<u8>> {
    let mut doc = Document::new_empty();
    one_page(&mut doc, Dict::new());
    let more = objects(&mut doc);
    let root = doc.root().unwrap();
    let mut catalog = doc.get(root).as_dict().unwrap().clone();
    for (key, value) in extra.iter().chain(more.iter()) {
        catalog.set(key.clone(), value.clone());
    }
    doc.set(root, catalog);
    Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())
}

fn certified(p: i64) -> Arc<Vec<u8>> {
    with_catalog(Dict::new(), |doc| {
        let params = dict([("Type", Object::name("TransformParams")), ("P", Object::Int(p)), ("V", Object::name("1.2"))]);
        let reference =
            dict([("Type", Object::name("SigRef")), ("TransformMethod", Object::name("DocMDP")), ("TransformParams", Object::Dict(params))]);
        let signature = doc.add(dict([
            ("Type", Object::name("Sig")),
            ("Filter", Object::name("Adobe.PPKLite")),
            ("Reference", Object::Array(vec![Object::Dict(reference)])),
            ("Contents", Object::String(PdfString::literal(vec![0u8; 16]))),
        ]));
        dict([("Perms", Object::Dict(dict([("DocMDP", Object::Ref(signature))])))])
    })
}

#[test]
fn certified_no_changes_opens_read_only() {
    let mut locked = editor(&certified(1), 1);
    assert_eq!(locked.read_only(), Some(ReadOnly::Certified));
    assert!(matches!(locked.prepare(note(0, "No")), Err(PrepareError::ReadOnly(ReadOnly::Certified))));
    assert_eq!(editor(&certified(2), 1).read_only(), None, "form filling and signing allowed: editable");
}

#[test]
fn dynamic_xfa_opens_read_only() {
    let shell = with_catalog(dict([("NeedsRendering", Object::Bool(true))]), |doc| {
        let xdp = b"<xdp:xdp xmlns:xdp=\"http://ns.adobe.com/xdp/\"><template xmlns=\"http://www.xfa.org/schema/xfa-template/3.3/\"><subform name=\"form1\" layout=\"tb\"><pageSet><pageArea name=\"Page1\"><contentArea w=\"8.5in\" h=\"11in\"/><medium stock=\"letter\"/></pageArea></pageSet></subform></template></xdp:xdp>".to_vec();
        let xfa = doc.add(Object::Stream(Stream::from_raw(Dict::new(), xdp)));
        dict([("AcroForm", Object::Dict(dict([("XFA", Object::Ref(xfa)), ("Fields", Object::Array(Vec::new()))])))])
    });
    let mut form = editor(&shell, 1);
    assert_eq!(form.read_only(), Some(ReadOnly::DynamicXfa));
    assert!(matches!(form.prepare(note(0, "No")), Err(PrepareError::ReadOnly(_))));
}

/// The holds of the change `edit` makes in `editor`, after checking it is shared.
fn holds_of(editor: &mut PdfLiveEditor, edit: Edit) -> (Route, Vec<Target>) {
    let route = route_edit(&edit);
    let payload = editor.prepare(edit).unwrap().payload;
    match parse(&payload).unwrap() {
        Entry::Objects(change) => (route, change.holds),
        Entry::Step(change) => (route, change.holds),
        other => panic!("not a change: {other:?}"),
    }
}

fn kind(target: &Target) -> Option<TargetKind> {
    match target {
        Target::Comment(_) => Some(TargetKind::Comment),
        Target::Field(_) => Some(TargetKind::Field),
        Target::Page(_) => Some(TargetKind::Page),
        Target::Document => None,
    }
}

#[test]
fn every_shared_command_stays_in_its_target() {
    let base = blank(2);
    let mut a = editor(&base, 1);
    let mut log = Log::default();
    let mut run = |a: &mut PdfLiveEditor, edit: Edit| {
        let (route, holds) = holds_of(a, edit.clone());
        let Route::Shared(expected) = route else { panic!("{edit:?} is not a shared edit") };
        assert!(!holds.is_empty() && holds.iter().all(|t| kind(t) == Some(expected)), "{route:?} held {holds:?}");
        let payload = a.prepare(edit).unwrap().payload;
        log.push(1, payload);
        let from = log.0.len() - 1;
        assert_eq!(log.apply_from(from, a, 1)[0].effect, Effect::Applied);
    };
    run(&mut a, note(1, "Hello"));
    let index = note_index(&a, 1, 0).unwrap();
    run(&mut a, Edit::SetAnnotationContents { page: 1, index, text: "Changed".into() });
    run(&mut a, Edit::MoveAnnotation { page: 1, index, dx: 10.0, dy: 10.0 });
    run(&mut a, Edit::AddField { page: 0, rect: [100.0, 100.0, 300.0, 130.0], kind: NewField::Text { multiline: false }, name: Some("Name".into()) });
    run(&mut a, Edit::SetFieldValue { name: "Name".into(), value: FieldValue::Text("Ann".into()) });
    run(&mut a, Edit::AddText { page: 0, text: AddedText { rect: [72.0, 72.0, 300.0, 100.0], text: "Added".into(), ..AddedText::default() } });
    run(&mut a, Edit::DeleteAnnotation { page: 1, index });
}

/// Debug output never shows what people typed or a payload (the owner's privacy rule; review M4):
/// lengths only.
#[test]
fn debug_output_hides_typed_text() {
    let mut ann = editor(&blank(1), 1);
    let prepared = ann.prepare(note(0, "pelican words")).unwrap();
    let entry = parse(&prepared.payload).unwrap();
    let refusal = pdfcraft_live::apply::Refusal::Held { by: 2, kept_text: Some("pelican words".into()) };
    for shown in [format!("{prepared:?}"), format!("{entry:?}"), format!("{refusal:?}")] {
        assert!(!shown.contains("pelican"), "typed text in debug output ({} bytes)", shown.len());
    }
}
