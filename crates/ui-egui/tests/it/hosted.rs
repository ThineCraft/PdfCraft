//! A hosted page (`files_locked`) keeps the one document its host gave it: a person can't open,
//! create or close documents by any route (menus, shortcuts, palette, Home, the tab strip, tab
//! groups, drops), so a save can only store that document. The host's own open and save still work,
//! and with the lock off New and Open work as before.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::support;

use craft::host::{Files as _, Host, Picked, ScriptedFiles, Wake};
use craft::platform::open::{FileIntake, IntakeSender};
use craft::platform::watch::FileWatch;
use egui::{Event, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use pdfcraft_engine::commands::COMMANDS;
use pdfcraft_ui_egui::{AppServices, PdfCraftApp, RecentFile};

/// An `n`-page document with a proper xref table.
fn fixture(n: usize) -> Vec<u8> {
    let mut objs: Vec<String> = vec!["<< /Type /Catalog /Pages 2 0 R >>".into()];
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    objs.push(format!("<< /Type /Pages /Kids [{}] /Count {n} /MediaBox [0 0 200 300] >>", kids.join(" ")));
    objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into());
    for i in 0..n {
        objs.push(format!("<< /Type /Page /Parent 2 0 R /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> >> >>", 5 + 2 * i));
        let body = format!("BT /F1 24 Tf 20 150 Td (Page {}) Tj ET", i + 1);
        objs.push(format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()));
    }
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

/// A scratch folder of this test's own (the tests share one process and run in parallel).
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pdfcraft-hosted-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A running app and what reaches it from outside: the host page's opens, the browser's `?file=`
/// download and the OS (`window`), and the pickers.
struct Page {
    h: Harness<'static, PdfCraftApp>,
    host: IntakeSender,
    window: IntakeSender,
    files: Arc<ScriptedFiles>,
}

/// A shell with the hosted document open (unless `open` is false), locked when `locked`. The recent
/// list names `pick`, and each picker answers the next of `picks`.
fn page(locked: bool, open: bool, pick: &Path, picks: impl IntoIterator<Item = PathBuf>) -> Page {
    let files = Arc::new(ScriptedFiles::answering(picks.into_iter().map(|path| Picked::Paths(vec![path]))));
    let (intake, window) = FileIntake::new(Wake::none());
    let (host_intake, host) = FileIntake::new(Wake::none());
    if open && locked {
        // The host's own open, as the bridge delivers it.
        host.open_bytes("hosted.pdf".into(), fixture(3).into());
    }
    let (pick, service) = (pick.to_string_lossy().into_owned(), files.clone());
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        support::install_runtime(&cc.egui_ctx);
        let clipboard = craft::platform::clipboard::Clipboard::new(support::RecordingClipboard::default());
        let services = AppServices::new(Wake::none(), clipboard, None, None, intake, FileWatch::new(Wake::none()).inline());
        let mut app = PdfCraftApp::with_host(Arc::new(Host::builder(crate::control::info()).files(service).build()), services);
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        if open && !locked {
            app.open_bytes(&cc.egui_ctx, "hosted.pdf", None, fixture(3)).unwrap();
        }
        app.files_locked = locked;
        app.host_intake = Some(host_intake);
        app.recent.insert(0, RecentFile { name: "picked.pdf".into(), path: pick, pages: 2, size: 0 });
        app
    });
    h.run_steps(3);
    Page { h, host, window, files }
}

impl Page {
    fn app(&mut self) -> &mut PdfCraftApp {
        self.h.state_mut()
    }

    fn execute(&mut self, id: &str) -> bool {
        let ctx = self.h.ctx.clone();
        self.app().execute(&ctx, id)
    }

    /// Another tab, as a view opened from the document or a Combine result is one.
    fn open(&mut self, name: &str, pages: usize) {
        let ctx = self.h.ctx.clone();
        self.app().open_bytes(&ctx, name, None, fixture(pages)).unwrap();
        self.h.run_steps(2);
    }

    fn close(&mut self, index: usize) {
        let ctx = self.h.ctx.clone();
        self.app().request_close_tab(&ctx, index);
    }

