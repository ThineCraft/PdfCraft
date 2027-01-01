//! A file opened from a ShareCraft library (`--sharecraft`, the ThineCraft bundle): it has a
//! window and a process of its own, with one locked document that can only be read until a live
//! room is joined. Other PdfCraft windows neither open nor write that file.
//!
//! The window asks DriveCraft's pipe ([`pipe`]) for a room pass, joins the file's room over the
//! room's socket ([`socket`], [`transfer`], [`media`]) with the seat the browser editor runs
//! ([`room`]), and says how the file is edited in a strip at the bottom ([`strip`]). A window
//! that does not join, for whatever reason, gives up its claims on the file and is an ordinary
//! window on the local copy. Only a window that holds both claims (the file's ShareCraft address
//! and its local copy) joins: one without them could not keep other windows off the file.

pub(crate) mod media;
pub(crate) mod notes;
pub(crate) mod pipe;
mod room;
pub(crate) mod socket;
pub(crate) mod strip;
pub(crate) mod transfer;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use live_seat::CrashNotes;
use pdfcraft_engine::{DocId, Edit, Session};
use pdfcraft_ui_egui::PdfCraftApp;
use pdfcraft_ui_egui::file_guard::FileGuard;
use pdfcraft_ui_egui::i18n::t;
use pdfcraft_ui_egui::live::{HeldMark, LiveLink, LiveRefusal, LiveSave, NO_LONGER_LIVE, OtherPlace};

use self::pipe::{Address, PassSource};
pub(crate) use self::room::Connection;
use self::room::{JOIN_LIMIT_MS, Mode, Room};
use self::strip::{LiveState, StripView, Why};
use crate::single_instance::{self, Claim, Server};

// A room compares engine builds: refuse to build a bundle that could not name its own (ruling P5).
const _: () = assert!(
    !matches!(pdfcraft_live::ENGINE_ID.as_bytes(), b"unknown"),
    "the ThineCraft desktop build needs an engine id: set PDFCRAFT_BUILD_SHA or build from a git checkout"
);

/// How long DriveCraft may take to open its pipe.
const PIPE_WAIT: Duration = Duration::from_secs(10);

/// The process clock for the connection's waits and deadlines, read in one place.
fn now() -> Instant {
    Instant::now()
}

/// A ShareCraft file to open live: its address and the local copy DriveCraft keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveTarget {
    pub address: Address,
    pub path: String,
}

/// The file a `--sharecraft <address> -- <path>` launch opens live: exactly one file and an
/// address that names a ShareCraft file. Anything else opens the files as without the option.
pub(crate) fn live_target(address: Option<String>, files: &[String]) -> Option<LiveTarget> {
    match (address, files) {
        (None, _) => None,
        (Some(text), [path]) => {
            let address = Address::parse(&text);
            if address.is_none() {
                log::warn!("live: --sharecraft names no ShareCraft address; the file opens on its own");
            }
            address.map(|address| LiveTarget { address, path: path.clone() })
        }
        (Some(_), _) => {
            log::warn!("live: --sharecraft needs exactly one file; the files open on their own");
            None
        }
    }
}

/// The single-instance claim: a live file's own, else the one ordinary launches share.
pub(crate) fn claim_instance(live: Option<&LiveTarget>, files: &[String], may_hand_off: bool, combine: bool, root: Option<&Path>) -> Claim {
    match live {
        Some(target) => single_instance::claim_live(&target.address.text(), Path::new(&target.path), files, root),
        None => single_instance::claim(files, may_hand_off, combine, root),
    }
}

/// No data folder: a crash is not remembered.
struct NoNotes;

impl CrashNotes for NoNotes {
    fn read(&self, _: &str) -> Option<String> {
        None
    }
    fn write(&self, _: &str, _: &str) {}
    fn remove(&self, _: &str) {}
}

impl Connection {
    /// The real one: DriveCraft's pipe (started when it is not running), the room's WebSocket,
    /// HTTPS transfers, and crash notes in `data` when there is a data folder.
    fn drivecraft(data: Option<PathBuf>) -> Self {
        let notes: Arc<dyn CrashNotes> = match data {
            Some(dir) => Arc::new(notes::FileNotes::in_data_folder(dir)),
            None => Arc::new(NoNotes),
        };
        Self {
            connect: Box::new(|| {
                let answer_by = now() + Duration::from_millis(JOIN_LIMIT_MS);
                pipe::connect_drivecraft(PIPE_WAIT, answer_by).map(|client| Box::new(client) as Box<dyn PassSource>)
            }),
            dial: Box::new(socket::dial),
            transfer: Arc::new(transfer::Https::new()),
            notes,
        }
    }
}

