//! Holds, races and document steps, judged from the log alike on every editor.

use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, LiveEditor, Outcome, Stamp as RoomStamp};
use pdfcraft_engine::{AddedText, Edit, Session};
use pdfcraft_live::editor::{LiveNotice, PdfLiveEditor};
use pdfcraft_live::entry::{Entry, Target, parse};
use pdfcraft_live::holds::{RACE_WINDOW_MS, STALE_MS};
use protocol::live::ParticipantNo;

use crate::support::note;

const T0: i64 = 1_800_000_000_000;

struct Person {
    editor: PdfLiveEditor,
    participant: u32,
    rank: u32,
    /// Log entries applied so far: what this person has seen.
    applied: usize,
}

fn person(base: &Arc<Vec<u8>>, participant: u32, rank: u32) -> Person {
    let session = Session::new().with_clock(|| 1_700_000_000);
    let mut editor = PdfLiveEditor::open(session, "room.pdf", base.clone(), "doc").unwrap();
    editor.set_participant(ParticipantNo(participant));
    editor.set_rank(rank);
    editor.set_now(1_800_000_000);
    Person { editor, participant, rank, applied: 0 }
}

struct Sent {
    participant: u32,
    rank: u32,
    seen: u64,
    at_ms: i64,
    payload: String,
}

#[derive(Default)]
struct Room {
    log: Vec<Sent>,
}

impl Room {
    /// `who` makes `edit` at log time `at_ms`, having seen what they have applied.
    fn send(&mut self, who: &mut Person, edit: Edit, at_ms: i64) -> Vec<Target> {
        let payload = who.editor.prepare(edit).unwrap().payload;
        let holds = match parse(&payload).unwrap() {
            Entry::Objects(change) | Entry::Step(change) | Entry::Derived(change) => change.holds,
            _ => Vec::new(),
        };
        self.send_raw(who, payload, at_ms);
        holds
    }

    /// `who` sets the text of the first note on page 0.
    fn say(&mut self, who: &mut Person, text: &str, at_ms: i64) -> Vec<Target> {
        let edit = set_text(who, text);
        self.send(who, edit, at_ms)
    }

    fn send_raw(&mut self, who: &Person, payload: String, at_ms: i64) {
        self.log.push(Sent { participant: who.participant, rank: who.rank, seen: who.applied as u64, at_ms, payload });
    }

    /// Apply what `who` has not applied yet.
    fn catch_up(&self, who: &mut Person) -> Vec<Outcome> {
        let from = who.applied;
        who.applied = self.log.len();
        self.log[from..]
            .iter()
            .enumerate()
            .map(|(i, sent)| {
                let view = EntryView {
                    seq: Some(Seq((from + i + 1) as u64)),
                    participant: ParticipantNo(sent.participant),
                    own: sent.participant == who.participant,
                    stamp: Some(RoomStamp { at_ms: sent.at_ms, seed: 1 }),
                    payload: &sent.payload,
                    rank: Some(sent.rank),
                    seen: Seq(sent.seen),
                };
                who.editor.apply(&view).expect("no editor stops")
            })
            .collect()
    }
}

fn blank(pages: usize) -> Arc<Vec<u8>> {
    Session::new().with_clock(|| 1_700_000_000).create_blank(612.0, 792.0, pages).unwrap()
}

fn texts(who: &Person, page: usize) -> Vec<Option<String>> {
    let doc = who.editor.session().get(who.editor.doc()).unwrap();
    doc.info.annotations.iter().filter(|a| a.page == page && a.subtype == "Text").map(|a| a.contents.clone()).collect()
}

fn first_note(who: &Person, page: usize) -> usize {
    let doc = who.editor.session().get(who.editor.doc()).unwrap();
    doc.info.annotations.iter().find(|a| a.page == page && a.subtype == "Text").map(|a| a.index).unwrap()
}

fn set_text(who: &Person, text: &str) -> Edit {
    Edit::SetAnnotationContents { page: 0, index: first_note(who, 0), text: text.into() }
}

fn why(outcome: &Outcome) -> &str {
    match &outcome.effect {
        Effect::NoEffect { reason } => reason,
        Effect::Applied => "",
    }
}

