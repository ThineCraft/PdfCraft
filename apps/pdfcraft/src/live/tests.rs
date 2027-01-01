use std::path::{Path, PathBuf};

use craft::host::{Files, Picked, ScriptedFiles};
use pdfcraft_ui_egui::{PdfCraftApp, SaveTarget};

use super::*;
use crate::startup::{shown, test_app, test_app_with};

const PDF: &[u8] = include_bytes!("../../../../crates/ui-egui/tests/data/form.pdf");
const ADDRESS: &str = "https://share.example.com/lib-1/item-1";

/// A folder with a live file and another PDF, and a single-instance profile of its own (short:
/// socket paths are limited).
struct Folder {
    dir: PathBuf,
    live: String,
    other: String,
}

impl Folder {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pcl{}{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, PDF).unwrap();
            path.to_string_lossy().into_owned()
        };
        let (live, other) = (file("live.pdf"), file("other.pdf"));
        Self { dir, live, other }
    }

    fn root(&self) -> Option<&Path> {
        Some(&self.dir)
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    fn claim_live(&self) -> Claim {
        single_instance::claim_live(ADDRESS, Path::new(&self.live), std::slice::from_ref(&self.live), self.root())
    }

    /// A plain launch of `file`.
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    fn launch(&self, file: &str) -> Claim {
        single_instance::claim(&[file.to_string()], true, false, self.root())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

type Window = egui_kittest::Harness<'static, PdfCraftApp>;

fn frames(window: &mut Window) {
    window.run_steps(3);
}

fn ordinary(folder: &Folder) -> Window {
    let mut app = test_app();
    guard_live_files(&mut app, folder.root());
    shown(app)
}

fn live_window(folder: &Folder, instance: Option<&Server>) -> (Window, LiveHost) {
    let mut app = test_app();
    let host = LiveHost::locked(&mut app, &folder.live, false, instance, folder.root());
    let mut window = shown(app);
    frames(&mut window);
    (window, host)
}

/// An ordinary window whose writes are recorded in the returned file service.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn recorded(folder: &Folder) -> (Window, Arc<ScriptedFiles>) {
    let files = Arc::new(ScriptedFiles::new());
    let mut app = test_app_with(files.clone());
    guard_live_files(&mut app, folder.root());
    (shown(app), files)
}

/// File › Save As, the picker answering `to`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn save_as(window: &mut Window, files: &ScriptedFiles, to: &str) {
    files.answer_next(Picked::Paths(vec![to.into()])).unwrap();
    let ctx = window.ctx.clone();
    window.state_mut().save_active(&ctx, SaveTarget::As);
    frames(window);
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// Drops the file at `path` on the window.
fn drop_file(window: &mut Window, path: &str) {
    window.input_mut().dropped_files.push(Arc::new(Dropped(path.into())));
    frames(window);
}

/// Opens `path` as File › Open does.
fn open(window: &mut Window, path: &str) {
    window.state_mut().open_path(path);
    frames(window);
}

/// File › Save of the document in front, with a change to write.
fn save(window: &mut Window) -> bool {
    let ctx = window.ctx.clone();
    let saved = window.state_mut().save_active(&ctx, SaveTarget::InPlace);
    frames(window);
    saved
}

#[test]
fn sharecraft_needs_exactly_one_file() {
    let some = || Some(ADDRESS.to_string());
    let (a, b) = ("a.pdf".to_string(), "b.pdf".to_string());
    assert_eq!(live_target(some(), std::slice::from_ref(&a)), Some(LiveTarget { address: Address::parse(ADDRESS).unwrap(), path: a.clone() }));
    assert_eq!(live_target(some(), &[]), None);
    assert_eq!(live_target(some(), &[a.clone(), b]), None);
    assert_eq!(live_target(None, &[a]), None);
}

#[test]
fn live_window_never_opens_a_second_tab() {
    let folder = Folder::new("locked");
    let (mut window, _host) = live_window(&folder, None);
    assert_eq!(window.state().views.len(), 1);
    open(&mut window, &folder.other);
    let ctx = window.ctx.clone();
    window.state_mut().open_recent(&folder.other);
    drop_file(&mut window, &folder.other);
    window.state_mut().execute(&ctx, "file.open");
    frames(&mut window);
    let app = window.state();
    assert_eq!(app.views.len(), 1);
    assert_eq!(app.session.get(app.views[0].id).and_then(|d| d.path.clone()), Some(folder.live.clone()));
}

/// Until a room is joined nothing changes the document, through the edit routes or past them.
#[test]
fn a_live_window_is_read_only() {
    let folder = Folder::new("readonly");
    let (mut window, _host) = live_window(&folder, None);
    let app = window.state_mut();
    let id = app.views[0].id;
    let rotate = Edit::RotatePages { pages: vec![0], degrees: 90 };
    assert!(app.session.apply(id, rotate).is_err());
    assert!(!app.session.get(id).unwrap().dirty);
    assert!(!save(&mut window));
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF);
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn live_launch_takes_no_hand_offs() {
    let folder = Folder::new("nohandoff");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let intake = server.connect(&egui::Context::default());
    // Another file's plain launch opens its own window, never this one.
    let Claim::Primary(_ordinary) = folder.launch(&folder.other) else { panic!("an ordinary window of its own") };
    assert!(intake.take().is_empty());
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn second_open_of_a_live_file_focuses_existing_window() {
    let folder = Folder::new("focus");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let intake = server.connect(&egui::Context::default());
    let asked = server.asked_forward();
    // Explorer double-click, `pdfcraft -- <path>`, however it is spelled.
    let spelled = if cfg!(windows) { folder.live.to_uppercase() } else { folder.live.clone() };
    let paged = format!("{}#page=1", folder.live);
    let again: [&dyn Fn() -> Claim; 4] =
        [&|| folder.claim_live(), &|| folder.launch(&folder.live), &|| folder.launch(&spelled), &|| folder.launch(&paged)];
    for again in again {
        assert!(matches!(again(), Claim::HandedOff));
        assert!(asked.swap(false, Ordering::SeqCst), "the window is asked forward");
    }
    assert!(intake.take().is_empty(), "and opens nothing");
    // Combining only reads the file: that launch goes where it always did.
    assert!(!matches!(single_instance::claim(std::slice::from_ref(&folder.live), true, true, folder.root()), Claim::HandedOff));
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn an_ordinary_window_refuses_the_live_file() {
    let folder = Folder::new("refuse");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let asked = server.asked_forward();
    let mut window = ordinary(&folder);
    open(&mut window, &folder.live);
    assert!(window.state().views.is_empty(), "no editable copy");
    assert!(asked.swap(false, Ordering::SeqCst), "the live window comes forward");
    window.state_mut().open_recent(&folder.live);
    drop_file(&mut window, &folder.live);
    frames(&mut window);
    assert!(window.state().views.is_empty());
    open(&mut window, &folder.other);
    assert_eq!(window.state().views.len(), 1);
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_window_that_had_the_file_open_never_writes_it() {
    let folder = Folder::new("write");
    let elsewhere = folder.dir.join("copy.pdf").to_string_lossy().into_owned();
    // Opened before the file went live.
    let (mut early, early_files) = recorded(&folder);
    open(&mut early, &folder.live);
    let id = early.state().views[0].id;
    early.state_mut().session.apply(id, Edit::RotatePages { pages: vec![0], degrees: 90 }).unwrap();

    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let asked = server.asked_forward();
    assert!(!save(&mut early));
    assert!(early.state().session.get(id).unwrap().dirty, "still unsaved");
    save_as(&mut early, &early_files, &folder.live);
    let (mut other, other_files) = recorded(&folder);
    open(&mut other, &folder.other);
    save_as(&mut other, &other_files, &folder.live);
    assert!(early_files.written().is_empty() && other_files.written().is_empty(), "nothing is written onto the live file");

    save_as(&mut early, &early_files, &elsewhere);
    assert_eq!(early_files.written(), [PathBuf::from(&elsewhere)], "Save As elsewhere still works");
    assert!(!asked.load(Ordering::SeqCst), "a refused write leaves the live window where it is");
}
/// A window whose file never opens will never join: it holds no claim, so a plain open works.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_released_claim_lets_a_plain_open_work() {
    let folder = Folder::new("release");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let (mut window, mut host) = live_window(&folder, Some(&server));
    let mut other = ordinary(&folder);
    open(&mut other, &folder.live);
    assert!(other.state().views.is_empty());

    host.release(window.state_mut());
    frames(&mut window);
    open(&mut other, &folder.live);
    assert_eq!(other.state().views.len(), 1);
    assert!(!matches!(folder.launch(&folder.live), Claim::HandedOff));
    assert!(matches!(folder.claim_live(), Claim::Primary(_)), "a later live open starts its own");
    // The window that was locked is ordinary now.
    open(&mut window, &folder.other);
    assert_eq!(window.state().views.len(), 2);
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_live_file_that_cannot_be_opened_is_given_up() {
    let folder = Folder::new("broken");
    std::fs::write(&folder.live, b"not a PDF").unwrap();
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let (mut window, mut host) = live_window(&folder, Some(&server));
    let ctx = window.ctx.clone();
    host.pump(window.state_mut(), &ctx);
    assert!(!single_instance::held_live(Path::new(&folder.live), folder.root()));
}

/// Only an address of a ShareCraft file makes a live window: anything else opens the file on its
/// own, and no pipe is asked about it.
#[test]
fn an_address_that_names_no_sharecraft_file_opens_the_file_on_its_own() {
    for bad in ["s/l/i", "http://share.example.com/l/i", "https://u@s/l/i", "https://s/l"] {
        assert_eq!(live_target(Some(bad.to_string()), &["a.pdf".to_string()]), None, "{bad}");
    }
}

// ---- joining the room ----

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::time::Duration;

use super::pipe::{Address, PassError, PassSource};
use super::strip::{self, LiveState, Why};
use super::transport_tests::{FakePipe, FakeTransfer, RoomState, SECRET, captured, fake_dial};

/// Another file of the same library.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
const OTHER_ADDRESS: &str = "https://share.example.com/lib-1/item-2";

/// What the stand-ins saw.
struct Fakes {
    room: Arc<Mutex<RoomState>>,
    asked: Arc<AtomicUsize>,
    /// DriveCraft's pipe was closed.
    released: Arc<AtomicBool>,
    /// DriveCraft's pipe was asked for at all.
    connected: Arc<AtomicBool>,
    /// The room's HTTP side: its stored file and live media.
    transfer: Arc<FakeTransfer>,
}

/// A connection to stand-ins: DriveCraft refusing with `refuse` or giving passes, a room whose
/// stored file is `base`, and crash notes in `data`.
fn connection(refuse: Option<PassError>, data: &Path, base: &[u8]) -> (Connection, Fakes) {
    captured();
    let room: Arc<Mutex<RoomState>> = Arc::default();
    let (asked, released, connected) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let pipe = FakePipe { refuse: Arc::new(Mutex::new(refuse)), asked: Arc::clone(&asked), released: Arc::clone(&released) };
    let opened = Arc::clone(&connected);
    let transfer = Arc::new(FakeTransfer::storing(base));
    let connection = Connection {
        connect: Box::new(move || {
            opened.store(true, Ordering::SeqCst);
            Ok(Box::new(pipe) as Box<dyn PassSource>)
        }),
        dial: fake_dial(&room),
        transfer: Arc::clone(&transfer) as Arc<dyn super::transfer::Transfer>,
        notes: Arc::new(super::notes::FileNotes::in_data_folder(data.to_path_buf())),
    };
    (connection, Fakes { room, asked, released, connected, transfer })
}

/// The room's answer to the join, with the stored revision `r1` as the base.
fn joined_frames(participant: u32) -> [String; 2] {
    let joined = serde_json::json!({
        "type":"live_joined", "session":"00000000-0000-0000-0000-00000000005e", "participant":participant,
        "place":{"is":"new"}, "can_edit":true, "heartbeat_ms":60_000, "people":[]
    });
    let catchup = serde_json::json!({"type":"catchup","base":0,"revision":"r1","from":0,"head":0});
    [joined.to_string(), catchup.to_string()]
}

/// A live file's window as the launch makes it, joining over stand-ins.
struct Joining {
    window: egui_kittest::Harness<'static, crate::DesktopShell>,
    fakes: Fakes,
    clock: Arc<AtomicU64>,
}

fn joining(folder: &Folder, instance: Option<&Server>, refuse: Option<PassError>) -> Joining {
    joining_with(folder, instance, refuse, test_app())
}

fn joining_with(folder: &Folder, instance: Option<&Server>, refuse: Option<PassError>, app: PdfCraftApp) -> Joining {
    joining_on(folder, instance, refuse, app, PDF)
}

/// Joining a room whose stored file is `base`.
fn joining_on(folder: &Folder, instance: Option<&Server>, refuse: Option<PassError>, mut app: PdfCraftApp, base: &[u8]) -> Joining {
    let ctx = egui::Context::default();
    let (connection, fakes) = connection(refuse, &folder.dir, base);
    let mut host = LiveHost::locked(&mut app, &folder.live, false, instance, folder.root());
    let clock = host.test_clock();
    let target = LiveTarget { address: Address::parse(ADDRESS).unwrap(), path: folder.live.clone() };
    host.join(&mut app, &target, instance, &ctx, connection);
    let shell = crate::DesktopShell { app, live: Some(host) };
    let window = egui_kittest::Harness::builder().build_eframe(move |cc| {
        crate::tests::install_runtime(&cc.egui_ctx);
        shell
    });
    Joining { window, fakes, clock }
}

impl Joining {
    fn host(&self) -> &LiveHost {
        self.window.state().live.as_ref().unwrap()
    }

    fn app(&self) -> &PdfCraftApp {
        &self.window.state().app
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..600 {
            self.window.run_steps(1);
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}; {:?}", self.host().state());
    }

    fn heard_join(&self) -> bool {
        self.fakes.room.lock().unwrap().heard.iter().any(|frame| frame.contains("live_join"))
    }

    fn answer_join(&self) {
        let mut room = self.fakes.room.lock().unwrap();
        for frame in joined_frames(3) {
            room.incoming.push_back(Some(frame));
        }
    }

    /// Not live, for `state`: the window is ordinary and DriveCraft's pipe is closed.
    fn not_live(&self, state: LiveState, text: &str) {
        assert_eq!(self.host().state(), state);
        assert_eq!(self.host().strip_view().text, text);
        assert!(!self.app().files_locked, "an ordinary window");
        assert_eq!(self.app().views.len(), 1, "on the local copy");
    }
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn joins_and_shows_live_in_sharecraft() {
    let folder = Folder::new("join");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), None);
    assert_eq!(w.host().strip_view().text, strip::JOINING);
    w.until("the join", Joining::heard_join);
    assert!(w.app().files_locked, "read-only until joined");
    w.answer_join();
    w.until("live", |w| w.host().state() == LiveState::Live { view_only: false });
    assert_eq!(w.host().strip_view().text, strip::LIVE);
    w.window.run_steps(2);
    assert_eq!(w.app().views.len(), 1, "the room's document, alone");
    assert!(w.app().files_locked);
    assert!(single_instance::held_live(Path::new(&folder.live), folder.root()), "the file stays this window's");
    assert_eq!(w.fakes.asked.load(Ordering::SeqCst), 1, "one pass for one socket");
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF, "the local file is not written");
    // The pass went nowhere but the stand-ins: no log line, no file in the folder.
    let leaked = captured().0.lock().unwrap().iter().any(|line| line.contains(SECRET));
    assert!(!leaked, "a log line holds the pass");
    // (The single-instance sockets in it cannot be read as files; they hold nothing.)
    let written: Vec<_> = walk(&folder.dir).into_iter().filter_map(|entry| std::fs::read(&entry).ok().map(|bytes| (entry, bytes))).collect();
    assert!(written.iter().any(|(entry, _)| entry.ends_with("live.pdf")), "the folder was read");
    for (entry, bytes) in written {
        assert!(!String::from_utf8_lossy(&bytes).contains(SECRET), "{} holds the pass", entry.display());
    }
}

// ---- saving through the room ----

use crate::DesktopShell;

/// What a Save of the live file's window says once the room is over.
const NO_LONGER_LIVE: &str = "This document is no longer live. Reopen it from DriveCraft, or use Save As to keep a copy.";
/// What a write onto the live file's own path says while the window is in the room.
const SAVES_THERE: &str = "This document is live in ShareCraft; it saves there.";

/// A live window in the room, with both claims, over stand-ins; its file service is `app`'s.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn joined_with(folder: &Folder, server: &Server, app: PdfCraftApp) -> Joining {
    let mut w = joining_with(folder, Some(server), None, app);
    w.until("the join", Joining::heard_join);
    w.answer_join();
    w.until("live", |w| w.host().state() == LiveState::Live { view_only: false });
    w.window.run_steps(2);
    w
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn joined(folder: &Folder, server: &Server) -> Joining {
    joined_with(folder, server, test_app())
}

impl Joining {
    /// Runs `call` on the app as a frame does: with the room's document lent to it.
    fn inside<T>(&mut self, call: impl FnOnce(&mut PdfCraftApp, &egui::Context) -> T) -> T {
        let ctx = self.window.ctx.clone();
        let DesktopShell { app, live } = self.window.state_mut();
        match live {
            Some(live) => live.during(app, |app| call(app, &ctx)),
            None => call(app, &ctx),
        }
    }

    /// A change of this person's: the first page turned.
    fn rotate(&mut self) -> bool {
        self.inside(|app, ctx| app.apply_edit(ctx, Edit::RotatePages { pages: vec![0], degrees: 90 }))
    }

    /// File › Save (Ctrl+S): `None` when it is greyed out.
    fn save(&mut self) -> Option<bool> {
        let saved = self.inside(|app, ctx| {
            let enabled = app.can_run("file.save");
            enabled.then(|| app.save_active(ctx, SaveTarget::InPlace))
        });
        self.window.run_steps(2);
        saved
    }

    /// File › Save As, the picker answering `to`.
    fn save_as(&mut self, files: &ScriptedFiles, to: &Path) {
        files.answer_next(Picked::Paths(vec![to.to_path_buf()])).unwrap();
        self.inside(|app, ctx| app.save_active(ctx, SaveTarget::As));
        self.window.run_steps(3);
    }

    /// The window's own changes the room heard.
    fn entries(&self) -> usize {
        self.fakes.room.lock().unwrap().heard.iter().filter(|frame| frame.starts_with(r#"{"type":"entry""#)).count()
    }

    /// The room sends the window's own entries back, numbered from 1: that confirms them.
    /// Returns how many there are.
    fn confirm(&self) -> u64 {
        self.confirm_after(0)
    }

    /// The window's own entries back, numbered after `seq`; returns the last number.
    fn confirm_after(&self, mut seq: u64) -> u64 {
        let heard = self.fakes.room.lock().unwrap().heard.clone();
        let sent: Vec<serde_json::Value> = heard.iter().filter_map(|frame| serde_json::from_str(frame).ok()).collect();
        let client = sent.iter().find(|frame| frame["type"] == "live_join").unwrap()["client"].clone();
        let mut room = self.fakes.room.lock().unwrap();
        for entry in sent.iter().filter(|frame| frame["type"] == "entry") {
            seq += 1;
            let echo = serde_json::json!({
                "at_ms":1_795_219_200_000_i64, "seed":7, "kind":"change", "participant":3, "client":client,
                "local":entry["local"], "seen":entry["seen"], "payload":entry["payload"], "cancelled":false});
            // The server writes a frame's type first, which the room's thread reads from its start.
            room.incoming.push_back(Some(format!(r#"{{"type":"entry","entry":{{"seq":{seq},{}}}"#, &echo.to_string()[1..])));
        }
        seq
    }

    /// The room stored a version holding its log through `through`.
    fn stored(&self, through: u64) {
        let frame = format!(r#"{{"type":"saved","revision":"r2","through":{through},"verified":false,"major":false}}"#);
        self.fakes.room.lock().unwrap().incoming.push_back(Some(frame));
    }

    /// A few frames, with time for the room's thread.
    fn linger(&mut self) {
        for _ in 0..20 {
            self.window.run_steps(1);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The text of every notice the window shows.
    fn notices(&self) -> Vec<String> {
        use craft::ui::runtime::{env::WindowKey, toast};
        toast::cards(&self.window.ctx, &WindowKey::main())
            .into_iter()
            .map(|card| {
                let toast = &card.toast;
                let parts = toast.title.iter().chain(std::iter::once(&toast.message)).chain(&toast.lines);
                parts.map(|part| part.as_str()).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")
            })
            .collect()
    }

    fn told(&self, text: &str) -> bool {
        self.notices().iter().any(|notice| notice.contains(text))
    }

    /// The room is over after `frame`, and DriveCraft's pipe is closed.
    fn end_with(&mut self, frame: &str) {
        self.fakes.room.lock().unwrap().incoming.push_back(Some(frame.to_string()));
        self.until("ended", |w| w.host().strip_view().text == strip::ENDED && w.fakes.released.load(Ordering::SeqCst));
        self.linger();
    }
}

/// Before the join the window is read-only and Save is greyed; once in the room, Save is there.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn window_is_read_only_until_joined() {
    let folder = Folder::new("unjoined");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), None);
    w.until("the join", Joining::heard_join);
    assert!(!w.rotate(), "no change before the join");
    assert_eq!(w.save(), None, "Save is greyed");
    w.answer_join();
    w.until("live", |w| w.host().state() == LiveState::Live { view_only: false });
    w.window.run_steps(2);
    assert!(w.rotate(), "a change once in the room");
    assert!(w.save().is_some(), "Save is there");
}

/// Save, Ctrl+S and the close question's Save all go to the room: the local file is never written
/// while the window is live (D591).
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn pdf_save_while_live_writes_no_local_file() {
    let folder = Folder::new("savelocal");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    let written = std::fs::metadata(&folder.live).unwrap().modified().unwrap();
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    assert_eq!(w.save(), Some(true), "the room has the change");
    let ctx = w.window.ctx.clone();
    assert!(w.inside(|app, _| app.execute(&ctx, "file.save")), "the menu's and Ctrl+S's command");
    w.linger();
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF, "the local file is not written");
    assert_eq!(std::fs::metadata(&folder.live).unwrap().modified().unwrap(), written);
    assert_eq!(walk(&folder.dir).iter().filter(|f| f.extension().is_some_and(|e| e == "pdf" || e == "tmp")).count(), 2, "and no file beside it");
    assert!(w.app().first_dirty().is_none(), "nothing to ask about on close");
    assert_eq!(w.host().state(), LiveState::Live { view_only: false });
}

/// Save As in the room writes a copy elsewhere and the window stays on the live document; onto the
/// live file's own path the window's write guard refuses, and says why.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn save_as_in_the_room_writes_only_a_copy_elsewhere() {
    let folder = Folder::new("saveas");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let files = Arc::new(ScriptedFiles::new());
    let mut w = joined_with(&folder, &server, test_app_with(files.clone()));
    assert!(w.rotate());
    w.save_as(&files, Path::new(&folder.live));
    assert!(files.written().is_empty(), "nothing is written onto the live file");
    w.until("the reason", |w| w.told(SAVES_THERE));
    let copy = folder.dir.join("copy.pdf");
    w.save_as(&files, &copy);
    assert_eq!(files.written(), std::slice::from_ref(&copy), "a copy elsewhere");
    assert_ne!(files.file(&copy).unwrap(), PDF, "with the change");
    let app = w.app();
    assert_eq!(app.session.get(app.views[0].id).and_then(|d| d.path.clone()), Some(folder.live.clone()), "still the live document");
    assert_eq!(w.host().state(), LiveState::Live { view_only: false });
    assert!(w.rotate(), "and still in the room");
}

/// The room stores on its own: Save shows "Saved to ShareCraft" once a stored version holds this
/// window's changes, and a new change takes it away.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn save_while_live_shows_saved_to_sharecraft() {
    let folder = Folder::new("saved");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    assert_eq!(w.save(), Some(true));
    w.stored(0);
    w.linger();
    assert!(!w.host().strip_view().saved, "the change is neither confirmed nor stored");
    let through = w.confirm();
    w.linger();
    assert!(!w.host().strip_view().saved, "the stored version is older than the change");
    w.stored(through);
    w.until("saved", |w| w.host().strip_view().saved);
    assert_eq!(w.host().strip_view().text, strip::LIVE);
    assert!(w.rotate());
    w.until("no longer saved", |w| !w.host().strip_view().saved);
}

/// A window that joined and lost the room stays read-only on its copy: no Save writes the live
/// file, a change the room never confirmed is asked about on close, and Save As keeps it elsewhere.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn joined_then_ended_window_never_writes_and_keeps_what_the_room_lost() {
    let folder = Folder::new("ended");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let files = Arc::new(ScriptedFiles::new());
    let mut w = joined_with(&folder, &server, test_app_with(files.clone()));
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    // Removed from the room before it confirmed the change.
    w.end_with(r#"{"type":"removed"}"#);
    assert!(!w.rotate(), "read-only");
    assert_eq!(w.save(), Some(false), "Save writes nothing");
    w.until("the reason", |w| w.told(NO_LONGER_LIVE));
    w.save_as(&files, Path::new(&folder.live));
    assert!(files.written().is_empty(), "nothing onto the live file, though the claims are given up");
    assert!(w.app().first_dirty().is_some(), "the lost change is asked about on close");
    let copy = folder.dir.join("kept.pdf");
    w.save_as(&files, &copy);
    assert_eq!(files.written(), std::slice::from_ref(&copy));
    assert_ne!(files.file(&copy).unwrap(), PDF, "the copy keeps the change");
    assert!(!w.rotate(), "still read-only");
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF);
}

/// The room confirmed everything before it ended: nothing is asked on close.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn an_ended_window_with_nothing_lost_closes_unasked() {
    let folder = Folder::new("endedclean");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    w.confirm();
    w.linger();
    w.end_with(r#"{"type":"removed"}"#);
    assert!(w.app().first_dirty().is_none());
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF);
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn engine_mismatch_shows_version_text_and_stops() {
    let folder = Folder::new("mismatch");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), None);
    w.until("the join", Joining::heard_join);
    w.fakes.room.lock().unwrap().incoming.push_back(Some(r#"{"type":"engine_mismatch","room_engine":"older"}"#.to_string()));
    w.until("unlocked", |w| !w.app().files_locked);
    w.not_live(LiveState::WrongVersion, strip::WRONG_VERSION);
    assert!(w.fakes.released.load(Ordering::SeqCst), "the pipe is closed");
    let dials = w.fakes.room.lock().unwrap().dials;
    w.linger();
    assert_eq!(w.fakes.room.lock().unwrap().dials, dials, "no reconnecting");
}

// ---- the room's work on the desktop: others' changes, calculations, media, trust, restarts ----

use pdfcraft_engine::{FieldValue, NewAnnotation, NoteIcon, Shape, SignatureStatus, Style};
use pdfcraft_live::host::hex;

use super::transport_tests::{DOC, KILL_THREAD};

/// What someone else in the room, participant `participant` on the stored file `base`, sends for
/// each of `edits`, every one made before they saw anything: the payloads, and the live media they
/// need, by hash.
fn others_edits(base: &[u8], participant: u32, edits: Vec<Edit>) -> (Vec<String>, Vec<(String, Vec<u8>)>) {
    use live_seat::{LiveEditorMsg, LivePageMsg, LiveSeat, PageBase, SeatAdapter};
    use pdfcraft_live::seat::{PdfSeatAdapter, media_stored, submit_edit, take_media_puts};
    let mut seat = LiveSeat::new(PdfSeatAdapter::new(DOC), Arc::new(super::NoNotes));
    let format = seat.adapter().format().to_string();
    seat.handle(LivePageMsg::Start { document: DOC.into(), format, can_edit: true }, 1);
    seat.handle(LivePageMsg::Open, 2);
    for frame in joined_frames(participant) {
        seat.handle(LivePageMsg::Frame(frame), 3);
    }
    seat.handle(LivePageMsg::Base(PageBase { revision: Some("r1".into()), at: 0, bytes: base.to_vec(), session_data: None, stamp: None }), 4);
    let (mut payloads, mut media) = (Vec::new(), Vec::new());
    for edit in edits {
        let mut out = submit_edit(&mut seat, 10, edit).expect("the change is made");
        for put in take_media_puts(&mut seat) {
            media.push((hex(&put.sha256), put.bytes.clone()));
            out.extend(media_stored(&mut seat, 11, put.sha256, true));
        }
        out.extend(seat.handle(LivePageMsg::Tick, 2_000));
        payloads.extend(out.iter().filter_map(|message| match message {
            LiveEditorMsg::Send(frame) => {
                let frame: serde_json::Value = serde_json::from_str(frame).ok()?;
                (frame["type"] == "entry").then(|| frame["payload"].as_str().map(str::to_string)).flatten()
            }
            _ => None,
        }));
    }
    (payloads, media)
}

/// A comment on the first page.
fn note(text: &str) -> Edit {
    let shape = Shape::Note { at: [50.0, 50.0], icon: NoteIcon::Comment };
    Edit::AddAnnotation(NewAnnotation { page: 0, style: Style::default_for(&shape), shape, contents: text.into(), author: "Ann".into() })
}

/// Bytes no filter shrinks under the inline limit, so they travel as live media.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15_u64 ^ seed;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect()
}

fn attachment(bytes: Vec<u8>) -> Edit {
    Edit::AddAttachment { name: "photo.bin".into(), bytes, description: None, mime: None }
}

/// One page with fields `a`, `b` and `total`, which the form calculates as a + b.
fn sum_form() -> Vec<u8> {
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
    out
}

/// A person in the room's people list.
fn person(participant: u32) -> serde_json::Value {
    let nil = "00000000-0000-0000-0000-000000000000";
    serde_json::json!({"participant":participant,"client":nil,"user":nil,"name":format!("P{participant}"),"can_edit":true,"connected":true})
}

/// A live window in the room on the stored file `base`, the room naming `people`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn joined_on(folder: &Folder, server: &Server, app: PdfCraftApp, base: &[u8], people: &[u32]) -> Joining {
    let mut w = joining_on(folder, Some(server), None, app, base);
    w.until("the join", Joining::heard_join);
    w.answer_join_with("new", people);
    w.until("live", |w| w.host().state() == LiveState::Live { view_only: false });
    w.window.run_steps(2);
    w
}

impl Joining {
    /// The room's answer to a join placed `place`, naming `people`.
    fn answer_join_with(&self, place: &str, people: &[u32]) {
        let joined = serde_json::json!({
            "type":"live_joined", "session":"00000000-0000-0000-0000-00000000005e", "participant":3,
            "place":{"is":place}, "can_edit":true, "heartbeat_ms":60_000, "people":people.iter().map(|p| person(*p)).collect::<Vec<_>>()
        });
        let catchup = serde_json::json!({"type":"catchup","base":0,"revision":"r1","from":0,"head":0});
        let mut room = self.fakes.room.lock().unwrap();
        room.incoming.push_back(Some(joined.to_string()));
        room.incoming.push_back(Some(catchup.to_string()));
    }

    /// The room passes on participant `participant`'s change at `seq`, made having seen nothing.
    fn hear_entry(&self, seq: u64, participant: u32, payload: &str) {
        let entry = serde_json::json!({
            "seq":seq, "at_ms":1_795_219_200_000_i64, "seed":7, "kind":"change", "participant":participant,
            "client":format!("00000000-0000-4000-8000-{participant:012}"), "local":1, "seen":0, "payload":payload, "cancelled":false});
        let frame = format!(r#"{{"type":"entry","entry":{entry}}}"#);
        self.fakes.room.lock().unwrap().incoming.push_back(Some(frame));
    }

    /// Waits until `done` holds of the app as its frames see it: with the room's document lent.
    fn until_shown(&mut self, what: &str, done: impl Fn(&PdfCraftApp) -> bool) {
        for _ in 0..600 {
            self.window.run_steps(1);
            if self.inside(|app, _| done(app)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}; {:?}", self.host().state());
    }

    fn joins_heard(&self) -> usize {
        self.fakes.room.lock().unwrap().heard.iter().filter(|frame| frame.contains("live_join")).count()
    }

    fn room(&self) -> &super::room::Room {
        self.host().room.as_ref().expect("a room")
    }
}

/// The shown document's comments.
fn comments(app: &PdfCraftApp) -> Vec<String> {
    let Some(doc) = app.views.first().and_then(|view| app.session.get(view.id)) else { return Vec::new() };
    doc.info.annotations.iter().filter_map(|a| a.contents.clone()).collect()
}

/// The shown document's value of field `name`.
fn field(app: &PdfCraftApp, name: &str) -> Vec<String> {
    let Some(doc) = app.views.first().and_then(|view| app.session.get(view.id)) else { return Vec::new() };
    doc.form.iter().find(|f| f.name == name).map(|f| f.value.clone()).unwrap_or_default()
}

/// Someone else's comment shows in the window, and nothing of the window's goes out for it.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn remote_annotation_appears() {
    let folder = Folder::new("remote");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    let (payloads, _) = others_edits(PDF, 2, vec![note("From Ann")]);
    w.hear_entry(1, 2, &payloads[0]);
    w.until_shown("the comment", |app| comments(app).iter().any(|c| c == "From Ann"));
    w.linger();
    assert_eq!(w.entries(), 0, "nothing of this window's goes out");
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF, "the local file is not written");
}

/// Two people fill a field each at once: the window, the lowest editor in the room, sends what
/// the form calculates from both, once.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn form_calculation_is_submitted_once() {
    let folder = Folder::new("calc");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let form = sum_form();
    let mut w = joined_on(&folder, &server, test_app(), &form, &[3, 5, 6]);
    let fill = |name: &str, value: &str| Edit::SetFieldValue { name: name.into(), value: FieldValue::Text(value.into()) };
    let (ann, _) = others_edits(&form, 5, vec![fill("a", "2")]);
    let (ben, _) = others_edits(&form, 6, vec![fill("b", "3")]);
    w.hear_entry(1, 5, &ann[0]);
    w.hear_entry(2, 6, &ben[0]);
    w.until("the calculation", |w| w.entries() == 1);
    w.until_shown("the total", |app| field(app, "total") == ["5"]);
    w.linger();
    assert_eq!(w.entries(), 1, "sent once");
}

