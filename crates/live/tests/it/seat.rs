//! PdfCraft in the shared live seat: bases, edits, checkpoints, notices and presence.

use std::sync::{Arc, Mutex};

use collab_core::ids::Seq;
use collab_live::client::{Effect, EntryView, Event, LiveEditor, Stamp, Step};
use live_seat::{Agreed, CrashNotes, LiveEditorMsg, LivePageMsg, LiveSeat, PageBase, SeatAdapter};
use pdfcraft_live::ENGINE_ID;
use pdfcraft_live::apply::Refusal;
use pdfcraft_live::body::sha256;
use pdfcraft_live::checkpoint::{fingerprint, write_checkpoint};
use pdfcraft_live::editor::{HeldKind, LiveNotice, PdfLiveEditor};
use pdfcraft_live::entry::{Entry, Target, parse};
use pdfcraft_live::seat::{
    MAX_PRESENCE_BYTES, MEDIA_FAILED, MEDIA_FETCH_TRIES, MEDIA_RETRY_MS, PdfSeatAdapter, Upkeep, media_fetched, media_stored, media_to_fetch,
    notice_json, submit_edit, take_media_puts,
};
use protocol::live::{LivePerson, ParticipantNo, valid_engine};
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

/// The join a seat sends when its socket opens.
fn opening() -> (LiveSeat<PdfSeatAdapter>, Json) {
    let mut seat = LiveSeat::new(PdfSeatAdapter::new("doc-1"), Arc::new(Notes::default()));
    seat.handle(LivePageMsg::Start { document: "doc-1".into(), format: "pdfcraft/1".into(), can_edit: true }, 1);
    let out = seat.handle(LivePageMsg::Open, 2);
    let join = sends(&out).into_iter().find(|frame| frame["type"] == "live_join").expect("the open socket carries a join");
    (seat, join)
}

/// A host's session setup (D598) runs on every base the seat opens, the room's own checkpoint
/// included, and changes nothing the room compares (D597).
#[test]
fn session_setup_runs_on_every_base_and_leaves_checkpoints_alone() {
    let key = pdfcraft_sign::PrivateKey::generate_p256().expect("a key");
    let from = pdfcraft_sign::Time { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
    let name = pdfcraft_sign::Name::build("Trusted on this desktop", "", "", "", "");
    let certificate = pdfcraft_sign::Certificate::self_signed(&name, &key, from, 1, &[1]).expect("a certificate");
    let mut trusted = pdfcraft_engine::Session::new();
    trusted.set_trusted_certificates(vec![certificate]);
    let setup = trusted.signature_setup();
    let mut ours = PdfSeatAdapter::new("doc-1").with_session_setup(Box::new(move |session| session.use_signature_setup(&setup)));
    let mut plain = PdfSeatAdapter::new("doc-1");
    let file = blank();
    let checkpoint = {
        let editor = plain.load_base(live_seat::BaseKind::File { bytes: &file }).unwrap();
        plain.checkpoint(Agreed::Editor(&editor), Seq(0)).unwrap()
    };
    let base = |kind: usize| match kind {
        0 => live_seat::BaseKind::Empty,
        1 => live_seat::BaseKind::File { bytes: &file },
        _ => live_seat::BaseKind::Checkpoint {
            bytes: &checkpoint.bytes,
            session_data: &checkpoint.session_data,
            stamp: Stamp { at_ms: 0, seed: 0 },
            compact: false,
        },
    };
    for kind in 0..3 {
        let editor = ours.load_base(base(kind)).unwrap();
        assert_eq!(editor.session().trusted_certificates().len(), 1, "the host's trust store is in the room's session");
        let mine = ours.checkpoint(Agreed::Editor(&editor), Seq(0)).unwrap();
        let editor = plain.load_base(base(kind)).unwrap();
        assert!(editor.session().trusted_certificates().is_empty());
        let theirs = plain.checkpoint(Agreed::Editor(&editor), Seq(0)).unwrap();
        assert!(mine.bytes == theirs.bytes && mine.session_data == theirs.session_data, "the same checkpoint");
        assert_eq!(mine.entered, theirs.entered);
    }
}

#[test]
fn join_names_engine_id() {
    let (_, join) = opening();
    assert_eq!(join["engine"], ENGINE_ID, "the room compares this name");
    assert!(valid_engine(ENGINE_ID), "the server takes the name: {ENGINE_ID:?}");
}

#[test]
fn native_build_is_desktop() {
    let (_, join) = opening();
    assert_eq!(join["build"], "desktop");
}

#[test]
fn engine_mismatch_stops_the_seat() {
    let (mut seat, _) = opening();
    let mismatch = json!({"type":"engine_mismatch","room_engine":"another-build"});
    let out = seat.handle(LivePageMsg::Frame(mismatch.to_string()), 3);
    assert!(out.iter().any(|m| matches!(m, LiveEditorMsg::Notice(notice) if notice["kind"] == "engine_mismatch")), "{out:?}");
    assert_eq!(seat.phase(), Some(collab_live::client::Phase::Closed));
    assert!(sends(&seat.handle(LivePageMsg::Open, 4)).is_empty(), "it does not join again");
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

/// Random-looking bytes that no filter shrinks under the inline limit.
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn attachment(bytes: Vec<u8>) -> pdfcraft_engine::Edit {
    pdfcraft_engine::Edit::AddAttachment { name: "photo.bin".into(), bytes, description: None, mime: None }
}

/// The payloads of the entries in `out`, in order.
fn entry_payloads(out: &[LiveEditorMsg]) -> Vec<String> {
    sends(out).iter().filter(|f| f["type"] == "entry").map(|f| f["payload"].as_str().unwrap().to_owned()).collect()
}

/// Whether `payload` carries live media.
fn names_media(payload: &str) -> bool {
    match parse(payload).unwrap() {
        Entry::Objects(change) | Entry::Step(change) | Entry::Derived(change) => {
            change.set.iter().any(|s| !s.body.media().is_empty()) || change.add.iter().any(|a| !a.body.media().is_empty())
        }
        _ => false,
    }
}

/// D520: large stream data is uploaded before the entry naming it is sent.
#[test]
fn a_change_with_media_waits_until_its_media_is_stored() {
    let mut seat = live_seat(3);
    let bytes = noise(100 * 1024);
    let out = submit_edit(&mut seat, 10, attachment(bytes.clone())).expect("the change waits, it is not refused");
    assert!(entry_payloads(&out).is_empty(), "nothing goes out before the media is stored");
    assert_eq!(seat.waiting(), 0);
    let puts = take_media_puts(&mut seat);
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].sha256, sha256(&puts[0].bytes));
    assert!(puts[0].bytes.len() >= bytes.len() / 2, "the stream's data, not a stand-in");
    assert!(take_media_puts(&mut seat).is_empty(), "each upload is asked for once");
    let out = media_stored(&mut seat, 20, puts[0].sha256, true);
    let payloads = entry_payloads(&out);
    assert_eq!(payloads.len(), 1, "stored: the change goes out");
    assert!(names_media(&payloads[0]));
    assert_eq!(seat.waiting(), 1);
}

