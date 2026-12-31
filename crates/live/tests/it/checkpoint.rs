//! Checkpoints: the same bytes from every editor for the same agreed state, and a file that
//! opens with every change in it.

use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, LiveEditor, Stamp as RoomStamp};
use pdfcraft_cos::Document;
use pdfcraft_engine::{Changes, Edit, NewAnnotation, OverlayLook, Protection, Session, Shape, SignOptions, SignatureStatus, Style};
use pdfcraft_live::checkpoint::{CheckpointOut, MAX_SESSION_DATA, fingerprint, write_checkpoint};
use pdfcraft_live::editor::{PdfLiveEditor, Undo};
use pdfcraft_sign::{Certificate, DigitalId, Name, PrivateKey, Time};
use protocol::live::ParticipantNo;

use crate::support::{corpus, note};

const CLOCK: i64 = 1_700_000_000;

fn editor(bytes: &Arc<Vec<u8>>, participant: u32) -> PdfLiveEditor {
    let mut editor = PdfLiveEditor::open(Session::new().with_clock(|| CLOCK), "room.pdf", bytes.clone(), "doc").unwrap();
    editor.set_participant(ParticipantNo(participant));
    editor.set_now(1_800_000_000);
    editor
}

/// Entries in order; each editor applies them all, its own included.
#[derive(Default)]
struct Log(Vec<(u32, String)>);

impl Log {
    fn apply_from(&self, from: usize, editor: &mut PdfLiveEditor, me: u32) {
        for (i, (participant, payload)) in self.0.iter().enumerate().skip(from) {
            let view = EntryView {
                seq: Some(Seq(i as u64 + 1)),
                participant: ParticipantNo(*participant),
                own: *participant == me,
                stamp: Some(RoomStamp { at_ms: 1_800_000_000_000 + i as i64 * 60_000, seed: 3 }),
                payload,
                rank: Some(*participant),
                seen: Seq(i as u64),
            };
            let outcome = editor.apply(&view).expect("no editor stops");

            assert!(matches!(outcome.effect, Effect::Applied | Effect::NoEffect { .. }));
        }
    }
}

/// The checkpoint at the end of log, stamped like its last entry.
fn checkpoint(editor: &PdfLiveEditor, log: &Log, full: bool) -> CheckpointOut {
    let at = log.0.len() as u64;
    let stamp = RoomStamp { at_ms: 1_800_000_000_000 + at.saturating_sub(1) as i64 * 60_000, seed: 3 };
    write_checkpoint(&editor.snapshot(), Seq(at), stamp, full).unwrap()
}

fn blank(pages: usize) -> Arc<Vec<u8>> {
    Session::new().with_clock(|| CLOCK).create_blank(612.0, 792.0, pages).unwrap()
}

fn note_index(editor: &PdfLiveEditor, page: usize, n: usize) -> Option<usize> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.page == page && a.subtype == "Text").nth(n).map(|a| a.index)
}

fn notes(editor: &PdfLiveEditor) -> Vec<(usize, Option<String>)> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.subtype == "Text").map(|a| (a.page, a.contents.clone())).collect()
}

/// `count` changes by Ann (1) and Ben (2) in turn, each applied by both at once; one of them
/// attaches a 100 KiB file, whose data travels as live media.
fn shared_history(base: &Arc<Vec<u8>>, count: usize) -> (PdfLiveEditor, PdfLiveEditor, Log) {
    let (mut ann, mut ben) = (editor(base, 1), editor(base, 2));
    let mut log = Log::default();
    let mut seed = 7u64;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % n.max(1)
    };
    for step in 0..count {
        let (me, author) = if step % 2 == 0 { (1, &mut ann) } else { (2, &mut ben) };
        let page = next(3);
        let edit = if step == count / 2 {
            // Incompressible, so the file grows by all of it.
            let mut x = 0x9E37_79B9_7F4A_7C15u64;
            let bytes: Vec<u8> = (0..100 * 1024)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect();
            Edit::AddAttachment { name: "photo.bin".into(), bytes, description: None, mime: None }
        } else {
            match (next(4), note_index(author, page, 0)) {
                (1, Some(index)) => Edit::SetAnnotationContents { page, index, text: format!("Text {step}") },
                (2, Some(index)) => Edit::MoveAnnotation { page, index, dx: 3.0, dy: 2.0 },
                (3, Some(index)) => Edit::DeleteAnnotation { page, index },
                _ => note(page, &format!("Note {step}")),
            }
        };
        let prepared = author.prepare(edit).unwrap();
        // The author uploads the media; everyone fetches it before applying.
        let media: Vec<Vec<u8>> = prepared.media.iter().filter_map(|h| author.media.bytes(h)).collect();
        for bytes in media {
            ann.media.insert(bytes.clone());
            ben.media.insert(bytes);
        }
        log.0.push((me, prepared.payload));
        log.apply_from(step, &mut ann, 1);
        log.apply_from(step, &mut ben, 2);
    }
    (ann, ben, log)
}

