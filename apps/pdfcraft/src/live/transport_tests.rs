//! The room's thread against a stand-in DriveCraft pipe, a stand-in room socket and stand-in
//! transfers, and once against a real pipe client, socket and HTTP calls on this computer. Copied
//! from WordCraft fa7c9f402 apps/wordcraft/src/live/tests.rs (its transport part), itself from
//! GridCraft da8e26cb (D593). The stand-ins are shared with the window's tests (`tests.rs`).

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use live_seat::PageBase;
use serde_json::json;

use super::pipe::{Address, Channel, PassError, PassSource, PipeClient, PipeError, RoomPass, Secret};
use super::socket::{self, Command, Conn, Dial, DialError, End, Event, Recv, Worker};
use super::strip::{self, LiveState};
use super::transfer::{CheckpointJob, HashJob, Https, Room, Transfer, TransferError};

pub(super) const DOC: &str = "0f6b2a1c-0000-4000-8000-000000000001";
pub(super) const SECRET: &str = "rp_SECRET";
const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub(super) fn address() -> Address {
    Address::parse("https://share.example.com/lib-1/item-1").unwrap()
}

pub(super) fn pass(n: usize) -> RoomPass {
    RoomPass {
        pass: Secret::new(format!("{SECRET}{n}x")),
        room_url: format!("wss://share.example.com/ws/docs/{DOC}"),
        base_url: format!("https://share.example.com/api/docs/{DOC}/live-base"),
        checkpoint_url: format!("https://share.example.com/api/docs/{DOC}/live-checkpoint"),
        can_edit: true,
    }
}

/// Records every log line, to check the pass never reaches one.
pub(super) struct Capture(pub(super) Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        if let Ok(mut lines) = self.0.lock() {
            lines.push(format!("{} {}", record.target(), record.args()));
        }
    }
    fn flush(&self) {}
}

pub(super) fn captured() -> &'static Capture {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture(Mutex::default())));
        log::set_logger(capture).expect("the live tests own the test logger");
        log::set_max_level(log::LevelFilter::Trace);
        capture
    })
}

/// The stand-in DriveCraft: a fresh pass each time it is asked, or one refusal.
pub(super) struct FakePipe {
    pub(super) refuse: Arc<Mutex<Option<PassError>>>,
    pub(super) asked: Arc<AtomicUsize>,
    pub(super) released: Arc<AtomicBool>,
}

impl PassSource for FakePipe {
    fn room_pass(&mut self, _: &Address) -> Result<RoomPass, PassError> {
        let n = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        match *self.refuse.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(pass(n)),
        }
    }
}

impl Drop for FakePipe {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

/// A "frame" that makes the stand-in socket panic on the room's thread.
pub(super) const KILL_THREAD: &str = "\u{0}kill the room's thread";

/// The stand-in room: what it sends (`None` closes), what it heard, and the passes it was given.
#[derive(Default)]
pub(super) struct RoomState {
    pub(super) incoming: VecDeque<Option<String>>,
    pub(super) heard: Vec<String>,
    bearers: Vec<String>,
    pub(super) dials: usize,
    /// The status every upgrade is answered with, while set.
    pub(super) refuse_dial: Option<u16>,
}

/// The stand-in room's socket opener: each socket after the first carries a fresh pass.
pub(super) fn fake_dial(room: &Arc<Mutex<RoomState>>) -> Dial {
    let dial_room = Arc::clone(room);
    Box::new(move |pass: &RoomPass| -> Result<Box<dyn Conn>, DialError> {
        let mut room = dial_room.lock().unwrap();
        room.dials += 1;
        room.bearers.push(pass.pass.bearer());
        room.incoming.clear();
        if let Some(status) = room.refuse_dial {
            return Err(DialError::Refused(status));
        }
        Ok(Box::new(FakeConn { room: Arc::clone(&dial_room) }))
    })
}

struct FakeConn {
    room: Arc<Mutex<RoomState>>,
}

impl Conn for FakeConn {
    fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.room.lock().unwrap().heard.push(text.to_string());
        Ok(())
    }

