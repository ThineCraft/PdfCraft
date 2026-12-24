//! PdfCraft in the shared live seat: bases, edits, checkpoints, notices and presence.

use std::sync::{Arc, Mutex};

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, Event, LiveEditor, Stamp, Step};
use live_seat::{Agreed, CrashNotes, LiveEditorMsg, LivePageMsg, LiveSeat, PageBase, SeatAdapter};
use pdfcraft_live::apply::Refusal;
use pdfcraft_live::checkpoint::{fingerprint, write_checkpoint};
use pdfcraft_live::editor::{HeldKind, LiveNotice, PdfLiveEditor};
use pdfcraft_live::entry::{Entry, Target, parse};
use pdfcraft_live::seat::{MAX_PRESENCE_BYTES, PdfSeatAdapter, Upkeep, notice_json, submit_edit};
use protocol::live::{LivePerson, ParticipantNo};
use serde_json::{Value as Json, json};

use crate::support::note;

#[derive(Default)]
struct Notes(Mutex<Vec<String>>);

impl CrashNotes for Notes {
    fn read(&self, _key: &str) -> Option<String> {
        None
    }
    fn write(&self, key: &str, _value: &str) {
        self.0.lock().unwrap().push(key.to_string());
    }
    fn remove(&self, _key: &str) {}
}

fn blank() -> Vec<u8> {
    pdfcraft_engine::Session::new().with_clock(|| 1_700_000_000).create_blank(612.0, 792.0, 1).unwrap().to_vec()
}

fn sends(out: &[LiveEditorMsg]) -> Vec<Json> {
    out.iter()
        .filter_map(|m| match m {
            LiveEditorMsg::Send(frame) => serde_json::from_str(frame).ok(),
            _ => None,
        })
        .collect()
}

/// A seat joined as `participant` on a one-page blank PDF, live.
fn live_seat(participant: u32) -> LiveSeat<PdfSeatAdapter> {
    let mut seat = LiveSeat::new(PdfSeatAdapter::new("doc-1"), Arc::new(Notes::default()));
    seat.handle(LivePageMsg::Start { document: "doc-1".into(), format: "pdfcraft/1".into(), can_edit: true }, 1);
    seat.handle(LivePageMsg::Open, 2);
    let joined = json!({"type":"live_joined","session":"00000000-0000-0000-0000-00000000005e","participant":participant,
        "place":{"is":"new"},"can_edit":true,"heartbeat_ms":60_000,"people":[]});
    seat.handle(LivePageMsg::Frame(joined.to_string()), 3);
    let catchup = json!({"type":"catchup","base":0,"revision":"r1","from":0,"head":0});
    let out = seat.handle(LivePageMsg::Frame(catchup.to_string()), 4);
    assert!(out.iter().any(|m| matches!(m, LiveEditorMsg::Load { at: 0, .. })), "the seat asks for the file");
    seat.handle(LivePageMsg::Base(PageBase { revision: Some("r1".into()), at: 0, bytes: blank(), session_data: None, stamp: None }), 5);
    seat
}

#[test]
fn a_pdf_room_loads_its_file_and_sends_an_edit() {
    let mut seat = live_seat(3);
    assert_eq!(seat.phase(), Some(collab_live::client::Phase::Live));
    assert!(seat.adapter().placed() == Some(3), "the editor is told its participant number");
    let out = submit_edit(&mut seat, 10, note(0, "Hello")).expect("a comment is sent");
    assert!(sends(&out).iter().any(|f| f["type"] == "entry"), "the change goes out on the socket");
    assert_eq!(seat.waiting(), 1);
}