#[test]
fn checkpoints_are_byte_identical() {
    let (ann, ben, log) = shared_history(&blank(3), 200);
    let (a, b) = (checkpoint(&ann, &log, false), checkpoint(&ben, &log, false));

    assert_eq!(a.sha256, b.sha256, "the same file from every editor");
    assert_eq!(a.session_sha256, b.session_sha256);
    assert_eq!(a.bytes, b.bytes);
    assert!(a.bytes.len() > 100 * 1024, "the attachment's data is in the file");
}

#[test]
fn checkpoint_reopens_with_every_change() {
    let (mut ann, _, mut log) = shared_history(&blank(3), 40);
    let checkpoint = checkpoint(&ann, &log, false);
    let mut late = PdfLiveEditor::open_checkpoint(
        Session::new().with_clock(|| CLOCK),
        "room.pdf",
        Arc::new(checkpoint.bytes.clone()),
        &checkpoint.session_data,
        "doc",
    )
    .unwrap();
    late.set_participant(ParticipantNo(3));
    assert_eq!(notes(&late), notes(&ann));

    assert_eq!(fingerprint(&late.snapshot()), fingerprint(&ann.snapshot()), "the reopened state agrees");
    // A change after the checkpoint applies alike to an editor that never reloaded.
    let edit = note(2, "After the checkpoint");
    let from = log.0.len();
    log.0.push((1, ann.prepare(edit).unwrap().payload));
    log.apply_from(from, &mut ann, 1);
    log.apply_from(from, &mut late, 3);
    assert_eq!(notes(&late), notes(&ann));
    assert_eq!(fingerprint(&late.snapshot()), fingerprint(&ann.snapshot()));
}

/// Six pages of text from another PDF maker (PyMuPDF), not PdfCraft's own blank pages: found in
/// the browser check, where a newcomer from the checkpoint saw one empty page.
#[test]
fn a_newcomer_from_another_makers_file_sees_every_page() {
    let base = Arc::new(include_bytes!("../data/other-maker-pages.pdf").to_vec());
    let mut ann = editor(&base, 1);
    let pages = |editor: &PdfLiveEditor| editor.session().get(editor.doc()).unwrap().info.pages.len();
    assert_eq!(pages(&ann), 6);
    let mut log = Log::default();
    log.0.push((1, ann.prepare(note(0, "From Ann")).unwrap().payload));
    log.apply_from(0, &mut ann, 1);
    let checkpoint = checkpoint(&ann, &log, false);
    let late = PdfLiveEditor::open_checkpoint(
        Session::new().with_clock(|| CLOCK),
        "room.pdf",
        Arc::new(checkpoint.bytes.clone()),
        &checkpoint.session_data,
        "doc",
    )
    .unwrap();

    assert_eq!(pages(&late), 6, "the newcomer has every page");
    assert_eq!(notes(&late), notes(&ann));
    assert_eq!(fingerprint(&late.snapshot()), fingerprint(&ann.snapshot()));
}

