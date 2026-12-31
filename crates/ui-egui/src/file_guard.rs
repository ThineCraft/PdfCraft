//! What the host keeps this window from opening or writing, and the window of one live file.
//!
//! A file that is live in a room is that room's alone. The host of the other windows gives them
//! [`FileGuard`]s ([`PdfCraftApp::set_file_guards`]): the write guard is asked before anything is
//! written to a named path (Save, Save As, exports, print to PDF, signing, renaming), the open
//! guard before a file is opened. The host of the live file's own window locks it
//! ([`PdfCraftApp::lock_live_file`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use craft::host::{FileError, Files, Host, PickId, PickRequest, Picked, WriteIntent};

use crate::live::LiveLink;
use crate::{DocView, PdfCraftApp};

/// Why the file at a path may not be opened or written by this window, in words for the person,
/// or `None` when it may.
pub type FileGuard = Arc<dyn Fn(&Path) -> Option<String> + Send + Sync>;

/// The write guard, shared with the file service, which writes from background jobs too.
#[derive(Clone, Default)]
pub(crate) struct WriteGuard(Arc<RwLock<Option<FileGuard>>>);

impl WriteGuard {
    fn set(&self, guard: Option<FileGuard>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = guard;
    }

    fn refusal(&self, path: &Path) -> Option<String> {
        let guard = self.0.read().unwrap_or_else(PoisonError::into_inner).clone();
        guard.and_then(|guard| guard(path))
    }
}

/// `host`'s file service, asking `guard` before each write.
struct GuardedFiles {
    host: Arc<Host>,
    guard: WriteGuard,
}

impl Files for GuardedFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        self.host.files().pick(request)
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        self.host.files().take_answer(id)
    }

    fn forget(&self, id: PickId) {
        self.host.files().forget(id)
    }

    fn pick_pending(&self) -> bool {
        self.host.files().pick_pending()
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        self.host.files().read(path)
    }

    fn write(&self, path: &Path, bytes: &[u8], intent: WriteIntent) -> Result<bool, FileError> {
        match self.guard.refusal(path) {
            Some(why) => Err(FileError::Other(why)),
            None => self.host.files().write(path, bytes, intent),
        }
    }

    fn exists(&self, path: &Path) -> bool {
        self.host.files().exists(path)
    }

    fn last_folder(&self, purpose: &str) -> Option<PathBuf> {
        self.host.files().last_folder(purpose)
    }

    // Only the browser writes through here; on the desktop every save is `write`.
    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        self.host.files().save(request, bytes)
    }

    fn can_pick(&self) -> bool {
        self.host.files().can_pick()
    }

    fn browser_saves(&self) -> bool {
        self.host.files().browser_saves()
    }

    fn answer_next(&self, picked: Picked) -> Result<(), FileError> {
        self.host.files().answer_next(picked)
    }
}

/// `host` with its writes behind `guard`.
pub(crate) fn guarded(host: Arc<Host>, guard: WriteGuard) -> Arc<Host> {
    let files = GuardedFiles { host: host.clone(), guard };
    Arc::new(host.with_files(Arc::new(files)))
}

impl PdfCraftApp {
    /// Ask `write` before anything is written to a named path, and `open` before a file is
    /// opened; `None` asks nothing.
    pub fn set_file_guards(&mut self, write: Option<FileGuard>, open: Option<FileGuard>) {
        self.write_guard.set(write);
        self.open_guard = open;
    }

    /// Why `path` may not be written, for the writers that don't go through the file service.
    pub(crate) fn write_refusal(&self, path: &Path) -> Option<String> {
        self.write_guard.refusal(path)
    }

    /// Why `path` may not be opened.
    pub(crate) fn open_refusal(&self, path: &Path) -> Option<String> {
        self.open_guard.as_ref().and_then(|guard| guard(path))
    }

    /// Why no tab may be added: a live file's window holds its one document and nothing beside
    /// it. A tab of its own could not be saved, and would close unasked.
    pub(crate) fn second_tab_refusal(&self) -> Option<String> {
        (self.live_window && !self.views.is_empty()).then(|| tl!("This window holds only the live document.").to_string())
    }

    /// Add `view` as the tab at `at`: the one gate every new tab goes through. A document opened
    /// for a refused tab is closed again.
    pub(crate) fn add_view(&mut self, at: usize, view: DocView) -> Result<(), String> {
        if let Some(why) = self.second_tab_refusal() {
            if !self.views.iter().any(|v| v.id == view.id) {
                self.session.close(view.id);
            }
            return Err(why);
        }
        self.views.insert(at.min(self.views.len()), view);
        Ok(())
    }

    /// Make this the window of one live file, which is open or opening: it opens and closes no
    /// other document, offers and keeps no recovery copies, leaves the last session's list as it
    /// was, and its documents take changes only through `link`.
    pub fn lock_live_file(&mut self, link: Box<dyn LiveLink>) {
        self.files_locked = true;
        self.live_window = true;
        self.live = Some(link);
        // Nothing to save until the room's document is shown (`live_save`, `host_doc`).
        self.live_save = None;
        self.host_doc = None;
    }

    /// Make a window [`Self::lock_live_file`] locked an ordinary one again.
    pub fn unlock_live_file(&mut self) {
        self.files_locked = false;
        self.live_window = false;
        self.live = None;
        self.live_save = None;
        self.host_doc = None;
        for view in &self.views {
            self.session.set_live_only(view.id, false);
        }
    }

    /// Whether no document is open and none is on its way: nothing being read, no password asked.
    pub fn nothing_opened(&self) -> bool {
        self.views.is_empty() && !self.open_under_way() && self.password_prompt.is_none()
    }
}

#[cfg(test)]
mod tests;