/// A file attached here goes to the room as live media before its change; a file someone else
/// attached is fetched from the room and filled in.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn media_put_and_get_round_trip() {
    let folder = Folder::new("media");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    assert!(w.inside(|app, ctx| app.apply_edit(ctx, attachment(noise(100 * 1024, 1)))));
    w.until("the change in the room", |w| w.entries() == 1);
    assert_eq!(w.fakes.transfer.media.lock().unwrap().len(), 1, "its data went first");
    let (payloads, media) = others_edits(PDF, 2, vec![attachment(noise(100 * 1024, 2))]);
    let (hash, bytes) = media.into_iter().next().expect("the other file travels as live media");
    w.fakes.transfer.media.lock().unwrap().insert(hash.clone(), bytes);
    w.hear_entry(1, 2, &payloads[0]);
    w.until("the fetch", |w| w.fakes.transfer.gets.lock().unwrap().contains(&hash));
    w.until("filled in", |w| w.room().seat().editor().is_some_and(|editor| editor.missing_media().is_empty()));
    assert_eq!(w.fakes.transfer.gets.lock().unwrap().len(), 1, "fetched once");
}

/// A signer this person trusts shows as trusted in the room's document too (D598), as in their
/// own windows.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn signed_pdf_opens_with_desktop_trust_store_in_room() {
    let folder = Folder::new("signed");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let p12 = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/sign/tests/data/ec-p256.p12")).unwrap();
    let digital_id = pdfcraft_engine::sign::pkcs12::open(&p12, "test").unwrap();
    // After the test certificate's start date (2026-10-02).
    let mut signing = pdfcraft_engine::Session::new().with_clock(|| 1_795_000_000);
    let id = signing.open("form.pdf", None, Arc::new(PDF.to_vec()), None).unwrap();
    let options = pdfcraft_engine::SignOptions { page: 0, rect: Some([20.0, 20.0, 180.0, 60.0]), ..pdfcraft_engine::SignOptions::default() };
    let signed = signing.sign(id, &digital_id, options).unwrap().to_vec();
    let mut app = test_app();
    app.apply_trusted_certificates(vec![digital_id.certificate.clone()]);
    let mut w = joined_on(&folder, &server, app, &signed, &[]);
    let status =
        |app: &PdfCraftApp| app.views.first().and_then(|view| app.session.get(view.id)).and_then(|doc| doc.signatures.first().map(|s| s.status));
    w.until_shown("the room's document", |app| status(app).is_some());
    assert_eq!(w.inside(|app, _| status(app)), Some(SignatureStatus::Valid), "the signer is trusted here");
}