/// What the live file's window keeps beside the app.
pub(crate) struct LiveHost {
    /// Set when the same file was opened again: this window comes to the front.
    asked_forward: Option<Arc<AtomicBool>>,
    /// Gives up the single-instance claims; taken once.
    release_claim: Option<Box<dyn FnOnce()>>,
    profile_root: Option<PathBuf>,
    /// The room, once the window set out to join it.
    room: Option<Room>,
    /// Why the window did not set out to join, when it did not.
    not_joining: Option<LiveState>,
    /// The window was made ordinary, or read-only for good: the room's end is settled.
    settled: bool,
    /// When the window opened: the clock [`Room::pump`] is given counts from it.
    began: Instant,
    /// The room this window was in is over (its write guard says so).
    ended: Arc<AtomicBool>,
    /// The clock in tests: milliseconds since the window opened.
    #[cfg(test)]
    clock: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl LiveHost {
    /// Opens the live file read-only and locked, and joins its room through DriveCraft. `instance`
    /// is this process's [`single_instance::claim_live`]; `data` the folder for crash notes.
    pub fn open(
        app: &mut PdfCraftApp,
        target: &LiveTarget,
        two_paged: bool,
        instance: Option<&Server>,
        profile_root: Option<&Path>,
        ctx: &egui::Context,
        data: Option<PathBuf>,
    ) -> Self {
        let mut host = Self::locked(app, &target.path, two_paged, instance, profile_root);
        host.join(app, target, instance, ctx, Connection::drivecraft(data));
        host
    }

    /// Opens the live file as the app's one document, read-only and locked, and joins nothing.
    pub fn locked(app: &mut PdfCraftApp, path: &str, two_paged: bool, instance: Option<&Server>, profile_root: Option<&Path>) -> Self {
        // Opened first: a locked window opens nothing.
        crate::startup::open_files(app, &[path.to_string()], two_paged);
        app.lock_live_file(Box::<ReadOnlyLink>::default());
        // It writes over no live file, its own included: the room keeps that one.
        let ended = Arc::new(AtomicBool::new(false));
        let own = Own { path: PathBuf::from(path), ended: Arc::clone(&ended) };
        app.set_file_guards(Some(write_guard(profile_root, Some(own))), None);
        Self {
            asked_forward: instance.map(Server::asked_forward),
            release_claim: instance.map(|server| Box::new(server.releaser()) as Box<dyn FnOnce()>),
            profile_root: profile_root.map(Path::to_path_buf),
            room: None,
            not_joining: None,
            settled: false,
            began: now(),
            ended,
            #[cfg(test)]
            clock: None,
        }
    }

    /// Sets out to join the room of `target`. A window that does not hold both of the file's
    /// claims does not: another window may then have the file, and a live window must be its only
    /// writer. It says why in the strip and is an ordinary window.
    pub fn join(&mut self, app: &mut PdfCraftApp, target: &LiveTarget, instance: Option<&Server>, ctx: &egui::Context, connection: Connection) {
        if !instance.is_some_and(Server::holds_live_file) {
            log::warn!("live: this window does not hold the file's claims; it does not join");
            self.not_joining = Some(LiveState::NotLive(Why::Other));
            self.release(app);
            return;
        }
        // The room's document is judged with this person's trust store, as their own windows judge it.
        self.room = Some(Room::start(target.address.clone(), ctx, connection, app.session.signature_setup()));
    }

    /// The window's clock, in milliseconds since it opened.
    fn clock_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock.load(Ordering::SeqCst);
        }
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The clock tests move by hand.
    #[cfg(test)]
    pub fn test_clock(&mut self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(self.clock.get_or_insert_with(Arc::default))
    }

    /// How the file is edited now.
    pub fn state(&self) -> LiveState {
        match (&self.room, self.not_joining) {
            (_, Some(state)) => state,
            (Some(room), None) => room.state(),
            (None, None) => LiveState::Joining,
        }
    }

    /// What the strip shows.
    pub fn strip_view(&self) -> StripView {
        let state = self.state();
        let live = matches!(state, LiveState::Live { .. });
        let ended = self.room.as_ref().is_some_and(|room| room.was_joined() && matches!(room.mode(), Mode::Ending(_) | Mode::Ended(_)));
        StripView {
            text: if ended { strip::ENDED } else { state.text() },
            people: if live { self.room.as_ref().map(|room| strip::initials(room.people())).unwrap_or_default() } else { Vec::new() },
            saved: live && self.room.as_ref().is_some_and(Room::saved_shown),
            retry: state == LiveState::Retrying,
        }
    }

    /// Draws the strip at the bottom of the window; its Retry connects now.
    pub fn show_strip(&self, ui: &mut egui::Ui) {
        if strip::show(ui, &self.strip_view())
            && let Some(room) = &self.room
        {
            room.retry();
        }
    }