/// Found in the browser check: a person who reloaded opened the checkpoint, someone who kept
/// editing did not, and their next checkpoints numbered the new comment's objects apart.
#[test]
fn the_next_checkpoint_is_alike_from_a_reload_and_from_a_running_editor() {
    let other_maker = Arc::new(include_bytes!("../data/other-maker-pages.pdf").to_vec());
    for (name, base) in [("PdfCraft's blank page", blank(1)), ("another maker's file", other_maker)] {
        for adds_objects in [true, false] {
            let mut ann = editor(&base, 1);
            let mut log = Log::default();
            log.0.push((1, ann.prepare(note(0, "Before the reload")).unwrap().payload));
            log.apply_from(0, &mut ann, 1);
            let first = checkpoint(&ann, &log, false);
            let mut late = PdfLiveEditor::open_checkpoint(
                Session::new().with_clock(|| CLOCK),
                "room.pdf",
                Arc::new(first.bytes.clone()),
                &first.session_data,
                "doc",
            )
            .unwrap();
            late.set_participant(ParticipantNo(3));
            late.set_now(1_800_000_000);
            let edit = match (adds_objects, note_index(&late, 0, 0)) {
                (false, Some(index)) => Edit::SetAnnotationContents { page: 0, index, text: "Changed after the reload".into() },
                _ => note(0, "After the reload"),
            };
            let from = log.0.len();
            log.0.push((3, late.prepare(edit).unwrap().payload));
            log.apply_from(from, &mut ann, 1);
            log.apply_from(from, &mut late, 3);
            let (a, b) = (checkpoint(&ann, &log, false), checkpoint(&late, &log, false));

            assert!(a.bytes == b.bytes, "{name}, new objects {adds_objects}: the same file from the running editor and the reloaded one");
            assert_eq!(a.session_data, b.session_data, "{name}, new objects {adds_objects}");
        }
    }
}