    fn recv(&mut self) -> Recv {
        let next = self.room.lock().unwrap().incoming.pop_front();
        match next {
            // The room's thread dies here, as a bug in it would make it.
            Some(Some(frame)) if frame == KILL_THREAD => panic!("the room's thread stops"),
            Some(Some(frame)) => Recv::Frame(frame),
            Some(None) => Recv::Closed { clean: true },
            None => {
                std::thread::sleep(Duration::from_millis(5));
                Recv::Idle
            }
        }
    }

    fn close(&mut self) {}
}

/// The room's HTTP side: one DriveCraft gave out first has run out when `first_pass_expired`.
#[derive(Default)]
pub(super) struct FakeTransfer {
    passes: Mutex<Vec<String>>,
    first_pass_expired: bool,
    sync_off: bool,
    fail: bool,
    /// The stored file a base is fetched as; "base" when unset.
    pub(super) base_file: Option<Vec<u8>>,
    /// Live media the room keeps, by hash: what was put, and what the window's tests gave it.
    pub(super) media: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    /// The hashes asked for, in order.
    pub(super) gets: Mutex<Vec<String>>,
}

impl FakeTransfer {
    /// A room whose stored file is `bytes`.
    pub(super) fn storing(bytes: &[u8]) -> Self {
        Self { base_file: Some(bytes.to_vec()), ..Self::default() }
    }

    fn check(&self, room: &Room) -> Result<(), TransferError> {
        self.passes.lock().unwrap().push(room.pass.expose().to_string());
        if self.sync_off {
            return Err(TransferError::SyncOff);
        }
        if self.fail {
            return Err(TransferError::Network);
        }
        if self.first_pass_expired && room.pass.expose() == format!("{SECRET}1x") {
            return Err(TransferError::Status(401));
        }
        Ok(())
    }
}

impl Transfer for FakeTransfer {
    fn base(&self, room: &Room, revision: Option<&str>, at: u64) -> Result<PageBase, TransferError> {
        self.check(room)?;
        let bytes = self.base_file.clone().unwrap_or_else(|| b"base".to_vec());
        Ok(PageBase { revision: revision.map(str::to_string), at, bytes, session_data: None, stamp: None })
    }
    fn checkpoint(&self, room: &Room, _: &CheckpointJob) -> Result<(), TransferError> {
        self.check(room)
    }
    fn hash(&self, room: &Room, _: &HashJob) -> Result<(), TransferError> {
        self.check(room)
    }
    fn media_put(&self, room: &Room, sha256: &str, _: &str, bytes: &[u8]) -> Result<(), TransferError> {
        self.check(room)?;
        self.media.lock().unwrap().insert(sha256.to_string(), bytes.to_vec());
        Ok(())
    }
    fn media_get(&self, room: &Room, sha256: &str) -> Result<Option<Vec<u8>>, TransferError> {
        self.check(room)?;
        self.gets.lock().unwrap().push(sha256.to_string());
        // What the room keeps; a picture of its own for anything else.
        Ok(Some(self.media.lock().unwrap().get(sha256).cloned().unwrap_or_else(|| b"picture".to_vec())))
    }
}

struct Harness {
    worker: Worker,
    room: Arc<Mutex<RoomState>>,
    asked: Arc<AtomicUsize>,
    released: Arc<AtomicBool>,
    refuse: Arc<Mutex<Option<PassError>>>,
    transfer: Arc<FakeTransfer>,
    seen: Vec<Event>,
}

fn harness(transfer: FakeTransfer) -> Harness {
    captured();
    let room: Arc<Mutex<RoomState>> = Arc::default();
    let (asked, released) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let refuse: Arc<Mutex<Option<PassError>>> = Arc::default();
    let pipe = FakePipe { refuse: Arc::clone(&refuse), asked: Arc::clone(&asked), released: Arc::clone(&released) };
    let transfer = Arc::new(transfer);
    let worker = socket::spawn(
        address(),
        Box::new(move || Ok(Box::new(pipe) as Box<dyn PassSource>)),
        fake_dial(&room),
        Arc::clone(&transfer) as Arc<dyn Transfer>,
        Arc::new(|| ()),
    )
    .unwrap();
    Harness { worker, room, asked, released, refuse, transfer, seen: Vec::new() }
}