#[test]
fn checkpoint_and_entered_come_from_the_agreed_state_at_the_ticket() {
    let seat = live_seat(3);
    let editor = seat.editor().unwrap();
    let ours = seat.adapter().checkpoint(Agreed::Editor(editor), Seq(4)).unwrap();
    let direct = write_checkpoint(&editor.snapshot(), Seq(4), Stamp { at_ms: editor.log_ms(), seed: 0 }, false).unwrap();
    assert!(ours.bytes == direct.bytes);
    assert_eq!(ours.session_data, direct.session_data);
    assert_eq!(ours.sha256, direct.sha256);
    assert_eq!(ours.entered, fingerprint(&editor.snapshot()), "editors compare the fingerprint");
    assert_eq!(seat.adapter().entered(Agreed::Editor(editor), Seq(4)), Some(fingerprint(&editor.snapshot())));
}

fn refused_step(reason: &Refusal) -> Step {
    Step { send: Vec::new(), events: vec![Event::Applied { seq: Seq(1), own: true, effect: Effect::NoEffect { reason: reason.reason() } }] }
}

/// The page's people: Ben is 2 and Dee is 4.
fn named_people() -> Step {
    Step { send: Vec::new(), events: vec![Event::People(vec![named(2, "Ben"), named(3, "Cy"), named(4, "Dee")])] }
}

fn named(participant: u32, name: &str) -> LivePerson {
    let nil = "00000000-0000-0000-0000-000000000000";
    serde_json::from_value(json!({"participant":participant,"client":nil,"user":nil,"name":name,"can_edit":true,"connected":true})).unwrap()
}

/// Notices carry what ShareCraft's page accepts (web/live-host.js cleanNotice): names, not
/// participant numbers, and the not-applied reasons the page words for PDFs.
#[test]
fn own_refusals_become_notices_with_their_kind() {
    let mut seat = live_seat(3);
    let (adapter, editor) = seat.adapter_and_editor().unwrap();
    adapter.after(editor, &named_people(), &mut Vec::new());
    let cases = [
        (Refusal::Held { by: 2, kept_text: Some("typed".into()) }, json!({"kind":"held","name":"Ben","kept_text":"typed"})),
        (Refusal::Held { by: 9, kept_text: None }, json!({"kind":"held","name":"Someone","kept_text":null})),
        (Refusal::Waiting { by: vec![2, 4] }, json!({"kind":"waiting","names":["Ben","Dee"]})),
        (Refusal::PageDeleted { kept_text: None }, json!({"kind":"page_deleted","kept_text":null})),
        (Refusal::Stale { kept_text: Some("mine".into()) }, json!({"kind":"not_applied","seq":1,"reason":"changed_first","kept_text":"mine"})),
        (Refusal::Gone { kept_text: None }, json!({"kind":"not_applied","seq":1,"reason":"deleted_first","kept_text":null})),
        (Refusal::Invalid, json!({"kind":"not_applied","seq":1,"reason":"failed","kept_text":null})),
    ];
    for (refusal, expected) in cases {
        let mut notices = Vec::new();
        let (adapter, editor) = seat.adapter_and_editor().unwrap();
        adapter.after(editor, &refused_step(&refusal), &mut notices);
        assert_eq!(notices, vec![expected]);
    }
    // Someone else's refused change is not this person's to hear about.
    let mut notices = Vec::new();
    let others = Step {
        send: Vec::new(),
        events: vec![Event::Applied {
            seq: Seq(1),
            own: false,
            effect: Effect::NoEffect { reason: Refusal::Held { by: 3, kept_text: None }.reason() },
        }],
    };
    let (adapter, editor) = seat.adapter_and_editor().unwrap();
    adapter.after(editor, &others, &mut notices);
    assert!(notices.is_empty());
}