fn signed_blank() -> Arc<Vec<u8>> {
    let key = PrivateKey::generate_p256().unwrap();
    let name = Name::build("Live tester", "", "", "", "");
    let from = Time { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
    let certificate = Certificate::self_signed(&name, &key, from, 1, &[1]).unwrap();
    let id = DigitalId { key, certificate, chain: Vec::new(), friendly_name: None };
    let mut session = Session::new().with_clock(|| CLOCK);
    let doc = session.open_new("signed.pdf", blank(1)).unwrap();
    session.sign(doc, &id, SignOptions::default()).unwrap()
}

#[test]
fn checkpoint_keeps_signature_valid() {
    let base = signed_blank();
    let mut ann = editor(&base, 1);
    let mut log = Log::default();
    log.0.push((1, ann.prepare(note(0, "A comment after signing")).unwrap().payload));
    log.apply_from(0, &mut ann, 1);
    let checkpoint = checkpoint(&ann, &log, false);
    assert!(checkpoint.bytes.starts_with(&base), "the signed revision is kept byte for byte");
    let mut session = Session::new().with_clock(|| CLOCK);
    let doc = session.open_new("checkpoint.pdf", Arc::new(checkpoint.bytes)).unwrap();
    let signatures = &session.get(doc).unwrap().signatures;
    assert_eq!(signatures.len(), 1);
    assert_ne!(signatures[0].status, SignatureStatus::Invalid, "a comment after signing is allowed");
}

/// Every stream of `bytes`, decoded, joined.
fn all_text(bytes: &[u8]) -> Vec<u8> {
    let doc = Document::open(Arc::new(bytes.to_vec())).unwrap();
    let mut out = bytes.to_vec();
    for num in doc.object_numbers() {
        if let Ok(object) = doc.try_get(num)
            && let pdfcraft_cos::Object::Stream(stream) = &*object
            && let Ok(data) = stream.decoded()
        {
            out.extend_from_slice(&data);
        }
    }
    out
}

#[test]
fn redaction_checkpoint_removes_text() {
    let base = Session::new().with_clock(|| CLOCK).create_from_text("Minutes", "The secret word is pelican. Nothing else.").unwrap();
    assert!(all_text(&base).windows(7).any(|w| w == b"pelican"), "the base holds the word");
    let mut ann = editor(&base, 1);
    let mut log = Log::default();
    let shape = Shape::Redact { quads: vec![[0.0, 792.0, 612.0, 792.0, 0.0, 0.0, 612.0, 0.0]], overlay: String::new(), look: OverlayLook::default() };
    let style = Style::default_for(&shape);
    let mark = Edit::AddAnnotation(NewAnnotation { page: 0, style, shape, contents: String::new(), author: "Ann".into() });
    log.0.push((1, ann.prepare(mark).unwrap().payload));
    log.apply_from(0, &mut ann, 1);
    log.0.push((1, ann.prepare(Edit::ApplyRedactions { pages: None }).unwrap().payload));
    log.apply_from(1, &mut ann, 1);
    let checkpoint = checkpoint(&ann, &log, false);
    assert!(!all_text(&checkpoint.bytes).windows(7).any(|w| w == b"pelican"), "the redacted word is gone from every stream");
    // The rewrite renumbered the file; the identities follow the objects.
    let late = PdfLiveEditor::open_checkpoint(
        Session::new().with_clock(|| CLOCK),
        "room.pdf",
        Arc::new(checkpoint.bytes.clone()),
        &checkpoint.session_data,
        "doc",
    )
    .unwrap();

    assert_eq!(fingerprint(&late.snapshot()), fingerprint(&ann.snapshot()), "the rewritten state agrees");
    // Every editor writes the next checkpoint alike, whether it saw the redaction or joined
    // from the rewrite: after a redaction, each checkpoint is a rewrite.
    let at = Seq(log.0.len() as u64 + 1);
    let stamp = RoomStamp { at_ms: 1_900_000_000_000, seed: 3 };
    let late_next = write_checkpoint(&late.snapshot(), at, stamp, false).unwrap();
    let ann_next = write_checkpoint(&ann.snapshot(), at, stamp, false).unwrap();
    assert!(late_next.bytes == ann_next.bytes, "the late editor's next checkpoint is the same file");
    assert_eq!(late_next.session_data, ann_next.session_data);
    assert!(!all_text(&late_next.bytes).windows(7).any(|w| w == b"pelican"));
}

/// A rewrite keeps what nobody refers to (an Undo may bring it back), and the identities of a
/// newcomer who joins from it follow those objects too (review I7).
#[test]
fn a_newcomer_from_a_rewrite_can_take_back_an_unlinked_comment() {
    let base = Session::new().with_clock(|| CLOCK).create_from_text("Minutes", "The secret word is pelican. Nothing else.").unwrap();
    let mut ann = editor(&base, 1);
    let mut log = Log::default();
    // A redaction makes every later checkpoint a rewrite.
    let shape = Shape::Redact { quads: vec![[0.0, 792.0, 612.0, 792.0, 0.0, 0.0, 612.0, 0.0]], overlay: String::new(), look: OverlayLook::default() };
    let style = Style::default_for(&shape);
    let mark = Edit::AddAnnotation(NewAnnotation { page: 0, style, shape, contents: String::new(), author: "Ann".into() });
    log.0.push((1, ann.prepare(mark).unwrap().payload));
    log.apply_from(0, &mut ann, 1);
    log.0.push((1, ann.prepare(Edit::ApplyRedactions { pages: None }).unwrap().payload));
    log.apply_from(1, &mut ann, 1);
    log.0.push((1, ann.prepare(note(0, "Keep me")).unwrap().payload));
    log.apply_from(2, &mut ann, 1);
    let Undo::Ready { prepared, .. } = ann.undo().unwrap() else { panic!("the note can be undone") };
    log.0.push((1, prepared.payload));
    log.apply_from(3, &mut ann, 1);
    assert!(notes(&ann).is_empty());
    let checkpoint = checkpoint(&ann, &log, false);
    let mut late =
        PdfLiveEditor::open_checkpoint(Session::new().with_clock(|| CLOCK), "room.pdf", Arc::new(checkpoint.bytes), &checkpoint.session_data, "doc")
            .unwrap();
    late.set_participant(ParticipantNo(2));
    let Undo::Ready { prepared, .. } = ann.redo().unwrap() else { panic!("the note can be redone") };
    let at = log.0.len();
    log.0.push((1, prepared.payload));
    log.apply_from(at, &mut ann, 1);
    log.apply_from(at, &mut late, 2);
    assert_eq!(notes(&ann), [(0, Some("Keep me".to_string()))]);
    assert_eq!(notes(&late), notes(&ann), "the newcomer applies the Redo too");
    assert_eq!(fingerprint(&late.snapshot()), fingerprint(&ann.snapshot()));
}

#[test]
fn session_data_under_8_mib_for_corpus() {
    assert_eq!(MAX_SESSION_DATA, 8 * 1024 * 1024);
    for (name, bytes) in corpus() {
        let mut ann = editor(&bytes, 1);
        let mut log = Log::default();
        for i in 0..5 {
            log.0.push((1, ann.prepare(note(0, &format!("Note {i}"))).unwrap().payload));
            log.apply_from(i, &mut ann, 1);
        }
        let checkpoint = checkpoint(&ann, &log, false);
        assert!(checkpoint.session_data.len() < MAX_SESSION_DATA, "{name}: {} bytes", checkpoint.session_data.len());
    }
}

#[test]
fn fingerprint_matches_across_editors() {
    let (mut ann, ben, mut log) = shared_history(&blank(3), 30);
    assert_eq!(fingerprint(&ann.snapshot()), fingerprint(&ben.snapshot()));
    let from = log.0.len();
    log.0.push((1, ann.prepare(note(0, "Only Ann applies this")).unwrap().payload));
    log.apply_from(from, &mut ann, 1);
    assert_ne!(fingerprint(&ann.snapshot()), fingerprint(&ben.snapshot()), "a different state fingerprints differently");
}

/// A PDF of our own with only an owner password, made here: it opens without asking, and a save
/// of it encrypts every string, which reads back spelled in hexadecimal.
fn restricted() -> Arc<Vec<u8>> {
    let mut session = Session::new().with_clock(|| CLOCK);
    let plain = session.create_from_text("Minutes", "The secret word is pelican. Nothing else.").unwrap();
    let doc = session.open_new("restricted.pdf", plain).unwrap();
    let protection = Protection { permissions_password: Some("test-owner".into()), changes: Changes::AnyExceptExtract, ..Protection::default() };
    session.apply(doc, Edit::Protect(protection)).unwrap();
    let bytes = session.save_bytes(doc).unwrap();
    assert!(Document::open(bytes.clone()).unwrap().security().is_some(), "the base is encrypted");
    bytes
}

fn join(checkpoint: &CheckpointOut, participant: u32) -> PdfLiveEditor {
    let session = Session::new().with_clock(|| CLOCK);
    let bytes = Arc::new(checkpoint.bytes.clone());
    let mut late = PdfLiveEditor::open_checkpoint(session, "room.pdf", bytes, &checkpoint.session_data, "doc").unwrap();
    late.set_participant(ParticipantNo(participant));
    late.set_now(1_800_000_000);
    late
}

/// One who kept editing and one who joined from a checkpoint hold the same strings spelled
/// differently, above all in an encrypted file: they still agree and write the same bytes,
/// before and after a redaction rewrites the file.
#[test]
fn a_newcomer_to_an_encrypted_file_agrees_with_those_already_there() {
    let base = restricted();
    let mut ann = editor(&base, 1);
    assert_eq!(ann.read_only(), None);
    let mut log = Log::default();
    log.0.push((1, ann.prepare(note(0, "Plain words ) ( \\ and a\ttab")).unwrap().payload));
    log.apply_from(0, &mut ann, 1);
    log.0.push((1, ann.prepare(note(0, "Ελληνικά, 日本語")).unwrap().payload));
    log.apply_from(1, &mut ann, 1);
    let mut cara = join(&checkpoint(&ann, &log, false), 3);
    let alike = |ann: &PdfLiveEditor, cara: &PdfLiveEditor, log: &Log, when: &str| {
        assert_eq!(fingerprint(&cara.snapshot()), fingerprint(&ann.snapshot()), "{when}: fingerprints");
        let (a, c) = (checkpoint(ann, log, false), checkpoint(cara, log, false));
        assert!(a.bytes == c.bytes, "{when}: the same file");
        assert_eq!(a.session_data, c.session_data, "{when}");
    };
    alike(&ann, &cara, &log, "just joined");

    log.0.push((3, cara.prepare(note(0, "From Cara")).unwrap().payload));
    log.apply_from(2, &mut ann, 1);
    log.apply_from(2, &mut cara, 3);
    alike(&ann, &cara, &log, "after an entry");

    let shape =
        Shape::Redact { quads: vec![[0.0, 792.0, 612.0, 792.0, 0.0, 700.0, 612.0, 700.0]], overlay: String::new(), look: OverlayLook::default() };
    let style = Style::default_for(&shape);
    let mark = Edit::AddAnnotation(NewAnnotation { page: 0, style, shape, contents: String::new(), author: "Ann".into() });
    for edit in [mark, Edit::ApplyRedactions { pages: None }] {
        let from = log.0.len();
        log.0.push((1, ann.prepare(edit).unwrap().payload));
        log.apply_from(from, &mut ann, 1);
        log.apply_from(from, &mut cara, 3);
    }
    alike(&ann, &cara, &log, "after a redaction");

    // Someone who joins from the rewrite agrees too, and the rewrite after it is alike.
    let dan = join(&checkpoint(&ann, &log, false), 4);
    alike(&ann, &dan, &log, "joined after the redaction");
}
