//! Each person's own Undo, form calculations and live media.

use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, LiveEditor, Stamp as RoomStamp};
use pdfcraft_engine::{Edit, FieldValue, Session};
use pdfcraft_live::calc::{Person, should_recalculate};
use pdfcraft_live::checkpoint::{CheckpointError, write_checkpoint};
use pdfcraft_live::editor::{PdfLiveEditor, PrepareError, Undo};
use pdfcraft_live::entry::{Change, Entry, Target, parse, write};
use pdfcraft_live::undo::MAX_ACTIONS;
use protocol::live::ParticipantNo;

use crate::support::note;

const CLOCK: i64 = 1_700_000_000;

fn editor(bytes: &Arc<Vec<u8>>, participant: u32) -> PdfLiveEditor {
    let mut editor = PdfLiveEditor::open(Session::new().with_clock(|| CLOCK), "room.pdf", bytes.clone(), "doc").unwrap();
    editor.set_participant(ParticipantNo(participant));
    editor.set_now(1_800_000_000);
    editor
}

fn blank(pages: usize) -> Arc<Vec<u8>> {
    Session::new().with_clock(|| CLOCK).create_blank(612.0, 792.0, pages).unwrap()
}

/// A room: the log, and its editors by participant number (1, 2, ...). Entries are a minute
/// apart, so holds from earlier entries have gone stale unless kept.
struct Room {
    log: Vec<(u32, String)>,
    people: Vec<PdfLiveEditor>,
    applied: Vec<usize>,
}

impl Room {
    fn new(base: &Arc<Vec<u8>>, count: u32) -> Self {
        Room { log: Vec::new(), people: (1..=count).map(|p| editor(base, p)).collect(), applied: vec![0; count as usize] }
    }

    fn person(&mut self, participant: u32) -> &mut PdfLiveEditor {
        &mut self.people[participant as usize - 1]
    }

    /// Everyone applies what they have not yet; the effects of the last round, by person.
    fn settle(&mut self) -> Vec<Vec<Effect>> {
        let mut effects = Vec::new();
        for (index, editor) in self.people.iter_mut().enumerate() {
            let me = index as u32 + 1;
            let mut mine = Vec::new();
            for (i, (participant, payload)) in self.log.iter().enumerate().skip(self.applied[index]) {
                let view = EntryView {
                    seq: Some(Seq(i as u64 + 1)),
                    participant: ParticipantNo(*participant),
                    own: *participant == me,
                    stamp: Some(RoomStamp { at_ms: 1_800_000_000_000 + i as i64 * 60_000, seed: 3 }),
                    payload,
                    rank: Some(*participant),
                    seen: Seq(i as u64),
                };
                mine.push(editor.apply(&view).expect("no editor stops").effect);
            }
            self.applied[index] = self.log.len();
            effects.push(mine);
        }
        effects
    }

    /// `participant` makes `edit`, and everyone applies it.
    fn edit(&mut self, participant: u32, edit: Edit) {
        let payload = self.person(participant).prepare(edit).unwrap().payload;
        self.log.push((participant, payload));
        self.settle();
    }

    fn send(&mut self, participant: u32, payload: String) -> Vec<Vec<Effect>> {
        self.log.push((participant, payload));
        self.settle()
    }
}

fn notes(editor: &PdfLiveEditor) -> Vec<(usize, Option<String>)> {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.subtype == "Text").map(|a| (a.page, a.contents.clone())).collect()
}

fn note_index(editor: &PdfLiveEditor, page: usize) -> usize {
    let doc = editor.session().get(editor.doc()).unwrap();
    doc.info.annotations.iter().find(|a| a.page == page && a.subtype == "Text").unwrap().index
}

fn ready(undo: Undo) -> (String, usize, usize) {
    match undo {
        Undo::Ready { prepared, report } => (prepared.payload, report.restored, report.left),
        other => panic!("expected an undo to send, got {other:?}"),
    }
}

#[test]
fn undo_restores_own_change() {
    let mut room = Room::new(&blank(1), 2);
    room.edit(1, note(0, "First words"));
    let index = note_index(room.person(1), 0);
    room.edit(1, Edit::SetAnnotationContents { page: 0, index, text: "Second words".into() });
    let (payload, restored, left) = ready(room.person(1).undo().unwrap());
    assert_eq!((restored, left), (1, 0));
    room.send(1, payload);
    for p in 1..=2 {
        assert_eq!(notes(room.person(p)), [(0, Some("First words".to_string()))], "editor {p}");
    }
}