impl Harness {
    fn drain(&mut self) {
        while let Ok(event) = self.worker.events.try_recv() {
            self.seen.push(event);
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            self.drain();
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    /// Presses Retry (skipping the waits) until done.
    fn retry_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            let _ = self.worker.commands.send(Command::Retry);
            self.drain();
            if done(self) {
                return;
            }
            // Longer than the thread's wait for a command: it dials once none is waiting.
            std::thread::sleep(Duration::from_millis(80));
        }
        panic!("timed out retrying for {what}");
    }

    fn any(&self, is: impl Fn(&Event) -> bool) -> bool {
        self.seen.iter().any(is)
    }

    fn opens(&self) -> usize {
        self.seen.iter().filter(|e| matches!(e, Event::Open)).count()
    }

    fn ended(&self) -> Option<End> {
        self.seen.iter().find_map(|e| match e {
            Event::Ended(end) => Some(*end),
            _ => None,
        })
    }

    fn released_event(&self) -> bool {
        self.any(|e| matches!(e, Event::Released))
    }

    fn push(&self, frame: Option<&str>) {
        self.room.lock().unwrap().incoming.push_back(frame.map(str::to_string));
    }

    fn command(&self, command: Command) {
        assert!(self.worker.commands.send(command).is_ok(), "the thread is running");
    }

    fn open(&mut self) {
        self.until("the socket", |h| h.opens() == 1);
    }