/// A room of Ann (1), Ben (2) and Cy (3), ranks as numbers, with one note Cy wrote long ago.
fn room_with_note() -> (Room, Person, Person, Person) {
    let base = blank(2);
    let (mut ann, mut ben, mut cy) = (person(&base, 1, 1), person(&base, 2, 2), person(&base, 3, 3));
    let mut room = Room::default();
    room.send(&mut cy, note(0, "Cy's note"), T0 - 10 * STALE_MS);
    for who in [&mut ann, &mut ben, &mut cy] {
        room.catch_up(who);
    }
    (room, ann, ben, cy)
}

#[test]
fn first_change_takes_hold() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    let held = room.say(&mut ann, "Ann's", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    assert!(matches!(held.as_slice(), [Target::Comment(_)]));
    for who in [&ann, &ben] {
        let holder = who.editor.holds().holder(&held[0], T0 + 1).expect("the comment is held");
        assert_eq!(holder.participant, ParticipantNo(1));
    }
}

#[test]
fn held_target_refused_with_holder() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    room.say(&mut ann, "Ann's", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    // Ben has seen Ann's change: no race, the comment is Ann's for now.
    room.say(&mut ben, "Ben's", T0 + 5_000);
    let outcomes = room.catch_up(&mut ben);
    room.catch_up(&mut ann);
    let reason = why(&outcomes[0]);
    assert!(reason.contains("held") && reason.contains("\"by\":1") && reason.contains("Ben's"), "{reason}");
    assert_eq!(texts(&ann, 0), vec![Some("Ann's".to_owned())]);
    assert_eq!(texts(&ben, 0), texts(&ann, 0));
}

#[test]
fn race_lower_rank_wins() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    // Ben (rank 2) is first in the log; Ann (rank 1) changed the same comment within the race
    // window without having seen Ben's change.
    let ann_edit = set_text(&ann, "Ann's");
    room.say(&mut ben, "Ben's", T0);
    room.send(&mut ann, ann_edit, T0 + RACE_WINDOW_MS / 2);
    let ben_outcomes = room.catch_up(&mut ben);
    room.catch_up(&mut ann);
    assert!(ben_outcomes.iter().all(|o| o.effect == Effect::Applied));
    assert_eq!(texts(&ann, 0), vec![Some("Ann's".to_owned())]);
    assert_eq!(texts(&ben, 0), texts(&ann, 0), "every editor shows the lower rank's text");
    let notices = ben.editor.take_notices();
    assert!(
        notices.iter().any(|n| matches!(n, LiveNotice::RaceLost { winner: 1, rank: 1, kept_text: Some(t) } if t == "Ben's")),
        "Ben is told, with his text to copy: {notices:?}"
    );
    assert!(ann.editor.take_notices().is_empty());
}

#[test]
fn race_same_rank_first_wins() {
    let (mut room, mut ann, _, _) = room_with_note();
    // Ann in a second tab: another participant number, the same rank.
    let base = blank(2);
    let mut tab = person(&base, 4, 1);
    room.catch_up(&mut tab);
    let tab_edit = set_text(&tab, "From the tab");
    room.say(&mut ann, "First", T0);
    room.send(&mut tab, tab_edit, T0 + 100);
    let outcomes = room.catch_up(&mut tab);
    room.catch_up(&mut ann);
    assert!(!why(&outcomes[1]).is_empty(), "the later change made without seeing the first does nothing");
    assert_eq!(texts(&ann, 0), vec![Some("First".to_owned())]);
    assert_eq!(texts(&tab, 0), texts(&ann, 0));
}

#[test]
fn rejoined_person_keeps_rank() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    room.say(&mut ann, "Before", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    // Ann comes back with a new participant number; her rank is still 1, so the hold is hers.
    let base = blank(2);
    let mut back = person(&base, 5, 1);
    room.catch_up(&mut back);
    room.say(&mut back, "After", T0 + 3_000);
    let outcomes = room.catch_up(&mut back);
    room.catch_up(&mut ben);
    assert_eq!(outcomes[0].effect, Effect::Applied);
    assert_eq!(texts(&ben, 0), vec![Some("After".to_owned())]);
}