/// Undo of an addition takes the comment out of the page; Redo puts it back (review I4).
#[test]
fn redo_brings_back_an_undone_addition() {
    let mut room = Room::new(&blank(1), 2);
    room.edit(1, note(0, "Mine"));
    let (undo, _, _) = ready(room.person(1).undo().unwrap());
    room.send(1, undo);
    for p in 1..=2 {
        assert!(notes(room.person(p)).is_empty(), "undone on editor {p}");
    }
    let (redo, restored, left) = ready(room.person(1).redo().unwrap());
    assert_eq!(left, 0, "nothing is left out ({restored} restored)");
    room.send(1, redo);
    for p in 1..=2 {
        assert_eq!(notes(room.person(p)), [(0, Some("Mine".to_string()))], "redone on editor {p}");
    }
}

/// New comments take their dates from the room's log, not the clock's start (review I2): the
/// web host never calls `set_now`.
#[test]
fn new_comments_take_the_room_time() {
    let base = blank(1);
    let mut room = Room::new(&base, 2);
    let mut ann = PdfLiveEditor::open(Session::new().with_clock(|| CLOCK), "room.pdf", base.clone(), "doc").unwrap();
    ann.set_participant(ParticipantNo(1));
    room.people[0] = ann;
    room.edit(2, note(0, "Ben's")); // in the log at 1_800_000_000_000 ms: January 2027
    let payload = room.person(1).prepare(note(0, "Ann's")).unwrap().payload;
    assert!(payload.contains("D:2027"), "the date of the room's latest entry");
    assert!(!payload.contains("D:1970"), "never the clock's start");
}

/// A person's actions never repeat their numbers, even after their editor loads again (review
/// I5): a version is (participant, action).
#[test]
fn actions_never_repeat_after_a_reload() {
    let base = blank(1);
    let mut room = Room::new(&base, 1);
    room.edit(1, note(0, "Before"));
    let before = match parse(&room.log[0].1).unwrap() {
        Entry::Objects(change) => change.action,
        other => panic!("{other:?}"),
    };
    // The editor loads again and replays the log.
    room.people[0] = editor(&base, 1);
    room.applied[0] = 0;
    room.settle();
    let payload = room.person(1).prepare(note(0, "After")).unwrap().payload;
    let Entry::Objects(change) = parse(&payload).unwrap() else { panic!("an objects entry") };
    assert!(change.action > before, "{} after {before}", change.action);
    // And a floor from the page's clock keeps unsent ones apart too.
    room.people[0] = editor(&base, 1);
    room.person(1).set_action_floor(1_000_000);
    let payload = room.person(1).prepare(note(0, "Later")).unwrap().payload;
    let Entry::Objects(change) = parse(&payload).unwrap() else { panic!("an objects entry") };
    assert!(change.action >= 1_000_000);
}

#[test]
fn undo_leaves_what_others_changed() {
    let mut room = Room::new(&blank(1), 2);
    room.edit(1, note(0, "Ann's note"));
    let index = note_index(room.person(1), 0);
    // Moving the note moves its popup too: two objects.
    room.edit(1, Edit::MoveAnnotation { page: 0, index, dx: 40.0, dy: 30.0 });
    room.edit(2, Edit::SetAnnotationContents { page: 0, index, text: "Ben's words".into() });
    let held = held_by(room.person(2), 2);
    let release = room.person(2).release(&held);
    room.send(2, release);
    let (payload, restored, left) = ready(room.person(1).undo().unwrap());
    assert_eq!(left, 1, "the note Ben changed stays as he left it");
    assert!(restored >= 1, "the popup goes back");
    room.send(1, payload);
    assert_eq!(notes(room.person(1)), [(0, Some("Ben's words".to_string()))]);
    assert_eq!(notes(room.person(2)), notes(room.person(1)));
}

/// The targets `participant` holds, as `editor` has applied the log.
fn held_by(editor: &PdfLiveEditor, participant: u32) -> Vec<Target> {
    editor.holds().all(editor.log_ms()).filter(|(_, h)| h.participant.0 == participant).map(|(t, _)| *t).collect()
}

