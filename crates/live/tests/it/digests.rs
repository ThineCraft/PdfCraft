//! The desktop and the browser write the same checkpoint bytes from the same log: a room lets
//! either verify the other's, and different bytes end the session.
//!
//! [`LOG`] is a recorded session made by [`record`] (our own work: the base PDF, the pictures and
//! the attachment are all generated here), and `fixtures/checkpoint-digests.json` pins what it
//! writes. Both run natively and on wasm32 against the same two files. To write them again,
//! natively:
//! `cargo test -p pdfcraft-live --test it write_checkpoint_log -- --ignored`, then
//! `cargo test -p pdfcraft-live --test it write_checkpoint_digests -- --ignored`.

use std::sync::Arc;

use base64::Engine as _;
use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, LiveEditor, Stamp as RoomStamp};
use live_seat::{Agreed, SeatAdapter};
use pdfcraft_engine::measure::{self, Kind, Scale};
use pdfcraft_engine::{
    AddedText, Edit, FieldValue, LineEnding, MarkFile, NewAnnotation, NewField, NoteIcon, OverlayLook, Session, Shape, StampKind, StatusCaptions,
    Style, Watermark,
};
use pdfcraft_live::checkpoint::fingerprint;
use pdfcraft_live::editor::{PdfLiveEditor, Prepared, Undo};
use pdfcraft_live::seat::PdfSeatAdapter;
use pdfcraft_sign::{Certificate, Name, PrivateKey, Time};
use protocol::live::ParticipantNo;
use serde::{Deserialize, Serialize};
use serde_json::json;

const LOG: &str = include_str!("../data/checkpoint-log.json");
const CLOCK: i64 = 1_700_000_000;
const START_MS: i64 = 1_800_000_000_000;

