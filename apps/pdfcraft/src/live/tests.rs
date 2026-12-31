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
    let host = LiveHost::open(&mut app, &folder.live, false, instance, folder.root());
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
    assert_eq!(live_target(some(), std::slice::from_ref(&a)), Some(LiveTarget { address: ADDRESS.to_string(), path: a.clone() }));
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