/// Requests from agents run inside the window's frames, so they reach the room's document, not the
/// local copy left behind it. (A live window starts no control server; this is the channel an
/// agent of this window would use.)
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn background_tasks_see_the_live_session() {
    let folder = Folder::new("agents");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let (requests, received) = std::sync::mpsc::channel();
    let mut app = test_app();
    app.attach_control(craft::automation::ControlChannel::new(received), None);
    let mut w = joined_with(&folder, &server, app);
    let (request, reply) = craft::automation::ControlRequest::new("ui.command", serde_json::json!({"id":"page.rotate"}));
    requests.send(request).unwrap();
    let mut answer = None;
    for _ in 0..600 {
        w.window.run_steps(1);
        if let Ok(value) = reply.try_recv() {
            answer = Some(value);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let answer = answer.expect("the request is answered");
    assert!(answer.get("error").is_none(), "{answer}");
    w.until("the change in the room", |w| w.entries() == 1);
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF, "the local file is not written");
}

/// A crash note an earlier run left in the desktop's data folder is read when the window joins
/// again; a change the room never confirmed is kept across a dropped connection and sent again
/// once the room is back. (`live-seat` keeps only the applying position across a process restart,
/// not unsent changes: closing with any asks first.)
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn unsent_entries_survive_restart_and_return() {
    let folder = Folder::new("restart");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let notes = super::notes::FileNotes::in_data_folder(folder.dir.clone());
    live_seat::CrashNotes::write(&notes, &live_seat::crash_note_key("pdfcraft", DOC), "7");
    let mut w = joined(&folder, &server);
    assert_eq!(w.room().seat().crashed_at(), Some(7), "the earlier run's note is read");
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    // The connection drops before the room confirms it.
    w.fakes.room.lock().unwrap().incoming.push_back(None);
    w.until("retrying", |w| w.host().state() == LiveState::Retrying);
    assert!(w.inside(|app, _| app.first_dirty().is_some()), "closing now asks");
    w.room().retry();
    w.until("the second join", |w| w.joins_heard() == 2);
    w.answer_join_with("kept", &[]);
    w.until("the change returns", |w| w.entries() == 2);
    w.until("live again", |w| w.host().state() == LiveState::Live { view_only: false });
}

/// The room's thread dies before the room confirmed a change: the window counts the change as
/// lost, asks on close, and its Save says it is no longer live.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_dead_room_thread_keeps_what_the_room_never_confirmed() {
    let folder = Folder::new("dead");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joined(&folder, &server);
    assert!(w.rotate());
    w.until("the change in the room", |w| w.entries() == 1);
    w.fakes.room.lock().unwrap().incoming.push_back(Some(KILL_THREAD.to_string()));
    w.until("ended", |w| w.host().strip_view().text == strip::ENDED);
    w.linger();
    assert!(w.app().first_dirty().is_some(), "the unconfirmed change is asked about on close");
    assert_eq!(w.save(), Some(false));
    w.until("the reason", |w| w.told(NO_LONGER_LIVE));
    assert_eq!(std::fs::read(&folder.live).unwrap(), PDF);
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() { folders.push(path) } else { found.push(path) }
        }
    }
    found
}

