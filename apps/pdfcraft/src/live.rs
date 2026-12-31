//! A file opened from a ShareCraft library (`--sharecraft`, the ThineCraft bundle): it has a
//! window and a process of its own, with one locked document that can only be read until a live
//! room is joined. Other PdfCraft windows neither open nor write that file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pdfcraft_engine::{DocId, Edit, Session};
use pdfcraft_ui_egui::PdfCraftApp;
use pdfcraft_ui_egui::file_guard::FileGuard;
use pdfcraft_ui_egui::i18n::t;
use pdfcraft_ui_egui::live::{HeldMark, LiveLink, LiveRefusal, OtherPlace};

use crate::single_instance::{self, Claim, Server};

/// A ShareCraft file to open live: its address and the local copy DriveCraft keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveTarget {
    pub address: String,
    pub path: String,
}

/// The file a `--sharecraft <address> -- <path>` launch opens live: exactly one file. Anything
/// else opens the files as without the option.
pub(crate) fn live_target(address: Option<String>, files: &[String]) -> Option<LiveTarget> {
    match (address, files) {
        (None, _) => None,
        (Some(address), [path]) => Some(LiveTarget { address, path: path.clone() }),
        (Some(_), _) => {
            log::warn!("live: --sharecraft needs exactly one file; the files open on their own");
            None
        }
    }
}

/// The single-instance claim: a live file's own, else the one ordinary launches share.
pub(crate) fn claim_instance(live: Option<&LiveTarget>, files: &[String], may_hand_off: bool, combine: bool, root: Option<&Path>) -> Claim {
    match live {
        Some(target) => single_instance::claim_live(&target.address, Path::new(&target.path), files, root),
        None => single_instance::claim(files, may_hand_off, combine, root),
    }
}

/// What the live file's window keeps beside the app.
pub(crate) struct LiveHost {
    /// Set when the same file was opened again: this window comes to the front.
    asked_forward: Option<Arc<AtomicBool>>,
    /// Gives up the single-instance claims; taken once.
    release_claim: Option<Box<dyn FnOnce()>>,
    profile_root: Option<PathBuf>,
}

impl LiveHost {
    /// Opens the live file as the app's one document, read-only and locked. `instance` is this
    /// process's [`single_instance::claim_live`].
    pub fn open(app: &mut PdfCraftApp, path: &str, two_paged: bool, instance: Option<&Server>, profile_root: Option<&Path>) -> Self {
        // Opened first: a locked window opens nothing.
        crate::startup::open_files(app, &[path.to_string()], two_paged);
        app.lock_live_file(Box::new(ReadOnlyLink));
        // It writes over no live file, its own included: the room keeps that one.
        app.set_file_guards(Some(write_guard(profile_root, Some(PathBuf::from(path)))), None);
        Self {
            asked_forward: instance.map(Server::asked_forward),
            release_claim: instance.map(|server| Box::new(server.releaser()) as Box<dyn FnOnce()>),
            profile_root: profile_root.map(Path::to_path_buf),
        }
    }

    /// Each frame: brings the window forward if the file was opened again, and gives the file up
    /// if it never opened, so that no room will be joined.
    pub fn pump(&mut self, app: &mut PdfCraftApp, ctx: &egui::Context) {
        if self.asked_forward.as_ref().is_some_and(|asked| asked.swap(false, Ordering::SeqCst)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if self.release_claim.is_some() && app.nothing_opened() {
            self.release(app);
        }
    }

    /// Gives up the claims: no launch or window reaches this one as the live file's from now on.
    /// The window stays locked (it showed the room's document and has left the room).
    pub fn give_up_claim(&mut self) {
        if let Some(give_up) = self.release_claim.take() {
            give_up();
        }
    }

    /// For a window that will never join: gives up the claims and makes it an ordinary one.
    pub fn release(&mut self, app: &mut PdfCraftApp) {
        self.give_up_claim();
        app.unlock_live_file();
        guard_live_files(app, self.profile_root.as_deref());
    }
}

/// Refuses writing a path that a live window holds, without disturbing that window. `own` is this
/// window's live file.
fn write_guard(profile_root: Option<&Path>, own: Option<PathBuf>) -> FileGuard {
    let root = profile_root.map(Path::to_path_buf);
    Arc::new(move |path: &Path| {
        if !single_instance::held_live(path, root.as_deref()) {
            return None;
        }
        let is_own = own.as_deref().is_some_and(|own| matches!((own.canonicalize(), path.canonicalize()), (Ok(a), Ok(b)) if a == b));
        let why = if is_own {
            "This document is live in ShareCraft; it saves there."
        } else {
            "This file is open live in another PdfCraft window; it saves there."
        };
        Some(t(why).to_string())
    })
}

/// An ordinary window's guards: it neither writes nor opens a file that is live in another
/// PdfCraft window; asked to open one, it brings that window forward.
pub(crate) fn guard_live_files(app: &mut PdfCraftApp, profile_root: Option<&Path>) {
    let root = profile_root.map(Path::to_path_buf);
    let open: FileGuard = Arc::new(move |path: &Path| {
        single_instance::bring_live_forward(path, root.as_deref()).then(|| t("This file is open live in another PdfCraft window").to_string())
    });
    app.set_file_guards(Some(write_guard(profile_root, None)), Some(open));
}

/// Why a change is refused while the window is read-only.
const READ_ONLY: &str = "You can only view this document.";

/// The app's link while no room is joined: every change is refused.
struct ReadOnlyLink;

impl LiveLink for ReadOnlyLink {
    fn may_edit(&self) -> bool {
        false
    }
    fn submit(&self, _: &mut Session, _: DocId, _: Edit) -> Result<(), LiveRefusal> {
        Err(LiveRefusal::Text(t(READ_ONLY).to_string()))
    }
    fn history(&self, _: &mut Session, _: DocId, _: bool) -> Result<(), LiveRefusal> {
        Err(LiveRefusal::Text(t(READ_ONLY).to_string()))
    }
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn holds(&self) -> Vec<HeldMark> {
        Vec::new()
    }
    fn set_presence(&self, _: Option<String>) {}
}

#[cfg(test)]
mod tests;