/// Changes made meanwhile keep their order behind the one whose media is uploading.
#[test]
fn later_changes_wait_behind_one_whose_media_is_uploading() {
    let mut seat = live_seat(3);
    submit_edit(&mut seat, 10, attachment(noise(100 * 1024))).unwrap();
    let out = submit_edit(&mut seat, 11, note(0, "After")).unwrap();
    assert!(entry_payloads(&out).is_empty(), "the comment waits its turn");
    let put = take_media_puts(&mut seat).remove(0);
    let payloads = entry_payloads(&media_stored(&mut seat, 20, put.sha256, true));
    assert_eq!(payloads.len(), 2);
    assert!(names_media(&payloads[0]) && !names_media(&payloads[1]), "first the attachment, then the comment");
}

/// A failed upload drops its change with a notice the page words; the queue moves on.
#[test]
fn a_failed_upload_drops_its_change_and_says_so() {
    let mut seat = live_seat(3);
    submit_edit(&mut seat, 10, attachment(noise(100 * 1024))).unwrap();
    submit_edit(&mut seat, 11, note(0, "After")).unwrap();
    let put = take_media_puts(&mut seat).remove(0);
    let out = media_stored(&mut seat, 20, put.sha256, false);
    let notices: Vec<&Json> = out.iter().filter_map(|m| if let LiveEditorMsg::Notice(n) = m { Some(n) } else { None }).collect();
    assert_eq!(notices, vec![&json!({"kind":"change_refused","reason":MEDIA_FAILED})]);
    let payloads = entry_payloads(&out);
    assert_eq!(payloads.len(), 1, "the comment still goes out");
    assert!(!names_media(&payloads[0]));
    assert_eq!(seat.waiting(), 1);
}

/// Media another person added is fetched in the background, again after a failure, a few times.
#[test]
fn others_media_is_fetched_and_filled_in() {
    let mut ann = PdfLiveEditor::open(pdfcraft_engine::Session::new(), "document.pdf", Arc::new(blank()), "doc-1").unwrap();
    ann.set_participant(ParticipantNo(2));
    let prepared = ann.prepare(attachment(noise(100 * 1024))).unwrap();
    let hash = prepared.media[0];
    let bytes = ann.media.bytes(&hash).unwrap();
    let mut seat = live_seat(3);
    applied(seat.editor_mut().unwrap(), 2, false, 1, &prepared.payload);
    assert_eq!(media_to_fetch(&mut seat, 100), [hash]);
    assert!(media_to_fetch(&mut seat, 101).is_empty(), "asked once while the answer is on its way");
    media_fetched(&mut seat, 200, hash, None);
    assert!(media_to_fetch(&mut seat, 201).is_empty(), "not again at once");
    assert_eq!(media_to_fetch(&mut seat, 200 + MEDIA_RETRY_MS), [hash], "again after a while");
    // Bytes that don't match the hash count as a failure.
    media_fetched(&mut seat, 300, hash, Some(b"wrong".to_vec()));
    assert_eq!(seat.editor().unwrap().missing_media(), [hash]);
    let retry = 300 + MEDIA_RETRY_MS;
    assert_eq!(media_to_fetch(&mut seat, retry), [hash]);
    media_fetched(&mut seat, retry, hash, Some(bytes));
    assert!(seat.editor().unwrap().missing_media().is_empty(), "filled in");
    assert!(media_to_fetch(&mut seat, retry + 10 * MEDIA_RETRY_MS).is_empty());
}

#[test]
fn a_fetch_is_tried_a_few_times_only() {
    let mut ann = PdfLiveEditor::open(pdfcraft_engine::Session::new(), "document.pdf", Arc::new(blank()), "doc-1").unwrap();
    ann.set_participant(ParticipantNo(2));
    let prepared = ann.prepare(attachment(noise(100 * 1024))).unwrap();
    let mut seat = live_seat(3);
    applied(seat.editor_mut().unwrap(), 2, false, 1, &prepared.payload);
    let mut now = 0;
    for _ in 0..MEDIA_FETCH_TRIES {
        now += MEDIA_RETRY_MS;
        assert_eq!(media_to_fetch(&mut seat, now).len(), 1);
        media_fetched(&mut seat, now, prepared.media[0], None);
    }
    assert!(media_to_fetch(&mut seat, now + 100 * MEDIA_RETRY_MS).is_empty(), "given up");
}