/// A window whose join fails gives up both claims once DriveCraft's pipe is closed: a later plain
/// open of the file is not handed to it, and a later live open starts its own window.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_window_that_cannot_join_gives_up_both_claims() {
    let folder = Folder::new("nojoin");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), Some(PassError::NotLive));
    w.until("not live", |w| !w.app().files_locked);
    assert!(w.fakes.released.load(Ordering::SeqCst), "the pipe is closed before the window is unlocked");
    w.not_live(LiveState::NotLive(Why::NotLive), strip::NOT_LIVE);
    assert_eq!(w.fakes.room.lock().unwrap().dials, 0, "no room without a pass");
    assert!(!single_instance::held_live(Path::new(&folder.live), folder.root()));
    assert!(!matches!(folder.launch(&folder.live), Claim::HandedOff), "a plain open is not handed to this window");
    assert!(matches!(folder.claim_live(), Claim::Primary(_)), "a later live open starts its own window");
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn gives_up_joining_after_15_seconds_and_gives_up_its_claims() {
    let folder = Folder::new("giveup");
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), None);
    w.until("the join", Joining::heard_join);
    w.clock.store(14_999, Ordering::SeqCst);
    w.window.run_steps(3);
    assert_eq!(w.host().state(), LiveState::Joining);
    assert!(w.app().files_locked, "still read-only");
    w.clock.store(15_000, Ordering::SeqCst);
    w.until("unlocked", |w| !w.app().files_locked);
    assert!(w.fakes.released.load(Ordering::SeqCst), "the pipe is closed");
    w.not_live(LiveState::NotLive(Why::Unreachable), strip::UNREACHABLE);
    assert!(!single_instance::held_live(Path::new(&folder.live), folder.root()));
    assert!(matches!(folder.claim_live(), Claim::Primary(_)));
}