#[derive(Serialize, Deserialize, PartialEq)]
struct Recorded {
    /// The room's base PDF, base64.
    base: String,
    /// How many entries come before the redaction, which makes every later checkpoint a rewrite.
    before_redaction: usize,
    entries: Vec<Frame>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Frame {
    participant: u32,
    at_ms: i64,
    payload: String,
    /// Live media the entry names, base64.
    media: Vec<String>,
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unbase64(text: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(text).expect("base64")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Bytes no compressor shortens much (xorshift).
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A small RGBA PNG with a soft edge, its image data in one stored zlib block.
fn picture(side: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = !0u32;
        for &byte in &out[start..] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
    }
    let mut rows = Vec::new();
    for y in 0..side {
        rows.push(0);
        for x in 0..side {
            rows.extend_from_slice(&[(x * 255 / side) as u8, (y * 255 / side) as u8, 128, (64 + x * y) as u8]);
        }
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &rows {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    let len = u16::try_from(rows.len()).expect("one stored block");
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&rows);
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut header = Vec::new();
    header.extend_from_slice(&side.to_be_bytes());
    header.extend_from_slice(&side.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// How the person at each editor has set PdfCraft up.
#[derive(Clone, Copy, PartialEq)]
enum Setup {
    /// What a browser has.
    Bare,
    /// What the desktop app sets on its session and documents.
    Desktop,
}

fn open(base: &Arc<Vec<u8>>, participant: u32, setup: Setup) -> PdfLiveEditor {
    let mut session = Session::new().with_clock(|| CLOCK);
    if setup == Setup::Desktop {
        let key = PrivateKey::generate_p256().expect("a key");
        let from = Time { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
        let name = Name::build("Trusted by this desktop", "", "", "", "");
        let certificate = Certificate::self_signed(&name, &key, from, 1, &[1]).expect("a certificate");
        session.set_trusted_certificates(vec![certificate]);
        session.set_signature_captions(StatusCaptions::default());
        session.set_date_format("dd.mm.yyyy").expect("a date format");
        session.set_date_language(Some("de")).expect("a date language");
        session.set_field_highlight(true);
    }
    let mut editor = PdfLiveEditor::open(session, "room.pdf", base.clone(), "doc").expect("the base opens");
    if setup == Setup::Desktop {
        let doc = editor.doc();
        editor.session_mut().set_javascript_view(doc, 137.5, true, 1);
        editor.session_mut().set_hide_comments(doc, true);
    }
    editor.set_participant(ParticipantNo(participant));
    editor
}

fn apply(editor: &mut PdfLiveEditor, me: u32, seq: usize, frame: &Frame) {
    for media in &frame.media {
        editor.media.insert(unbase64(media));
    }
    let view = EntryView {
        seq: Some(Seq(seq as u64)),
        participant: ParticipantNo(frame.participant),
        own: frame.participant == me,
        stamp: Some(RoomStamp { at_ms: frame.at_ms, seed: 3 }),
        payload: &frame.payload,
        rank: Some(frame.participant),
        seen: Seq(seq as u64 - 1),
    };
    let outcome = editor.apply(&view).expect("no editor stops");
    assert!(matches!(outcome.effect, Effect::Applied), "entry {seq}: {:?}", outcome.effect);
}

/// Two people, Ann (1) and Ben (2), and the log of what they do. Their names are part of the
/// edits, as who did them, so they are the same however each has set PdfCraft up.
struct Room {
    editors: [PdfLiveEditor; 2],
    log: Vec<Frame>,
}

impl Room {
    fn send(&mut self, me: usize, prepared: Prepared) {
        let media = prepared.media.iter().map(|hash| base64(&self.editors[me].media.bytes(hash).expect("the author has it"))).collect();
        self.push(me, prepared.payload, media);
    }

    fn push(&mut self, me: usize, payload: String, media: Vec<String>) {
        let participant = me as u32 + 1;
        let at_ms = START_MS + self.log.len() as i64 * 60_000 + 137;
        self.log.push(Frame { participant, at_ms, payload, media });
        let seq = self.log.len();
        for (i, editor) in self.editors.iter_mut().enumerate() {
            apply(editor, i as u32 + 1, seq, &self.log[seq - 1]);
        }
    }

    /// One edit, then its holds let go, so that the next person is never refused.
    fn edit(&mut self, me: usize, edit: Edit) {
        self.editors[me].set_now((START_MS + self.log.len() as i64 * 60_000) / 1000);
        let what = format!("{edit:?}");
        let prepared = self.editors[me].prepare(edit).unwrap_or_else(|e| panic!("{e}: {what:.200}"));
        self.send(me, prepared);
        self.release(me);
    }

    fn release(&mut self, me: usize) {
        let held = self.editors[me].own_holds();
        if !held.is_empty() {
            let release = self.editors[me].release(&held);
            self.push(me, release, Vec::new());
        }
    }

    fn annotate(&mut self, me: usize, page: usize, shape: Shape, contents: &str) {
        let style = Style::default_for(&shape);
        let author = ["Ann", "Ben"][me].to_owned();
        self.edit(me, Edit::AddAnnotation(NewAnnotation { page, style, shape, contents: contents.into(), author }));
    }

    /// Where the `n`th annotation of `subtype` on `page` is in the page's list.
    fn index(&self, me: usize, page: usize, subtype: &str, n: usize) -> usize {
        let editor = &self.editors[me];
        let doc = editor.session().get(editor.doc()).expect("open");
        doc.info.annotations.iter().filter(|a| a.page == page && a.subtype == subtype).nth(n).map(|a| a.index).expect("the annotation")
    }
}

/// The session [`LOG`] records: everything PdfCraft computes with fractions on the way to an
/// entry is in it.
fn record(setup: Setup) -> Recorded {
    let base = Session::new()
        .with_clock(|| CLOCK)
        .create_from_text("Minutes", &"The secret word is pelican. The meeting began at nine and ended at noon. ".repeat(300))
        .expect("a base");
    let mut room = Room { editors: [open(&base, 1, setup), open(&base, 2, setup)], log: Vec::new() };

    // Text annotations, with text in several scripts and places no short decimal holds.
    room.annotate(0, 0, Shape::Note { at: [100.0 / 3.0, 700.1], icon: NoteIcon::Comment }, "Zoë's note — Ελληνικά, 日本語 🎈");
    room.annotate(1, 0, Shape::TextBox { rect: [72.3, 500.7, 301.9, 560.2], font_size: 11.3 }, "A text box that wraps onto a second line, 1.5 × 0.1");
    room.annotate(
        0,
        0,
        Shape::TextMarkup { kind: pdfcraft_annot::Markup::Highlight, quads: vec![[72.1, 720.3, 280.7, 720.3, 72.1, 707.9, 280.7, 707.9]] },
        "marked",
    );
    let index = room.index(1, 0, "Text", 0);
    room.edit(1, Edit::ReplyToAnnotation { page: 0, index, text: "Agreed".into(), author: "Ben".into() });

    // Ink, rubbed out in part, and shapes drawn with curves and arrow heads.
    let wave: Vec<[f64; 2]> = (0..40).map(|i| [90.0 + f64::from(i) * 7.3, 300.0 + f64::from(i * i % 17) * 2.9 + f64::from(i) / 7.0]).collect();
    room.annotate(0, 0, Shape::Ink { strokes: vec![wave, vec![[91.7, 250.1], [200.3, 263.9], [333.3, 221.7]]] }, "");
    let index = room.index(1, 0, "Ink", 0);
    room.edit(1, Edit::EraseInk { page: 0, index, path: vec![[180.3, 290.0], [190.9, 330.7]], radius: 6.7 });
    room.annotate(0, 1, Shape::Oval { rect: [101.1, 401.3, 266.7, 488.9] }, "oval");
    room.annotate(1, 1, Shape::Polygon { vertices: vec![[90.1, 90.3], [210.7, 101.9], [180.3, 222.2], [95.5, 180.1]], cloud: true }, "cloud");
    room.annotate(0, 1, Shape::Line { from: [300.1, 300.2], to: [433.7, 391.3], start: LineEnding::None, end: LineEnding::OpenArrow }, "arrow");
    room.annotate(1, 1, Shape::Stamp { rect: [320.3, 600.9, 480.1, 650.7], stamp: StampKind::Approved, by: None }, "");
    // Characters a literal string escapes, and parentheses that do not pair.
    room.annotate(0, 1, Shape::Note { at: [400.5, 100.5], icon: NoteIcon::Help }, "1) first ((( \\ back\\slash\ttab\nline\r\u{8}\u{c}\u{0}");
    for (me, kind, points) in [
        (0, Kind::Distance, vec![[100.3, 200.7], [333.3, 277.1]]),
        (1, Kind::Area, vec![[300.1, 100.2], [401.7, 111.3], [377.9, 199.9], [311.3, 166.6]]),
        (0, Kind::Radius, vec![[420.0, 420.0], [470.7, 449.3], [431.1, 501.9]]),
    ] {
        let scale = Scale::new(1.0 / 28.346, "cm", 3).expect("a scale");
        let style = Style::default_for(&Shape::Line { from: [0.0, 0.0], to: [1.0, 1.0], start: LineEnding::None, end: LineEnding::None });
        let author = ["Ann", "Ben"][me].to_owned();
        room.edit(me, Edit::AddMeasurement(measure::NewMeasurement { page: 2, kind, points, scale, style, label: String::new(), author }));
    }
    let index = room.index(1, 1, "Circle", 0);
    room.edit(1, Edit::MoveAnnotation { page: 1, index, dx: 0.1, dy: 1.0 / 3.0 });
    let index = room.index(0, 1, "Circle", 0);
    room.edit(0, Edit::ResizeAnnotation { page: 1, index, rect: [111.1, 411.1, 288.8, 499.9] });
    let index = room.index(1, 1, "Polygon", 0);
    room.edit(1, Edit::StyleAnnotation { page: 1, index, color: Some([0.1, 0.2, 0.7]), opacity: Some(0.37), width: Some(1.7), endings: None });

    // A form whose total a script calculates, in decimals.
    for (me, name, y) in [(0, "a", 160.5), (1, "b", 130.5), (0, "total", 100.5)] {
        let kind = NewField::Text { multiline: false };
        room.edit(me, Edit::AddField { page: 0, rect: [100.3, y, 260.9, y + 22.2], kind, name: Some(name.into()) });
    }
    let script = "var a = Number(this.getField('a').value); var b = Number(this.getField('b').value); \
                  event.value = a * 1.1 + b / 3 + Math.sin(a) + Math.pow(1.0001, 365) + Math.exp(b) + Math.sqrt(2);";
    room.edit(1, Edit::SetFieldScript { name: "total".into(), event: "calculate".into(), script: Some(script.into()) });
    room.edit(0, Edit::SetFieldValue { name: "a".into(), value: FieldValue::Text("0.1".into()) });
    room.edit(1, Edit::SetFieldValue { name: "b".into(), value: FieldValue::Text("0.2".into()) });

    // A picture stamp, a picture and text on the page, and a watermark turned and see-through.
    let dot = Arc::new(picture(24));
    let file = MarkFile { name: "dot.png".into(), bytes: dot.clone(), page: 0 };
    let stamp = [100.5, 300.25, 233.33, 401.1];
    room.edit(0, Edit::AddCustomStamp { page: 1, rect: stamp, name: "dot".into(), file, author: "Ann".into(), line: None });
    room.edit(1, Edit::AddImage { page: 2, rect: Some([50.7, 60.3, 170.1, 140.9]), name: "dot.png".into(), bytes: dot });
    let text = AddedText {
        rect: [60.3, 200.7, 260.9, 240.1],
        text: "Added to the page".into(),
        family: Default::default(),
        bold: false,
        italic: true,
        size: 13.7,
        color: [0.2, 0.3, 0.4],
        ink: None,
        align: Default::default(),
        char_spacing: 0.3,
        font_resource: None,
        aligns: Vec::new(),
    };
    room.edit(0, Edit::AddText { page: 2, text });
    let mark = Watermark { text: "DRAFT".into(), rotation: 33.3, opacity: 0.31, offset: [1.0 / 3.0, -7.7], ..Watermark::default() };
    room.edit(1, Edit::AddWatermark { pages: vec![0, 1], settings: mark, replace: false, file: None });

    // Pages turned, put in and taken out.
    room.edit(0, Edit::RotatePages { pages: vec![0], degrees: 90 });
    room.edit(1, Edit::InsertBlankPage { at: 1, width: 595.276, height: 841.89 });
    let editor = &room.editors[0];
    let last = editor.session().get(editor.doc()).expect("open").info.pages.len() - 1;
    assert!(last > 3, "a page of text to take out that nothing else is on");
    room.edit(0, Edit::DeletePages { pages: vec![last] });

    // Files attached: one small, one that travels as live media.
    room.edit(1, Edit::AddAttachment { name: "note.txt".into(), bytes: b"a small file".to_vec(), description: None, mime: None });
    room.edit(0, Edit::AddAttachment { name: "photo.bin".into(), bytes: noise(60_000), description: Some("noise".into()), mime: None });

    // Taken back and done again.
    room.annotate(1, 1, Shape::Rectangle { rect: [200.2, 200.2, 260.6, 240.4] }, "for a moment");
    for redo in [false, true, false] {
        let step = if redo { room.editors[1].redo() } else { room.editors[1].undo() };
        let Ok(Undo::Ready { prepared, .. }) = step else { panic!("Ben's rectangle can go back and forth") };
        room.send(1, prepared);
        room.release(1);
    }

    // Redaction last: from here every checkpoint is the whole file written again.
    let before_redaction = room.log.len();
    let quads = vec![[0.0, 792.0, 612.0, 792.0, 0.0, 700.3, 612.0, 700.3]];
    room.annotate(0, 2, Shape::Redact { quads, overlay: "cut".into(), look: OverlayLook::default() }, "");
    room.edit(0, Edit::ApplyRedactions { pages: None });
    room.annotate(1, 2, Shape::Note { at: [50.5, 50.5], icon: NoteIcon::Comment }, "after the redaction");

    Recorded { base: base64(&base), before_redaction, entries: room.log }
}

/// The checkpoint the seat writes of `editor` at `at`, and its digests.
fn written(editor: &PdfLiveEditor, at: usize) -> (live_seat::Checkpoint, serde_json::Value) {
    let out = PdfSeatAdapter::new("doc").checkpoint(Agreed::Editor(editor), Seq(at as u64)).expect("a checkpoint");
    let digests = json!({
        "checkpoint": hex(&out.sha256),
        "session_data": hex(&out.session_sha256),
        "fingerprint": hex(&out.entered),
        "bytes": out.bytes.len(),
    });
    (out, digests)
}

/// The log still puts in the document everything it is there to try.
fn holds_the_corpus(editor: &PdfLiveEditor) {
    let doc = editor.session().get(editor.doc()).expect("open");
    for subtype in ["Text", "FreeText", "Highlight", "Ink", "Circle", "Polygon", "Line", "Stamp"] {
        assert!(doc.info.annotations.iter().any(|a| a.subtype == subtype), "a {subtype} annotation");
    }
    // Three or more pages of text to start with, one put in and one taken out.
    assert!(doc.info.pages.len() >= 3, "pages");
    assert_eq!(doc.calculation_order().fields.len(), 1, "a calculated field");
    let total = doc.form.iter().find(|f| f.name == "total").and_then(|f| f.value.first()).expect("a total");
    assert!(total.contains('.'), "the script calculated in decimals: {total}");
    assert_eq!(doc.info.pages[0].rotation, 90, "a turned page");
    assert!(doc.info.pages[1].width < 600.0, "the blank page put in");
    assert_eq!(doc.info.attachments.len(), 2, "attached files");
}
/// What an editor that only reads [`LOG`] writes, before the redaction and at the end. Someone
/// who joins from the first checkpoint writes the same at the end.
fn replayed(setup: Setup) -> serde_json::Value {
    let log: Recorded = serde_json::from_str(LOG).expect("the log is JSON");
    let base = Arc::new(unbase64(&log.base));
    let mut reader = open(&base, 3, setup);
    let cut = log.before_redaction;
    for (i, frame) in log.entries.iter().enumerate().take(cut) {
        apply(&mut reader, 3, i + 1, frame);
    }
    holds_the_corpus(&reader);
    let (first, before) = written(&reader, cut);
    let mut joiner =
        PdfLiveEditor::open_checkpoint(Session::new().with_clock(|| CLOCK), "room.pdf", Arc::new(first.bytes), &first.session_data, "doc")
            .expect("the checkpoint opens");
    joiner.set_participant(ParticipantNo(4));
    for frame in &log.entries[..cut] {
        for media in &frame.media {
            joiner.media.insert(unbase64(media));
        }
    }
    assert_eq!(fingerprint(&joiner.snapshot()), fingerprint(&reader.snapshot()), "the joiner and the reader agree");
    for (i, frame) in log.entries.iter().enumerate().skip(cut) {
        apply(&mut reader, 3, i + 1, frame);
        apply(&mut joiner, 4, i + 1, frame);
    }
    let (_, end) = written(&reader, log.entries.len());
    assert_eq!(written(&joiner, log.entries.len()).1, end, "the joiner writes what the reader writes");
    json!({ "before_redaction": before, "end": end })
}

fn expected() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/checkpoint-digests.json")).expect("the fixture is JSON")
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn checkpoint_digests_match_fixture() {
    assert_eq!(replayed(Setup::Bare), expected());
}

/// What the desktop app sets (trusted certificates, signature wording, date settings, field
/// highlighting, hidden comments, zoom) changes neither what a person sends nor what is saved.
#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn desktop_setup_never_reaches_checkpoints() {
    assert_eq!(replayed(Setup::Desktop), expected());
    same_log(&record(Setup::Desktop));
}

/// The same edits make the same entries on this platform as in the recording: the desktop and the
/// browser compute appearances, curves, measurements and script results alike.
#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn the_same_edits_make_the_same_entries() {
    same_log(&record(Setup::Bare));
}

fn same_log(made: &Recorded) {
    let log: Recorded = serde_json::from_str(LOG).expect("the log is JSON");
    assert_eq!(made.base, log.base, "the base");
    for (i, (a, b)) in made.entries.iter().zip(&log.entries).enumerate() {
        if a != b {
            let at = a.payload.bytes().zip(b.payload.bytes()).position(|(x, y)| x != y).unwrap_or(0);
            let near = |s: &str| String::from_utf8_lossy(&s.as_bytes()[at.saturating_sub(120)..s.len().min(at + 120)]).into_owned();
            panic!("entry {i} differs at {at}:\n made {}\n log  {}", near(&a.payload), near(&b.payload));
        }
    }
    assert_eq!(made.entries.len(), log.entries.len());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
#[ignore = "writes the fixture"]
fn write_checkpoint_log() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/checkpoint-log.json");
    let text = serde_json::to_string_pretty(&record(Setup::Bare)).expect("JSON") + "\n";
    std::fs::write(path, text).expect("the log is written");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
#[ignore = "writes the fixture"]
fn write_checkpoint_digests() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/fixtures/checkpoint-digests.json");
    let text = serde_json::to_string_pretty(&replayed(Setup::Bare)).expect("JSON") + "\n";
    std::fs::write(path, text).expect("the fixture is written");
}