    /// Frames enough for a picked file to be read, prepared and opened, had anything asked for one.
    fn frames(&mut self) {
        for _ in 0..12 {
            self.h.step();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Nothing asked for a file or a question, and the hosted document is still the only tab, in front.
    fn still_one_tab(&mut self, after: &str) {
        self.frames();
        assert!(self.files.requests().is_empty(), "{after} asked for a file");
        assert!(!support::dialog_open(&self.h), "{after} opened a dialog");
        let app = self.h.state();
        assert_eq!(app.views.len(), 1, "{after} changed the tabs");
        assert_eq!(app.active, Some(0), "{after} changed the active tab");
        assert_eq!(app.session.get(app.views[0].id).unwrap().name, "hosted.pdf", "{after} replaced the hosted document");
    }

    /// The pages of what was saved to `out`, once it has been.
    fn saved_pages(&mut self, out: &Path) -> usize {
        let files = self.files.clone();
        support::wait_until(&mut self.h, "the saved file", |_| files.read(out).is_ok());
        page_count(files.read(out).unwrap())
    }
}

fn page_count(bytes: Vec<u8>) -> usize {
    pdfcraft_render::PageRenderer::new(Arc::new(bytes), Default::default()).page_count()
}

/// A real two-page file every route a person could take would open.
fn picked_file(name: &str) -> PathBuf {
    let path = scratch(name).join("picked.pdf");
    std::fs::write(&path, fixture(2)).unwrap();
    path
}

fn forget(pick: &Path) {
    let _ = std::fs::remove_dir_all(pick.parent().unwrap());
}

fn shortcut(h: &mut Harness<'static, PdfCraftApp>, key: Key, modifiers: Modifiers) {
    support::input::one_frame(h, [Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
    support::input::one_frame(h, [Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers }]);
}

#[test]
fn locked_commands_refuse_tab_changes() {
    let pick = picked_file("dispatch");
    let creates = COMMANDS.iter().map(|s| s.id).filter(|id| id.starts_with("create."));
    let mut p = page(true, true, &pick, [pick.clone()]);
    for id in ["file.open", "file.open_recent", "file.close", "file.close_all", "app.quit"].into_iter().chain(creates) {
        support::fire_menu(&mut p.h, id);
        p.still_one_tab(&format!("{id} from a menu"));
        let ctx = p.h.ctx.clone();
        p.app().run_command(&ctx, id);
        p.still_one_tab(&format!("{id} from a tool panel"));
        assert!(!p.execute(id), "{id} says it did not run");
        p.still_one_tab(&format!("{id} from automation"));
    }
    let recent = craft::keymap::CommandRef::with_params("file.open_recent", serde_json::json!({ "index": 0 }));
    support::fire_menu(&mut p.h, recent);
    p.still_one_tab("a row of Open Recent");
    for (key, modifiers) in
        [(Key::N, Modifiers::COMMAND), (Key::O, Modifiers::COMMAND), (Key::W, Modifiers::COMMAND), (Key::W, Modifiers::COMMAND | Modifiers::SHIFT)]
    {
        shortcut(&mut p.h, key, modifiers);
        p.still_one_tab(&format!("{modifiers:?}+{key:?}"));
    }
    forget(&pick);
}

#[test]
fn locked_open_routes_do_nothing() {
    let pick = picked_file("dialog");
    let mut p = page(true, true, &pick, [pick.clone()]);
    p.app().open_dialog();
    p.still_one_tab("the Open dialog");
    p.app().open_dialog_in_group(None);
    p.still_one_tab("New tab in group");
    let path = pick.to_string_lossy().into_owned();
    p.app().open_recent(&path);
    p.still_one_tab("the recent list");
    p.app().open_path(&path);
    p.still_one_tab("a file path");
    p.window.open(vec![pick.clone()]);
    p.still_one_tab("the system's open request");
    p.window.quit();
    p.still_one_tab("the system's quit request");
    support::input::drop_files(&mut p.h, [Arc::new(Dropped(pick.clone(), fixture(2))) as egui::DroppedFileHandle]);
    p.still_one_tab("a dropped file");
    // A tool chosen on Home, where no tab is in front, asks for no other file to run on.
    p.app().active = None;
    let ctx = p.h.ctx.clone();
    p.app().run_command(&ctx, "export.text");
    p.frames();
    assert!(p.files.requests().is_empty(), "a tool chosen on Home asked for a file");
    assert_eq!(p.h.state().views.len(), 1, "a tool chosen on Home opened another file");
    forget(&pick);
}

/// Every way to close tabs leaves the host's document open: its own ×, the tab menu's Close others
/// and Close to the right, and a tab group's Close group. The other tabs close.
#[test]
fn locked_host_tab_cannot_be_closed() {
    let pick = picked_file("close");
    let mut p = page(true, true, &pick, []);
    p.close(0);
    p.still_one_tab("closing the host's tab");
    let ctx = p.h.ctx.clone();

    p.open("summary.pdf", 5);
    p.close(1);
    p.still_one_tab("closing a view opened from it");

    p.open("summary.pdf", 5);
    p.app().close_other_tabs(&ctx, 1);
    p.frames();
    assert_eq!(p.h.state().views.len(), 2, "Close others kept the host's tab");
    p.app().close_tabs_to_right(&ctx, 0);
    p.h.state_mut().active = Some(0);
    p.still_one_tab("Close tabs to the right");

    let group = p.app().create_tab_group("Work".into(), pdfcraft_ui_egui::TabGroupColor::Blue);
    p.app().add_tab_to_group(0, group);
    // With unsaved changes too: nothing asks about closing it.
    assert!(p.execute("page.rotate"));
    p.app().close_tab_group(&ctx, group);
    p.still_one_tab("Close group");
    forget(&pick);
}

/// A second tab of the host's document (Duplicate tab) closes; the last one stays.
#[test]
fn locked_duplicate_of_the_host_tab_closes_and_the_last_stays() {
    let pick = picked_file("duplicate");
    let mut p = page(true, true, &pick, []);
    p.app().duplicate_tab(0);
    p.frames();
    assert_eq!(p.h.state().views.len(), 2);
    p.close(0);
    p.still_one_tab("closing one of its two tabs");
    p.close(0);
    p.still_one_tab("closing its last tab");
    forget(&pick);
}

#[test]
fn locked_host_open_still_opens_and_is_what_a_save_stores() {
    let pick = picked_file("host-open");
    let out = PathBuf::from("/hosted/saved.pdf");
    let mut p = page(true, false, &pick, [out.clone()]);
    p.host.open_bytes("hosted.pdf".into(), fixture(3).into());
    p.still_one_tab("the host's open");
    p.execute("file.save");
    assert_eq!(p.saved_pages(&out), 3, "the host's document was saved");
    forget(&pick);
}

/// Only the host's own open makes the host's document. One made another way first (a Combine
/// result, through the same path as `open_bytes`, or a `?file=` startup URL) is never stored at
/// the host, before the host's open arrives or after.
#[test]
fn locked_combine_result_is_not_the_host_document() {
    let pick = picked_file("combine-first");
    let out = PathBuf::from("/hosted/saved.pdf");
    let mut p = page(true, false, &pick, [out.clone()]);
    p.open("Combined.pdf", 5);
    p.window.open_bytes("startup.pdf".into(), fixture(4).into());
    p.frames();
    assert_eq!(p.h.state().views.len(), 2);
    assert!(!p.execute("file.save"), "there is nothing to save yet");
    p.frames();
    assert!(p.files.requests().is_empty(), "nothing is stored before the host's document exists");
    p.host.open_bytes("hosted.pdf".into(), fixture(3).into());
    p.frames();
    assert_eq!(p.h.state().views.len(), 3);
    p.app().active = Some(0);
    p.execute("file.save");
    assert_eq!(p.saved_pages(&out), 3, "the host's document was saved, not the one opened first");
    forget(&pick);
}

/// The host's document behind a password is still the host's once unlocked, after a wrong
/// password, with another document (a Combine result) opened before it.
#[test]
fn locked_host_open_behind_a_password_is_the_host_document() {
    use pdfcraft_engine::{Edit, Protection, Session};
    let mut s = Session::new();
    let id = s.open("encrypted.pdf", None, Arc::new(fixture(1)), None).unwrap();
    s.apply(id, Edit::Protect(Protection { open_password: Some("test-password".into()), ..Default::default() })).unwrap();
    let encrypted = s.save_bytes(id).unwrap().as_ref().clone();

    let pick = picked_file("host-password");
    let out = PathBuf::from("/hosted/saved.pdf");
    let mut p = page(true, false, &pick, [out.clone()]);
    p.open("Combined.pdf", 5);
    p.host.open_bytes("hosted.pdf".into(), encrypted.into());
    support::wait_until(&mut p.h, "the password prompt", |app| app.password_prompt.is_some());
    let ctx = p.h.ctx.clone();
    p.app().submit_password(&ctx, Some("wrong-password".into()));
    support::wait_until(&mut p.h, "the wrong-password reply", |app| app.password_prompt.as_ref().is_some_and(|p| p.error.is_some()));
    p.app().submit_password(&ctx, Some("test-password".into()));
    support::wait_until(&mut p.h, "the unlocked document", |app| app.password_prompt.is_none() && app.views.len() == 2);
    let other = p.h.state().views.iter().position(|v| p.h.state().session.get(v.id).unwrap().name == "Combined.pdf").unwrap();
    p.app().active = Some(other);
    p.execute("file.save");
    let files = p.files.clone();
    support::wait_until(&mut p.h, "the saved file", |_| files.read(&out).is_ok());
    // A native save names the document after the file it wrote: that is the one-page host's.
    let saved = p.h.state().session.docs().iter().find(|d| d.name == "saved.pdf").map(|d| d.info.pages.len());
    assert_eq!(saved, Some(1), "the host's document was saved, not Combined.pdf");
    forget(&pick);
}

/// Another tab can still appear on a hosted page (an attachment, a revision, a comment summary:
/// views of the document). Save stores the host's document whichever tab is in front, or Home, by
/// the host's `execute` and by the keyboard. Tested on the native save path; in the browser the same
/// choice of tab feeds `host_save`.
#[test]
fn locked_save_stores_the_host_tab_whatever_is_in_front() {
    let pick = picked_file("save-host-tab");
    let out = PathBuf::from("/hosted/saved.pdf");
    for front in [Some(0), Some(1), None] {
        for by_key in [false, true] {
            let mut p = page(true, true, &pick, [out.clone()]);
            // Five pages, where the host's document has three.
            p.open("summary.pdf", 5);
            assert_eq!(p.h.state().views.len(), 2);
            p.app().active = front;
            p.h.run_steps(2);
            if by_key {
                shortcut(&mut p.h, Key::S, Modifiers::COMMAND);
            } else {
                assert!(p.execute("file.save"), "the host's save runs while locked");
            }
            assert_eq!(p.saved_pages(&out), 3, "the host's document was saved with {front:?} in front (by key: {by_key})");
        }
    }
    forget(&pick);
}

/// With the host's tab gone, a hosted save stores nothing rather than another tab.
#[test]
fn locked_save_refuses_when_the_host_tab_is_gone() {
    let pick = picked_file("save-host-gone");
    let mut p = page(true, true, &pick, [PathBuf::from("/hosted/saved.pdf")]);
    p.open("summary.pdf", 5);
    p.app().close_tab(0);
    p.frames();
    assert_eq!(p.h.state().views.len(), 1);
    assert!(!p.execute("file.save"));
    p.frames();
    assert!(p.files.requests().is_empty(), "another tab was stored as the host's document");
    forget(&pick);
}

#[test]
fn unlocked_open_create_and_close_still_work() {
    let pick = picked_file("unlocked");
    let mut p = page(false, true, &pick, [pick.clone()]);
    support::fire_menu(&mut p.h, "file.open");
    support::wait_until(&mut p.h, "the picked file", |app| app.views.len() == 2);
    support::fire_menu(&mut p.h, "create.blank");
    support::wait_until(&mut p.h, "a new blank PDF", |app| app.views.len() == 3);
    // The picked file has no changes, so it closes without asking.
    p.close(1);
    support::wait_until(&mut p.h, "the picked tab closed", |app| app.views.len() == 2);
    forget(&pick);
}

/// The tab strip draws no Open button, and Home neither its Open file card nor the recent list.
#[test]
fn locked_chrome_offers_no_other_file() {
    let pick = picked_file("chrome");
    for locked in [false, true] {
        let mut p = page(locked, true, &pick, []);
        p.app().active = None;
        p.h.run_steps(3);
        let shown = |label: &str| p.h.query_all_by(|n| n.label().is_some_and(|l| l.contains(label))).next().is_some();
        assert_eq!(shown("Open…"), !locked, "the tab strip's Open button (locked: {locked})");
        assert_eq!(shown("Open file"), !locked, "Home's Open file card (locked: {locked})");
        assert_eq!(shown("picked.pdf"), !locked, "Home's recent list (locked: {locked})");
    }
    forget(&pick);
}

#[derive(Debug)]
struct Dropped(PathBuf, Vec<u8>);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        Ok(self.1.clone())
    }
}