/// The live file's local copy, protected by the open password `pw`.
fn protected_pdf() -> Vec<u8> {
    let mut session = Session::new();
    let id = session.open("live.pdf", None, Arc::new(PDF.to_vec()), None).unwrap();
    session.apply(id, Edit::Protect(pdfcraft_engine::Protection { open_password: Some("pw".into()), ..Default::default() })).unwrap();
    session.save_bytes(id).unwrap().as_ref().clone()
}

/// The join is timed from when the local document is open: a person slow to type the password of
/// a protected copy is not told that ShareCraft could not be reached.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn the_join_is_timed_from_the_open_document_not_the_password_question() {
    let folder = Folder::new("password");
    std::fs::write(&folder.live, protected_pdf()).unwrap();
    let Claim::Primary(server) = folder.claim_live() else { panic!("the first claim") };
    let mut w = joining(&folder, Some(&server), None);
    w.until("the password question", |w| w.app().password_prompt.is_some());
    w.clock.store(20_000, Ordering::SeqCst);
    w.linger();
    assert_eq!(w.host().state(), LiveState::Joining, "still joining while the password is typed");
    assert!(w.app().files_locked, "and read-only");
    let ctx = w.window.ctx.clone();
    w.window.state_mut().app.submit_password(&ctx, Some("pw".into()));
    w.until("the document", |w| !w.app().views.is_empty());
    w.linger();
    w.clock.store(34_000, Ordering::SeqCst);
    w.linger();
    assert_eq!(w.host().state(), LiveState::Joining, "the wait began with the open document");
    w.clock.store(35_000, Ordering::SeqCst);
    w.until("unlocked", |w| !w.app().files_locked);
    w.not_live(LiveState::NotLive(Why::Unreachable), strip::UNREACHABLE);
}