    /// Each frame, before the app runs: brings the window forward if the file was opened again,
    /// carries the room's events, and settles the window once the room is over. A file that never
    /// opened is given up, and no room joined.
    pub fn pump(&mut self, app: &mut PdfCraftApp, ctx: &egui::Context) {
        if self.asked_forward.as_ref().is_some_and(|asked| asked.swap(false, Ordering::SeqCst)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if !self.settled && app.nothing_opened() {
            if let Some(room) = &mut self.room {
                room.end(LiveState::NotLive(Why::Other));
            }
            self.release(app);
        }
        let now = self.clock_ms();
        let Some(room) = &mut self.room else { return };
        // The join is timed from the open document: a person typing a protected copy's password
        // is not told ShareCraft could not be reached.
        if app.views.is_empty() {
            room.wait_for_document();
        }
        room.pump(now);
        if room.mode() == Mode::Joined && app.live_save.is_none() {
            // In the room: Save goes there, and the window's own file is never written.
            app.live_save = Some(LiveSave::Room(room.saver()));
        }
        if self.settled || matches!(room.mode(), Mode::Joining | Mode::Joined) {
            return;
        }
        if room.was_joined() {
            // The room's document, as the room left it, stays shown and read-only for good:
            // DriveCraft may fetch a newer file under it, which a save would overwrite. What the
            // room never confirmed is only here now: closing asks, and Save As keeps a copy.
            self.ended.store(true, Ordering::SeqCst);
            // Once the close question's Save kept the work in a copy, it stays kept.
            if !matches!(app.live_save, Some(LiveSave::Kept)) {
                app.live_save = Some(LiveSave::Ended);
            }
            if let Some(finished) = room.take_finished() {
                app.session = finished;
            }
            app.live = Some(Box::new(ReadOnlyLink { lost: room.lost_work() }));
            if matches!(room.mode(), Mode::Ended(_)) {
                // The next live open of the file starts a fresh window.
                self.settled = true;
                self.give_up_claim();
            }
        } else if matches!(room.mode(), Mode::Ended(_)) {
            // Never joined, and DriveCraft's pipe is closed: an ordinary window on the local copy.
            self.release(app);
        }
    }

    /// Runs one call into the app, with the room's document lent to it while the window is in the
    /// room.
    pub fn during<T>(&self, app: &mut PdfCraftApp, call: impl FnOnce(&mut PdfCraftApp) -> T) -> T {
        match &self.room {
            Some(room) => room.during(app, call),
            None => call(app),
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
        self.settled = true;
        self.give_up_claim();
        app.unlock_live_file();
        guard_live_files(app, self.profile_root.as_deref());
    }

    /// The window is closing: it leaves the room, releases DriveCraft's hold and its claims.
    pub fn leave(&mut self) {
        if let Some(room) = &mut self.room {
            room.leave();
        }
        self.give_up_claim();
    }
}

/// The live file's own window: its file, and whether the room it was in is over.
struct Own {
    path: PathBuf,
    ended: Arc<AtomicBool>,
}

/// Refuses writing a path that a live window holds, without disturbing that window. `own` is this
/// window's live file, which it never writes: the room keeps it, and once the room is over
/// DriveCraft may fetch a newer file under it, even after the window gave up its claims.
fn write_guard(profile_root: Option<&Path>, own: Option<Own>) -> FileGuard {
    let root = profile_root.map(Path::to_path_buf);
    Arc::new(move |path: &Path| {
        if let Some(own) = &own
            && same_file(&own.path, path)
        {
            let why = if own.ended.load(Ordering::SeqCst) { NO_LONGER_LIVE } else { "This document is live in ShareCraft; it saves there." };
            return Some(t(why).to_string());
        }
        single_instance::held_live(path, root.as_deref()).then(|| t("This file is open live in another PdfCraft window; it saves there.").to_string())
    })
}

/// Whether `a` and `b` name one file, however spelled. A file not there is named by its folder and
/// name.
fn same_file(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| {
        path.canonicalize().ok().or_else(|| {
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            Some(folder.canonicalize().ok()?.join(path.file_name()?))
        })
    };
    match (resolve(a), resolve(b)) {
        (Some(a), Some(b)) if cfg!(windows) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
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

/// The app's link while the window is not in the room: every change is refused.
#[derive(Default)]
struct ReadOnlyLink {
    /// The room ended before it confirmed a change of this person's: only this window holds it.
    lost: bool,
}

impl LiveLink for ReadOnlyLink {
    fn may_edit(&self) -> bool {
        false
    }
    fn unsaved(&self) -> bool {
        self.lost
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
#[cfg(test)]
mod transport_tests;