#[test]
fn undo_never_touches_others_hold() {
    let mut room = Room::new(&blank(1), 2);
    room.edit(1, note(0, "Ann's note"));
    let index = note_index(room.person(1), 0);
    room.edit(1, Edit::SetAnnotationContents { page: 0, index, text: "Ann's second words".into() });
    let target = held_by(room.person(1), 1)[0];
    // Ben starts editing the note (Ann's hold has gone stale): he holds it, nothing changed yet.
    let hold = write(&Entry::Objects(Change { action: 0, label: "Typing".into(), holds: vec![target], ..Change::default() })).unwrap();
    room.send(2, hold);
    assert_eq!(held_by(room.person(1), 2), [target]);
    match room.person(1).undo().unwrap() {
        Undo::Refused { left } => assert!(left >= 1),
        other => panic!("Ben holds the note: {other:?}"),
    }
    assert_eq!(notes(room.person(1)), [(0, Some("Ann's second words".to_string()))]);
}

#[test]
fn undo_step_refused_if_any_object_changed() {
    let mut room = Room::new(&blank(1), 2);
    room.edit(1, Edit::RotatePages { pages: vec![0], degrees: 90 });
    room.edit(2, Edit::RotatePages { pages: vec![0], degrees: 90 });
    match room.person(1).undo().unwrap() {
        Undo::Refused { left } => assert!(left >= 1),
        other => panic!("Ben rotated the page since: {other:?}"),
    }
    let rotation = |e: &PdfLiveEditor| {
        let doc = e.objects().unwrap();
        let pages = doc.get(doc.root().unwrap()).as_dict().unwrap().reference(b"Pages").unwrap();
        let first = doc.get(pages).as_dict().unwrap().get(b"Kids").and_then(|k| k.as_array()).unwrap()[0].as_ref().unwrap();
        doc.get(first).as_dict().unwrap().int(b"Rotate")
    };
    assert_eq!(rotation(room.person(1)), Some(180));
}

#[test]
fn history_capped_at_100() {
    assert_eq!(MAX_ACTIONS, 100);
    let mut room = Room::new(&blank(1), 1);
    for i in 0..MAX_ACTIONS + 5 {
        room.edit(1, note(0, &format!("Note {i}")));
    }
    let mut undone = 0;
    while let Undo::Ready { prepared, .. } = room.person(1).undo().unwrap() {
        room.send(1, prepared.payload);
        undone += 1;
        assert!(undone <= MAX_ACTIONS, "no more than the cap");
    }
    assert_eq!(undone, MAX_ACTIONS);
    assert_eq!(notes(room.person(1)).len(), 5, "the five oldest notes stay");
}

/// One page with fields `a` and `b` and `total`, which the form calculates as a + b.
fn sum_form() -> Arc<Vec<u8>> {
    let text = |name: &str, y: u32, aa: &str| {
        format!("<< /Type /Annot /Subtype /Widget /FT /Tx /T ({name}) /Rect [20 {y} 180 {}] /P 3 0 R /F 4 {aa} >>", y + 20)
    };
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R 6 0 R] /CO [6 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 7 0 R >> >> >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 300] >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /Annots [4 0 R 5 0 R 6 0 R] >>".to_string(),
        text("a", 250, ""),
        text("b", 220, ""),
        text("total", 190, "/AA << /C << /S /JavaScript /JS (event.value = Number\\(getField('a').value\\) + Number\\(getField('b').value\\);) >> >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_string(),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    Arc::new(out)
}

fn value(editor: &PdfLiveEditor, name: &str) -> Vec<String> {
    editor.session().get(editor.doc()).unwrap().form.iter().find(|f| f.name == name).unwrap().value.clone()
}