/// A window that is alone (no single-instance socket) joins nothing: it could not keep other
/// windows off the file. It says so, asks DriveCraft for nothing, and is ordinary.
#[test]
fn a_live_window_without_its_claims_does_not_join() {
    let folder = Folder::new("alone");
    let mut w = joining(&folder, None, None);
    w.window.run_steps(3);
    w.not_live(LiveState::NotLive(Why::Other), strip::WENT_WRONG);
    assert!(!w.fakes.connected.load(Ordering::SeqCst), "DriveCraft is not asked");
}

/// A window that got the file's address but not its local copy (another window holds that) joins
/// nothing either, and gives the address up again.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[test]
fn a_live_window_holding_only_the_address_does_not_join() {
    let folder = Folder::new("partial");
    let Claim::Primary(first) = folder.claim_live() else { panic!("the first claim") };
    let claim_other = || single_instance::claim_live(OTHER_ADDRESS, Path::new(&folder.live), std::slice::from_ref(&folder.live), folder.root());
    let Claim::Primary(second) = claim_other() else { panic!("the other address's claim") };
    assert!(first.holds_live_file() && !second.holds_live_file());
    let mut w = joining(&folder, Some(&second), None);
    w.window.run_steps(3);
    w.not_live(LiveState::NotLive(Why::Other), strip::WENT_WRONG);
    assert!(!w.fakes.connected.load(Ordering::SeqCst), "DriveCraft is not asked");
    assert!(matches!(claim_other(), Claim::Primary(_)), "its address was given up");
    assert!(single_instance::held_live(Path::new(&folder.live), folder.root()), "the other window keeps the file");
}