    fn join(&mut self) {
        self.open();
        self.command(Command::Send(r#"{"type":"live_join"}"#.to_string()));
        self.until("the join", |h| h.room.lock().unwrap().heard.len() == 1);
    }
}

fn checkpoint() -> CheckpointJob {
    CheckpointJob { ticket: "t-1".into(), at: 1, base: Some("r1".into()), bytes: b"file".to_vec(), session_data: b"data".to_vec() }
}

#[test]
fn the_first_pass_opens_the_socket_and_frames_are_relayed() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    assert!(h.any(|e| matches!(e, Event::Pass { document, can_edit: true } if document == DOC)));
    h.push(Some(r#"{"type":"people","people":[{"participant":2,"name":"ana maria lopez","connected":true}]}"#));
    h.push(Some(r#"{"type":"saved","revision":"r2","through":4}"#));
    h.push(Some(r#"{"type":"entry","entry":{"seq":9,"payload":{}}}"#));
    h.until("the frames", |h| h.seen.iter().filter(|e| matches!(e, Event::Frame(_))).count() == 3);
    assert!(h.any(|e| matches!(e, Event::People(p) if p[0].initials == "AL" && p[0].connected)));
    assert!(h.any(|e| matches!(e, Event::Saved { through: 4 })));
    assert!(h.any(|e| matches!(e, Event::Head(9))));
    h.command(Command::Leave);
    h.until("released", Harness::released_event);
    assert!(h.released.load(Ordering::SeqCst));
    assert_eq!(h.room.lock().unwrap().heard.last().map(String::as_str), Some(r#"{"type":"leave"}"#));
}

#[test]
fn socket_drop_renews_the_pass_and_keeps_the_hold() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    h.push(None);
    h.until("retrying", |h| h.any(|e| matches!(e, Event::Retrying)));
    assert!(!h.released.load(Ordering::SeqCst), "the hold is kept while trying again");
    h.retry_until("the second socket", |h| h.opens() == 2);
    let room = h.room.lock().unwrap();
    assert_ne!(room.bearers[0], room.bearers[1], "the reconnect carries a fresh pass");
    assert_eq!(h.asked.load(Ordering::SeqCst), 2, "the pass was renewed on the same pipe");
}

#[test]
fn engine_mismatch_stops_without_another_socket() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    h.push(Some(r#"{"type":"engine_mismatch","room_engine":"older"}"#));
    h.until("released", Harness::released_event);
    assert_eq!(h.ended(), Some(End::WrongVersion));
    assert!(h.released.load(Ordering::SeqCst));
    assert_eq!(h.room.lock().unwrap().dials, 1, "a mismatch is not retried");
}

#[test]
fn one_silent_close_after_join_retries() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    h.push(None);
    h.retry_until("the second socket", |h| h.opens() == 2);
    assert_eq!(h.ended(), None, "the close was retried, not taken as another version");
    assert!(!h.released.load(Ordering::SeqCst), "the hold is kept");
}

#[test]
fn upgrade_429_and_5xx_keep_retrying_and_five_4xx_stop() {
    let mut h = harness(FakeTransfer::default());
    h.open();
    for status in [429, 502, 503, 524] {
        h.room.lock().unwrap().refuse_dial = Some(status);
        h.push(None);
        h.room.lock().unwrap().incoming.push_back(None);
        let before = h.room.lock().unwrap().dials;
        h.retry_until("more than five tries", |h| h.room.lock().unwrap().dials >= before + 8);
        assert_eq!(h.ended(), None, "{status} never ends the session");
        assert!(!h.released.load(Ordering::SeqCst), "the hold is kept");
    }
    h.room.lock().unwrap().refuse_dial = Some(403);
    h.retry_until("stopped", Harness::released_event);
    assert_eq!(h.ended(), Some(End::Repeated));
}

#[test]
fn offline_renewal_keeps_retrying() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    *h.refuse.lock().unwrap() = Some(PassError::Offline);
    h.push(None);
    h.retry_until("more than five renewals", |h| h.asked.load(Ordering::SeqCst) >= 9);
    assert_eq!(h.ended(), None);
    assert!(!h.released.load(Ordering::SeqCst), "the pipe is held while trying again");
    assert_eq!(h.room.lock().unwrap().dials, 1, "no socket without a pass");
    *h.refuse.lock().unwrap() = None;
    h.retry_until("the second socket", |h| h.opens() == 2);
}

#[test]
fn a_refused_pass_is_renewed_once_for_a_transfer() {
    let mut h = harness(FakeTransfer { first_pass_expired: true, ..FakeTransfer::default() });
    h.join();
    h.command(Command::Checkpoint(checkpoint()));
    h.until("the retry", |h| h.transfer.passes.lock().unwrap().len() == 2);
    let passes = h.transfer.passes.lock().unwrap().clone();
    assert_eq!(passes, [format!("{SECRET}1x"), format!("{SECRET}2x")]);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.room.lock().unwrap().heard.len(), 1, "the ticket was not given back");
}

#[test]
fn a_failed_checkpoint_gives_the_ticket_back() {
    let mut h = harness(FakeTransfer { fail: true, ..FakeTransfer::default() });
    h.join();
    h.command(Command::Checkpoint(checkpoint()));
    h.until("the ticket", |h| h.room.lock().unwrap().heard.iter().any(|f| f.contains("checkpoint_failed") && f.contains("t-1")));
}

#[test]
fn pictures_are_put_and_fetched_and_the_answers_come_back() {
    let mut h = harness(FakeTransfer::default());
    h.join();
    h.command(Command::MediaPut { sha256: SHA.to_string(), mime: "image/png".to_string(), bytes: Arc::new(b"picture".to_vec()) });
    h.command(Command::MediaGet { sha256: SHA.to_string() });
    h.until("the answers", |h| {
        h.any(|e| matches!(e, Event::MediaStored { sha256, ok: true } if sha256 == SHA))
            && h.any(|e| matches!(e, Event::Media { sha256, bytes: Some(b) } if sha256 == SHA && b == b"picture"))
    });
}

#[test]
fn a_picture_that_fails_is_reported_without_reconnecting() {
    let mut h = harness(FakeTransfer { fail: true, ..FakeTransfer::default() });
    h.join();
    h.command(Command::MediaPut { sha256: SHA.to_string(), mime: "image/png".to_string(), bytes: Arc::new(b"picture".to_vec()) });
    h.command(Command::MediaGet { sha256: SHA.to_string() });
    h.until("the answers", |h| {
        h.any(|e| matches!(e, Event::MediaStored { ok: false, .. })) && h.any(|e| matches!(e, Event::Media { bytes: None, .. }))
    });
    assert!(!h.any(|e| matches!(e, Event::Closed)));
    assert_eq!(h.room.lock().unwrap().heard.len(), 1, "no ticket is given back for a picture");
}

#[test]
fn sync_off_from_a_transfer_releases_the_pipe() {
    for command in [Command::Checkpoint(checkpoint()), Command::MediaGet { sha256: SHA.to_string() }] {
        let mut h = harness(FakeTransfer { sync_off: true, ..FakeTransfer::default() });
        h.join();
        h.command(command);
        h.until("released", Harness::released_event);
        assert_eq!(h.ended(), Some(End::SyncOff));
        assert!(h.released.load(Ordering::SeqCst));
    }
}

#[test]
fn a_refusal_of_the_pass_ends_before_any_socket() {
    captured();
    let released = Arc::new(AtomicBool::new(false));
    let pipe = FakePipe { refuse: Arc::new(Mutex::new(Some(PassError::NotLive))), asked: Arc::default(), released: Arc::clone(&released) };
    let worker = socket::spawn(
        address(),
        Box::new(move || Ok(Box::new(pipe) as Box<dyn PassSource>)),
        Box::new(|_: &RoomPass| -> Result<Box<dyn Conn>, DialError> { panic!("no room is joined without a pass") }),
        Arc::new(FakeTransfer::default()),
        Arc::new(|| ()),
    )
    .unwrap();
    let next = || worker.events.recv_timeout(Duration::from_secs(5)).expect("an event");
    assert!(matches!(next(), Event::Ended(End::NoPass(PassError::NotLive))));
    assert!(released.load(Ordering::SeqCst), "the pipe is closed before anything is said");
    assert!(matches!(next(), Event::Released));
}

#[test]
fn each_end_reason_has_its_own_strip_text() {
    let text = |end| LiveState::ended(end).text();
    assert_eq!(text(End::NoPass(PassError::NotLive)), "Not live: this file is edited one person at a time.");
    assert_eq!(text(End::NoPass(PassError::NotSignedIn)), "Not live: DriveCraft is not signed in to ShareCraft.");
    assert_eq!(text(End::NoPass(PassError::Offline)), "Not live: ShareCraft could not be reached.");
    assert_eq!(text(End::SyncOff), "Not live: desktop sync is off for this site.");
    assert_eq!(text(End::NoPass(PassError::UnknownFile)), "Not live: DriveCraft does not sync this file.");
    assert_eq!(text(End::Repeated), "Not live: the connection to ShareCraft kept failing.");
    assert_eq!(text(End::WrongVersion), strip::WRONG_VERSION);
    // DriveCraft did not answer: it is not running and could not be started.
    assert_eq!(text(End::NoPipe(PipeError::NotRunning)), "Not live: DriveCraft is not running.");
    for other in [
        End::NoPass(PassError::Other),
        End::NoPass(PassError::Pipe),
        End::NoPass(PassError::WrongOrigin),
        End::NoPipe(PipeError::WrongOwner),
        End::NoPipe(PipeError::Unavailable),
        End::CannotOpen,
        End::Removed,
    ] {
        assert_eq!(text(other), "Not live: something went wrong.", "{other:?}");
    }
}

#[test]
fn wrong_version_text_names_pdfcraft() {
    assert_eq!(strip::WRONG_VERSION, "This PdfCraft can’t join live editing on this server. Install the newer ThineCraft desktop.");
}

/// Held while a test raises the process's log level and relies on where it then is.
pub(super) static LOG_LEVEL: Mutex<()> = Mutex::new(());

/// Taking the pass for a request, or reading DriveCraft's answer that carries it, lowers a trace
/// level first: the socket and HTTP libraries write requests out whole at trace.
#[test]
fn taking_or_reading_the_pass_caps_the_log() {
    captured();
    let _level = LOG_LEVEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    log::set_max_level(log::LevelFilter::Trace);
    let _bearer = pass(1).pass.bearer();
    assert!(log::max_level() <= log::LevelFilter::Debug, "a request with the pass could be written whole into the log");

    log::set_max_level(log::LevelFilter::Trace);
    let channel = AnsweringChannel { origin: "https://share.example.com".into(), answer: Vec::new(), asked: 0 };
    let mut client = PipeClient::new(Box::new(channel), Some(super::now() + Duration::from_secs(5)));
    assert!(client.room_pass(&address()).is_ok());
    assert!(log::max_level() <= log::LevelFilter::Debug, "DriveCraft's answer could be written whole into the log");
}

/// DriveCraft's pipe for a room on this computer: each request is answered with a fresh pass.
struct AnsweringChannel {
    origin: String,
    answer: Vec<u8>,
    asked: usize,
}

impl Channel for AnsweringChannel {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.asked += 1;
        let socket = self.origin.replacen("http", "ws", 1);
        let answer = json!({"ok":{
            "pass": format!("{SECRET}{}x", self.asked),
            "room_url": format!("{socket}/ws/docs/{DOC}"),
            "base_url": format!("{}/api/docs/{DOC}/live-base", self.origin),
            "checkpoint_url": format!("{}/api/docs/{DOC}/live-checkpoint", self.origin),
            "expires_at": "2026-12-31T00:00:00Z",
            "can_edit": true,
        }});
        self.answer = format!("{answer}\n").into_bytes();
        Ok(bytes.len())
    }
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.answer.len().min(buf.len());
        buf[..n].copy_from_slice(&self.answer[..n]);
        self.answer.drain(..n);
        Ok(n)
    }
}

/// One connection to the room's server on this computer: a socket, or one HTTP request. Returns
/// the request's first line and `Authorization` header.
#[allow(clippy::result_large_err)] // the handshake callback's type is the socket library's
fn serve(mut stream: TcpStream, seen: &Mutex<Vec<(String, String)>>) {
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut head = [0_u8; 4096];
    let upgrade = loop {
        let n = stream.peek(&mut head).unwrap();
        let text = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
        if text.contains("\r\n\r\n") {
            break text.contains("upgrade: websocket");
        }
        assert!(n > 0, "the request was cut off");
    };
    if upgrade {
        use tungstenite::handshake::server::{Request, Response};
        let mut ws = tungstenite::accept_hdr(stream, |request: &Request, response: Response| {
            let authorization = request.headers().get("authorization").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
            seen.lock().unwrap().push((format!("GET {}", request.uri()), authorization));
            Ok(response)
        })
        .unwrap();
        // The join is answered, then the room closes.
        ws.read().unwrap();
        ws.send(tungstenite::Message::text(r#"{"type":"live_joined","people":[]}"#)).unwrap();
        // Read until the client has left or closed.
        while ws.read().is_ok() {
            let _ = ws.close(None);
        }
        return;
    }
    let mut request = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&request[..end]).into_owned();
            let length = text
                .lines()
                .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                let first = text.lines().next().unwrap_or_default().trim_end_matches(" HTTP/1.1").to_string();
                let authorization = text
                    .lines()
                    .find_map(|line| line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("authorization")))
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                let status = if first.starts_with("POST") {
                    "500 Internal Server Error"
                } else if first.contains("live-base") || first.starts_with("PUT") {
                    "204 No Content"
                } else {
                    "200 OK"
                };
                seen.lock().unwrap().push((first, authorization));
                let body: &[u8] = if status == "200 OK" { b"bytes" } else { b"" };
                write!(stream, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(body).unwrap();
                return;
            }
        }
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "the request was cut off");
        request.extend_from_slice(&buf[..n]);
    }
}

/// A whole join with the real pipe client, socket and HTTP calls, every log line kept: the pass
/// goes only into `Authorization` headers.
#[test]
fn pass_never_appears_in_logs_or_args() {
    let capture = captured();
    let _level = LOG_LEVEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // As a launch with `RUST_LOG=trace` would have it: the request itself must lower it.
    log::set_max_level(log::LevelFilter::Trace);
    // Crash notes and anything else the connection might write go under this folder.
    let data = std::env::temp_dir().join(format!("pdfcraft-pass-leak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let notes = super::notes::FileNotes::in_data_folder(data.clone());
    live_seat::CrashNotes::write(&notes, "pdfcraft-live-applying:doc-1", "3");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let server_seen = Arc::clone(&seen);
    // Never joined: it waits for connections until the test binary ends.
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let seen = Arc::clone(&server_seen);
            std::thread::spawn(move || serve(stream, &seen));
        }
    });
    let address = Address::parse(&format!("{origin}/lib-1/item-1")).unwrap();
    let channel = AnsweringChannel { origin: origin.clone(), answer: Vec::new(), asked: 0 };
    let worker = socket::spawn(
        address,
        Box::new(move || {
            let client = PipeClient::new(Box::new(channel), Some(super::now() + Duration::from_secs(5)));
            Ok(Box::new(client) as Box<dyn PassSource>)
        }),
        Box::new(socket::dial),
        Arc::new(Https::new()),
        Arc::new(|| ()),
    )
    .unwrap();
    let until = |what: &str, is: &dyn Fn(&Event) -> bool| {
        for _ in 0..1000 {
            let event = worker.events.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("no {what}"));
            if is(&event) {
                return;
            }
        }
        panic!("no {what}");
    };
    let send = |command| assert!(worker.commands.send(command).is_ok());
    until("socket", &|e| matches!(e, Event::Open));
    send(Command::Send(r#"{"type":"live_join"}"#.to_string()));
    until("answer", &|e| matches!(e, Event::Frame(_)));
    send(Command::Load { revision: Some("r1".into()), at: 0 });
    until("base", &|e| matches!(e, Event::Base(_)));
    send(Command::MediaPut { sha256: SHA.to_string(), mime: "image/png".to_string(), bytes: Arc::new(b"picture".to_vec()) });
    until("picture stored", &|e| matches!(e, Event::MediaStored { ok: true, .. }));
    send(Command::MediaGet { sha256: SHA.to_string() });
    until("picture", &|e| matches!(e, Event::Media { bytes: Some(_), .. }));
    send(Command::Checkpoint(checkpoint()));
    // Answered with an error: the failure is logged.
    send(Command::Hash(HashJob { ticket: "t-2".into(), at: 1, sha256: SHA.into(), session_sha256: SHA.into() }));
    let calls = |needle: &str| seen.lock().unwrap().iter().any(|(line, _)| line.contains(needle));
    for _ in 0..500 {
        if calls("live-checkpoint?") && calls("/hash") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // A second socket, with a renewed pass.
    send(Command::Reset("desync"));
    send(Command::Retry);
    until("second socket", &|e| matches!(e, Event::Open));
    send(Command::Leave);
    until("release", &|e| matches!(e, Event::Released));

    let seen = seen.lock().unwrap();
    assert!(seen.len() >= 8, "{} requests", seen.len());
    for (line, authorization) in seen.iter() {
        assert!(authorization.starts_with("Bearer rp_"), "{line}: the pass goes as the bearer");
        assert!(!line.contains(SECRET), "a request line holds the pass");
    }
    let lines = capture.0.lock().unwrap();
    assert!(lines.iter().any(|line| line.contains("live:")));
    let leaked: Vec<_> = lines.iter().filter(|line| line.contains(SECRET)).map(|line| line.split(' ').next().unwrap_or_default()).collect();
    assert!(leaked.is_empty(), "log lines from {leaked:?} hold the pass");
    assert!(!format!("{:?}", pass(1)).contains(SECRET), "Debug of the pass shows it");
    assert!(!format!("{:?}", pass(1).pass).contains(SECRET));
    assert!(!format!("{:?}", Room::from(&pass(1))).contains(SECRET));
    // Arguments: DriveCraft's command line, and this process's own.
    let command = super::pipe::drivecraft_command(Path::new("C:/Program Files/ThineCraft/pdfcraft.exe")).unwrap();
    assert!(command.get_args().all(|arg| !arg.to_string_lossy().contains(SECRET)));
    assert!(std::env::args_os().all(|arg| !arg.to_string_lossy().contains(SECRET)));
    // Panic text: a panic that names the pass names it hidden.
    let panicked = std::panic::catch_unwind(|| panic!("{:?} {:?}", pass(1), Err::<(), _>(pass(2).pass)));
    let text = panicked.err().and_then(|payload| payload.downcast::<String>().ok()).map(|text| *text).unwrap_or_default();
    assert!(text.contains("Secret(hidden)") && !text.contains(SECRET), "a panic shows the pass");
    // Files: the crash notes and the rest of the data folder.
    let mut folders = vec![data.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                assert!(!String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(SECRET), "{} holds the pass", path.display());
            }
        }
    }
    assert!(live_seat::CrashNotes::read(&notes, "pdfcraft-live-applying:doc-1").is_some(), "the notes folder was looked at");
    let _ = std::fs::remove_dir_all(&data);
}