#[test]
fn calculated_total_catches_up() {
    let mut room = Room::new(&sum_form(), 2);
    // Ann and Ben fill a field each at the same moment, before either sees the other's.
    let fill = |name: &str, v: &str| Edit::SetFieldValue { name: name.into(), value: FieldValue::Text(v.into()) };
    let ann = room.person(1).prepare(fill("a", "2")).unwrap().payload;
    let ben = room.person(2).prepare(fill("b", "3")).unwrap().payload;
    room.log.push((1, ann));
    room.log.push((2, ben));
    let effects = room.settle();
    assert!(effects.iter().flatten().all(|e| *e == Effect::Applied), "both fields are filled: {effects:?}");
    // Ann has the lowest rank: she recalculates, and sends what it derived.
    let derived = room.person(1).recalculate().unwrap().expect("the total changes");
    room.send(1, derived.payload);
    for p in 1..=2 {
        assert_eq!(value(room.person(p), "a"), ["2"]);
        assert_eq!(value(room.person(p), "b"), ["3"]);
        assert_eq!(value(room.person(p), "total"), ["5"], "editor {p}");
    }
    assert!(room.person(1).recalculate().unwrap().is_none(), "nothing more to derive");
}

/// D516: the sender's entry carries what the form calculated from it, so someone filling a
/// form alone (or the lowest-ranked person) sees the total without anyone recalculating.
#[test]
fn a_lone_filler_sees_the_total() {
    let mut room = Room::new(&sum_form(), 1);
    let fill = |name: &str, v: &str| Edit::SetFieldValue { name: name.into(), value: FieldValue::Text(v.into()) };
    let first = room.person(1).prepare(fill("a", "2")).unwrap().payload;
    room.send(1, first);
    assert_eq!(value(room.person(1), "total"), ["2"], "the sender's own entry sets the total");
    let second = room.person(1).prepare(fill("b", "3")).unwrap().payload;
    room.send(1, second);
    assert_eq!(value(room.person(1), "total"), ["5"]);
    assert!(room.person(1).recalculate().unwrap().is_none(), "nothing is left to derive");
}

#[test]
fn only_lowest_editing_rank_recalculates() {
    let person =
        |participant: u32, rank: u32, connected: bool, may_edit: bool| Person { participant: ParticipantNo(participant), rank, connected, may_edit };
    let people = [person(1, 1, false, true), person(2, 2, true, false), person(3, 3, true, true), person(4, 4, true, true)];
    assert!(!should_recalculate(ParticipantNo(1), &people), "not connected");
    assert!(!should_recalculate(ParticipantNo(2), &people), "may not edit");
    assert!(should_recalculate(ParticipantNo(3), &people));
    assert!(!should_recalculate(ParticipantNo(4), &people));
    assert!(!should_recalculate(ParticipantNo(9), &people), "not in the room");
}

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

#[test]
fn checkpoint_fails_without_media() {
    let mut room = Room::new(&blank(1), 2);
    let attach = Edit::AddAttachment { name: "photo.bin".into(), bytes: noise(100 * 1024), description: None, mime: None };
    let prepared = room.person(1).prepare(attach).unwrap();
    assert_eq!(prepared.media.len(), 1, "the data travels as live media");
    let hash = prepared.media[0];
    room.log.push((1, prepared.payload));
    // Ben has not fetched the media yet: he shows a placeholder and cannot write a checkpoint.
    let effects = room.settle();
    assert_eq!(effects[1], [Effect::Applied]);
    assert_eq!(room.person(2).missing_media(), [hash]);
    let stamp = RoomStamp { at_ms: 1_800_000_000_000, seed: 3 };
    let without = write_checkpoint(&room.person(2).snapshot(), Seq(1), stamp, false);
    assert!(matches!(without, Err(CheckpointError::MissingMedia)), "{:?}", without.err());
    // Once it arrives, his checkpoint is Ann's.
    let bytes = room.person(1).media.bytes(&hash).unwrap();
    room.person(2).media_arrived(hash, bytes).unwrap();
    assert!(room.person(2).missing_media().is_empty());
    let ann = write_checkpoint(&room.person(1).snapshot(), Seq(1), stamp, false).unwrap();
    let ben = write_checkpoint(&room.person(2).snapshot(), Seq(1), stamp, false).unwrap();
    assert_eq!(ann.sha256, ben.sha256);
}

#[test]
fn attachment_over_32_mib_refused_with_text() {
    let mut room = Room::new(&blank(1), 1);
    let attach = Edit::AddAttachment { name: "big.bin".into(), bytes: vec![0; 32 * 1024 * 1024 + 1], description: None, mime: None };
    let error = room.person(1).prepare(attach).unwrap_err();
    assert!(matches!(error, PrepareError::TooLarge), "{error:?}");
    assert_eq!(error.to_string(), "Files over 32 MB can't be added while editing together.");
}
