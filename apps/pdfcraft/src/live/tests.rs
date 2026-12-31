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
}

/// A connection to stand-ins: DriveCraft refusing with `refuse` or giving passes, a room whose
/// stored file is `PDF`, and crash notes in `data`.
fn connection(refuse: Option<PassError>, data: &Path) -> (Connection, Fakes) {
    captured();
    let room: Arc<Mutex<RoomState>> = Arc::default();
    let (asked, released, connected) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let pipe = FakePipe { refuse: Arc::new(Mutex::new(refuse)), asked: Arc::clone(&asked), released: Arc::clone(&released) };
    let opened = Arc::clone(&connected);
    let connection = Connection {
        connect: Box::new(move || {
            opened.store(true, Ordering::SeqCst);
            Ok(Box::new(pipe) as Box<dyn PassSource>)
        }),
        dial: fake_dial(&room),
        transfer: Arc::new(FakeTransfer::storing(PDF)),
        notes: Arc::new(super::notes::FileNotes::in_data_folder(data.to_path_buf())),
    };
    (connection, Fakes { room, asked, released, connected })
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
    let mut app = test_app();
    let ctx = egui::Context::default();
    let (connection, fakes) = connection(refuse, &folder.dir);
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