#[test]
fn stale_reconnect_is_not_a_race() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    // Ann made a change long ago, offline; Ben changed the comment since.
    let ann_edit = set_text(&ann, "Old words");
    room.say(&mut ben, "Ben's", T0);
    room.send(&mut ann, ann_edit, T0 + 60_000);
    let outcomes = room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    assert!(!why(&outcomes[1]).is_empty(), "a change that arrives a minute later is no race: refused");
    assert_eq!(texts(&ann, 0), vec![Some("Ben's".to_owned())]);
    assert!(ben.editor.take_notices().is_empty(), "Ben lost nothing");
}

#[test]
fn hold_goes_stale_after_30_s() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    room.say(&mut ann, "Ann's", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    room.say(&mut ben, "Ben's", T0 + STALE_MS + 1_000);
    assert_eq!(room.catch_up(&mut ben)[0].effect, Effect::Applied);
    assert_eq!(texts(&ben, 0), vec![Some("Ben's".to_owned())]);
}

#[test]
fn release_frees_at_once() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    let held = room.say(&mut ann, "Ann's", T0);
    let release = ann.editor.release(&held);
    room.send_raw(&ann, release, T0 + 500);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    room.say(&mut ben, "Ben's", T0 + 1_000);
    assert_eq!(room.catch_up(&mut ben)[0].effect, Effect::Applied);
}

#[test]
fn step_waits_for_holds() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    let held = room.say(&mut ann, "Ann's", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    let rotate = Edit::RotatePages { pages: vec![1], degrees: 90 };
    room.send(&mut ben, rotate.clone(), T0 + 1_000);
    let reason = why(&room.catch_up(&mut ben)[0]).to_owned();
    assert!(reason.contains("waiting") && reason.contains("[1]"), "{reason}");
    let release = ann.editor.release(&held);
    room.send_raw(&ann, release, T0 + 2_000);
    room.catch_up(&mut ben);
    room.send(&mut ben, rotate, T0 + 11_000);
    assert_eq!(room.catch_up(&mut ben)[0].effect, Effect::Applied);
}

#[test]
fn comment_on_deleted_page_keeps_text() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    let ben_edit = note(1, "Lost words");
    room.send(&mut ann, Edit::DeletePages { pages: vec![1] }, T0);
    room.send(&mut ben, ben_edit, T0 + 500);
    let outcomes = room.catch_up(&mut ben);
    room.catch_up(&mut ann);
    assert_eq!(outcomes[0].effect, Effect::Applied);
    let reason = why(&outcomes[1]);
    assert!(reason.contains("page_deleted") && reason.contains("Lost words"), "{reason}");
    assert_eq!(ann.editor.session().get(ann.editor.doc()).unwrap().info.annotations.iter().filter(|a| a.subtype == "Text").count(), 1);
}

#[test]
fn page_content_hold_leaves_comments_open() {
    let (mut room, mut ann, mut ben, _) = room_with_note();
    let text = AddedText { rect: [72.0, 600.0, 300.0, 630.0], text: "Heading".into(), ..AddedText::default() };
    let held = room.send(&mut ann, Edit::AddText { page: 0, text }, T0);
    assert!(matches!(held.as_slice(), [Target::Page(_)]));
    room.send(&mut ben, note(0, "Still open"), T0 + 500);
    let outcomes = room.catch_up(&mut ben);
    room.catch_up(&mut ann);
    assert!(outcomes.iter().all(|o| o.effect == Effect::Applied), "{:?}", outcomes.iter().map(why).collect::<Vec<_>>());
    assert_eq!(texts(&ann, 0).len(), 2);
}

#[test]
fn held_places_say_where_others_hold() {
    use pdfcraft_live::editor::{HeldKind, HeldPlace};
    let (mut room, mut ann, mut ben, _) = room_with_note();
    room.say(&mut ann, "Ann's", T0);
    room.catch_up(&mut ann);
    room.catch_up(&mut ben);
    let rect = {
        let doc = ben.editor.session().get(ben.editor.doc()).unwrap();
        let note = doc.info.annotations.iter().find(|a| a.page == 0 && a.subtype == "Text").unwrap();
        note.rect.map(f64::from)
    };
    ben.editor.set_now(T0 / 1000 + 1);
    let places = ben.editor.held_places();
    assert_eq!(places, vec![HeldPlace { participant: 1, kind: HeldKind::Comment, page: 0, rect: Some(rect) }]);
    assert!(ann.editor.held_places().is_empty(), "a person's own holds are not marked for them");
}