#[test]
fn presence_is_sent_only_under_its_limit() {
    let mut seat = live_seat(3);
    seat.adapter_mut().set_presence(Some(json!({"page":2,"selected":null,"tool":"comment"}).to_string()));
    let editor = seat.editor().unwrap();
    assert_eq!(seat.adapter().presence(editor).as_deref(), Some(r#"{"page":2,"selected":null,"tool":"comment"}"#));
    seat.adapter_mut().set_presence(Some("x".repeat(MAX_PRESENCE_BYTES + 1)));
    assert_eq!(seat.adapter().presence(seat.editor().unwrap()), None, "an oversized note is not sent");
}

fn person(participant: u32, can_edit: bool, connected: bool) -> LivePerson {
    let nil = "00000000-0000-0000-0000-000000000000";
    serde_json::from_value(json!({"participant":participant,"client":nil,"user":nil,"name":"","can_edit":can_edit,"connected":connected})).unwrap()
}

#[test]
fn the_lowest_connected_editor_is_asked_to_recalculate() {
    for (me, expected) in [(3, false), (2, true)] {
        let mut seat = live_seat(me);
        let step = Step {
            send: Vec::new(),
            events: vec![
                Event::People(vec![person(2, true, true), person(3, true, true), person(1, false, true)]),
                Event::Applied { seq: Seq(1), own: false, effect: Effect::Applied },
            ],
        };
        let (adapter, editor) = seat.adapter_and_editor().unwrap();
        adapter.after(editor, &step, &mut Vec::new());
        assert_eq!(seat.adapter_mut().take_recalculate(), expected, "participant {me}");
    }
}

#[test]
fn a_lost_race_names_the_winner() {
    let notice = LiveNotice::RaceLost { winner: 2, rank: 2, kept_text: Some("mine".into()) };
    let name_of = |p: u32| if p == 2 { "Ben".to_owned() } else { "Someone".to_owned() };
    assert_eq!(notice_json(&notice, &name_of), json!({"kind":"race_lost","name":"Ben","rank":2,"kept_text":"mine"}));
}

/// `editor` applies `payload` from `participant` as log entry `seq`.
fn applied(editor: &mut PdfLiveEditor, participant: u32, own: bool, seq: u64, payload: &str) {
    let view = EntryView {
        seq: Some(Seq(seq)),
        participant: ParticipantNo(participant),
        own,
        stamp: Some(Stamp { at_ms: 1_800_000_000_000 + seq as i64, seed: 1 }),
        payload,
        rank: Some(participant),
        seen: Seq(seq - 1),
    };
    assert_eq!(editor.apply(&view).unwrap().effect, Effect::Applied);
}

/// D514: a hold ends 10 seconds after this person's last change, with a release entry.
#[test]
fn holds_are_released_after_ten_quiet_seconds() {
    let mut seat = live_seat(3);
    let (adapter, editor) = seat.adapter_and_editor().unwrap();
    let payload = editor.prepare(note(0, "Hello")).unwrap().payload;
    applied(editor, 3, true, 1, &payload);
    adapter.changed_at(1_000);
    assert!(adapter.upkeep(editor, 5_000).is_none(), "still editing");
    let Some(Upkeep::Release(release)) = adapter.upkeep(editor, 11_000) else { panic!("released after 10 quiet seconds") };
    assert!(matches!(parse(&release).unwrap(), Entry::Release { targets } if matches!(targets.as_slice(), [Target::Comment(_)])));
    assert!(adapter.upkeep(editor, 30_000).is_none(), "released once");
}

/// The screen reads what others hold from the adapter, which the seat updates while it has the
/// room's session (review I3: during a frame the session is lent to the screen).
#[test]
fn others_holds_are_kept_for_the_screen() {
    let mut seat = live_seat(3);
    let mut ben = PdfLiveEditor::open(pdfcraft_engine::Session::new(), "document.pdf", Arc::new(blank()), "doc-1").unwrap();
    ben.set_participant(ParticipantNo(2));
    let payload = ben.prepare(note(0, "Ben's")).unwrap().payload;
    let (adapter, editor) = seat.adapter_and_editor().unwrap();
    applied(editor, 2, false, 1, &payload);
    let step = Step { send: Vec::new(), events: vec![Event::Applied { seq: Seq(1), own: false, effect: Effect::Applied }] };
    adapter.after(editor, &step, &mut Vec::new());
    let held = seat.adapter().held();
    assert_eq!(held.len(), 1, "Ben's comment is held");
    assert_eq!((held[0].participant, held[0].kind, held[0].page), (2, HeldKind::Comment, 0));
}
