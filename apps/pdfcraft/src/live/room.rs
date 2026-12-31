//! The live window's room: the seat ([`live_seat::LiveCore`] with PdfCraft's
//! [`PdfSeatAdapter`]) on the UI thread, and the room's thread ([`super::socket`]) beside it.
//! [`Room::pump`] carries the thread's events to the seat and the seat's messages to the thread,
//! as the browser page carries them over `postMessage` (`apps/pdfcraft-web/src/live.rs`).
//!
//! Joined, the room's session is lent to the app for each call into it ([`Room::during`]), as the
//! browser editor lends it; the app shows the room's document alone. Save goes to the room, which
//! stores the document on its own ([`Room::saver`]); the window's own file is never written while
//! it is live (D591). "Saved to ShareCraft" shows once a stored version holds every change of this
//! person's, as in WordCraft and GridCraft (D593).
//!
//! Nothing here logs a name, a frame, a payload or file bytes.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use live_seat::{CrashNotes, LiveCore, LiveEditorMsg, LivePageMsg, LiveSeat, PagePerson, Refused, SeatAdapter as _, SeatError};
use pdfcraft_engine::{DocId, Edit, Session};
use pdfcraft_live::editor::HeldKind;
use pdfcraft_live::seat::{
    MEDIA_TYPE, PdfSeatAdapter, media_fetched, media_stored, media_to_fetch, submit_edit, submit_recalculation, submit_undo, submit_upkeep,
    take_media_puts,
};
use pdfcraft_ui_egui::PdfCraftApp;
use pdfcraft_ui_egui::live::{HeldMark, HeldWhat, LiveLink, LiveRefusal, OtherPlace};
use serde_json::Value as Json;

use super::pipe::{Address, PassError, PassSource, PipeError, RoomPass};
use super::socket::{self, Command, ConnectPipe, Dial, Event, Worker};
use super::strip::{LiveState, Why};
use super::transfer::{CheckpointJob, HashJob, Transfer};

type Seat = LiveSeat<PdfSeatAdapter>;
/// What sends work that falls due without a screen action.
type Due = fn(&mut Seat, u64) -> Result<Option<Vec<LiveEditorMsg>>, Refused>;

/// How long joining may take before the window gives up and unlocks.
pub const JOIN_LIMIT_MS: u64 = 15_000;
/// How long a closing window waits for the room's thread to leave.
const LEAVE_WAIT: Duration = Duration::from_secs(2);
/// How soon to look again while the pipe is busy and has to be closed.
const CLOSING_WAIT: Duration = Duration::from_millis(50);
/// The text of the editor's refusal for a command not available while editing together.
const NOT_AVAILABLE_TEXT: &str = "not available while editing together";

/// What the room needs besides the address: DriveCraft's pipe, the socket, the HTTP calls and the
/// crash notes. Stand-ins in tests.
pub struct Connection {
    pub connect: ConnectPipe,
    pub dial: Dial,
    pub transfer: Arc<dyn Transfer>,
    pub notes: Arc<dyn CrashNotes>,
}

/// Where the join stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Joining,
    Joined,
    /// Over, for this reason: the pipe is being closed, and the window stays as it is until it is.
    Ending(LiveState),
    /// Over, and DriveCraft's hold released.
    Ended(LiveState),
}

/// The room thread's pass source, shared with the window so that the window can close it (which
/// releases DriveCraft's hold) without waiting for the thread. As WordCraft's.
#[derive(Clone, Default)]
struct PipeHold(Arc<Mutex<Held>>);

#[derive(Default)]
enum Held {
    #[default]
    Waiting,
    Open(Box<dyn PassSource>),
    Closed,
}

impl PipeHold {
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `connect`, with what it opens kept here. A pipe that opens after [`Self::close`] is closed
    /// at once.
    fn around(&self, connect: ConnectPipe) -> ConnectPipe {
        let hold = self.clone();
        Box::new(move || {
            let pipe = connect()?;
            let mut held = hold.lock();
            if matches!(*held, Held::Closed) {
                return Err(PipeError::Unavailable);
            }
            *held = Held::Open(pipe);
            drop(held);
            Ok(Box::new(Lease(hold)) as Box<dyn PassSource>)
        })
    }

    /// Closes the pipe. False while the thread is asking for a pass on it: try again.
    fn close(&self) -> bool {
        let mut held = match self.0.try_lock() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        *held = Held::Closed;
        true
    }
}

/// The thread's handle on [`PipeHold`].
struct Lease(PipeHold);

impl PassSource for Lease {
    fn room_pass(&mut self, address: &Address) -> Result<RoomPass, PassError> {
        match &mut *self.0.lock() {
            Held::Open(pipe) => pipe.room_pass(address),
            Held::Waiting | Held::Closed => Err(PassError::Pipe),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        *self.0.lock() = Held::Closed;
    }
}

/// What the room and the app's link share.
struct Shared {
    core: LiveCore<PdfSeatAdapter>,
    commands: Sender<Command>,
    /// The clock [`Room::pump`] was last given.
    now_ms: Cell<u64>,
    /// Set by a notice after which the room is over.
    over: Cell<Option<LiveState>>,
    /// Counts the bases loaded, so the screen knows the shown document was replaced.
    bases: Cell<u64>,
    /// The socket is, as far as the window knows, in the room.
    connected: Cell<bool>,
    /// An entry was sent since the last pump.
    entry_sent: Cell<bool>,
    /// The person pressed Save, and no stored version holds their changes yet.
    save_asked: Cell<bool>,
    /// "Saved to ShareCraft" shows.
    saved_shown: Cell<bool>,
    /// Pictures given to the room to keep and not answered for: their entries wait for them.
    uploading: RefCell<BTreeSet<String>>,
    ctx: egui::Context,
}

impl Shared {
    fn seat(&self) -> &RefCell<Seat> {
        self.core.seat()
    }

    fn send(&self, command: Command) {
        // The thread may have stopped already; then there is nothing to tell it.
        let _ = self.commands.send(command);
    }

    fn post_all(&self, out: &[LiveEditorMsg]) {
        for message in out {
            match message {
                LiveEditorMsg::Send(frame) => {
                    // Only the frame's type is read, from its start, as the page reads it.
                    if frame.starts_with(r#"{"type":"entry""#) {
                        self.entry_sent.set(true);
                    }
                    self.send(Command::Send(frame.clone()));
                }
                LiveEditorMsg::Reset { kind } => self.send(Command::Reset(kind)),
                LiveEditorMsg::Load { revision, at } => self.send(Command::Load { revision: revision.clone(), at: *at }),
                LiveEditorMsg::Checkpoint { ticket, at, base, bytes, session_data, .. } => self.send(Command::Checkpoint(CheckpointJob {
                    ticket: ticket.clone(),
                    at: *at,
                    base: base.clone(),
                    bytes: bytes.clone(),
                    session_data: session_data.clone(),
                })),
                LiveEditorMsg::Hash { ticket, at, sha256, session_sha256 } => self.send(Command::Hash(HashJob {
                    ticket: ticket.clone(),
                    at: *at,
                    sha256: sha256.clone(),
                    session_sha256: session_sha256.clone(),
                })),
                LiveEditorMsg::Notice(notice) => {
                    if let Some(state) = ends_the_room(notice) {
                        log::info!("live: the editor left the room");
                        self.over.set(Some(state));
                        self.ctx.request_repaint();
                    }
                }
                // The strip reads the seat itself.
                LiveEditorMsg::State { .. } => {}
            }
        }
    }

    /// Sends what is due without a screen action: what the form calculated, when the seat asked
    /// this person to, and the release of holds after a quiet while.
    fn send_due(&self, now: u64, due: Due) {
        let Ok(mut seat) = self.seat().try_borrow_mut() else { return };
        let out = match due(&mut seat, now) {
            Ok(Some(out)) => out,
            Ok(None) => return,
            Err(refused) => refused.out,
        };
        drop(seat);
        self.post_all(&out);
    }

    /// Gives the room this person's live media to keep, and asks for what others added (D520).
    fn send_media(&self, now: u64) {
        let (puts, fetches) = {
            let Ok(mut seat) = self.seat().try_borrow_mut() else { return };
            (take_media_puts(&mut seat), media_to_fetch(&mut seat, now))
        };
        for put in puts {
            self.uploading.borrow_mut().insert(hex(&put.sha256));
            self.send(Command::MediaPut { sha256: hex(&put.sha256), mime: MEDIA_TYPE.to_string(), bytes: Arc::new(put.bytes) });
        }
        for hash in fetches {
            self.send(Command::MediaGet { sha256: hex(&hash) });
        }
    }

    /// Whether leaving now would lose a change of this person's: changes the room has not
    /// confirmed go out with the leave, except while offline, or behind a picture the room does
    /// not keep yet.
    fn would_lose(&self, seat: &Seat) -> bool {
        let uploading = !self.uploading.borrow().is_empty();
        uploading || (seat.waiting() > 0 && (!self.connected.get() || seat.offline()))
    }

    /// The person's Save: the room stores the document on its own. False when a change cannot
    /// reach it now.
    fn save(&self) -> bool {
        self.save_asked.set(true);
        self.saved_shown.set(false);
        self.ctx.request_repaint();
        self.seat().try_borrow().is_ok_and(|seat| !self.would_lose(&seat))
    }
}

/// Whether a stored version of the file holds this window's changes. Once the room has confirmed
/// all of them they lie at or before the log's head at that moment, so a stored version through
/// that position holds them, whether it is reported before or after the confirmation reaches this
/// window. As WordCraft's and GridCraft's (D593).
#[derive(Debug, Default)]
struct Unsaved {
    unsaved: bool,
    /// The position a stored version must reach, once every change was confirmed.
    need: Option<u64>,
    head: u64,
    /// The furthest position the room reported stored.
    stored: Option<u64>,
}

impl Unsaved {
    fn sent(&mut self) {
        self.unsaved = true;
        self.need = None;
    }

    fn head(&mut self, seq: u64) {
        self.head = self.head.max(seq);
    }

    /// The room confirmed every change this window sent.
    fn confirmed(&mut self) {
        if self.unsaved && self.need.is_none() {
            self.need = Some(self.head);
            self.settle();
        }
    }

    fn saved(&mut self, through: u64) {
        self.stored = Some(self.stored.map_or(through, |stored| stored.max(through)));
        self.settle();
    }

    fn settle(&mut self) {
        if let (Some(need), Some(stored)) = (self.need, self.stored)
            && stored >= need
        {
            self.unsaved = false;
            self.need = None;
        }
    }
}

/// What the window shows after a notice that ends the room; `None` for any other notice.
fn ends_the_room(notice: &Json) -> Option<LiveState> {
    match notice.get("kind").and_then(Json::as_str)? {
        "engine_mismatch" | "incompatible" | "build_refused" => Some(LiveState::WrongVersion),
        "cannot_open" => Some(LiveState::NotLive(Why::Other)),
        _ => None,
    }
}

/// The milliseconds since 1970, which number this person's actions apart from those of an
/// earlier run (as the browser's wall clock does).
fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// The live window's room.
pub struct Room {
    shared: Rc<Shared>,
    events: Receiver<Event>,
    pipe: PipeHold,
    mode: Mode,
    /// The clock at the first pump: joining is timed from it.
    since_ms: Option<u64>,
    /// Whether a stored version holds this window's changes.
    unsaved: Unsaved,
    /// The room ended before a change of this person's could reach it.
    lost_work: bool,
    /// The window showed the room's document.
    was_joined: bool,
    /// The thread has released DriveCraft's hold and stopped.
    released: bool,
    /// The window has left for good.
    left: bool,
    /// The people in the room, as it last named them.
    people: Vec<PagePerson>,
}

impl Room {
    /// Starts joining the room at `address`.
    pub fn start(address: Address, ctx: &egui::Context, connection: Connection) -> Self {
        let Connection { connect, dial, transfer, notes } = connection;
        let pipe = PipeHold::default();
        let repaint = ctx.clone();
        let wake = Arc::new(move || repaint.request_repaint());
        let (worker, failed) = match socket::spawn(address, pipe.around(connect), dial, transfer, wake) {
            Ok(worker) => (worker, false),
            Err(error) => {
                log::warn!("live: no thread for the room ({})", error.kind());
                let (commands, _) = std::sync::mpsc::channel();
                let (_, events) = std::sync::mpsc::channel();
                (Worker { commands, events }, true)
            }
        };
        let seat = LiveSeat::new(PdfSeatAdapter::new(""), notes);
        let shared = Rc::new(Shared {
            core: LiveCore::new(seat),
            commands: worker.commands,
            now_ms: Cell::new(0),
            over: Cell::new(failed.then_some(LiveState::NotLive(Why::Other))),
            bases: Cell::new(0),
            connected: Cell::new(false),
            entry_sent: Cell::new(false),
            save_asked: Cell::new(false),
            saved_shown: Cell::new(false),
            uploading: RefCell::default(),
            ctx: ctx.clone(),
        });
        Self {
            shared,
            events: worker.events,
            pipe,
            mode: Mode::Joining,
            since_ms: None,
            unsaved: Unsaved::default(),
            lost_work: false,
            was_joined: false,
            released: failed,
            left: false,
            people: Vec::new(),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The people in the room, as it last named them.
    pub fn people(&self) -> &[PagePerson] {
        &self.people
    }

    /// Whether the window showed the room's document at some point.
    pub fn was_joined(&self) -> bool {
        self.was_joined
    }

    /// How the file is edited now.
    pub fn state(&self) -> LiveState {
        match self.mode {
            Mode::Joining => LiveState::Joining,
            Mode::Joined if !self.shared.connected.get() => LiveState::Retrying,
            Mode::Joined => LiveState::Live { view_only: self.shared.seat().try_borrow().is_ok_and(|seat| !seat.may_edit()) },
            Mode::Ending(state) | Mode::Ended(state) => state,
        }
    }

    /// The strip's Retry: connect now rather than after the wait.
    pub fn retry(&self) {
        self.shared.send(Command::Retry);
    }

    /// The app's Save while the window is in the room ([`pdfcraft_ui_egui::live::LiveSave::Room`]).
    pub fn saver(&self) -> Box<dyn Fn() -> bool> {
        let shared = Rc::clone(&self.shared);
        Box::new(move || shared.save())
    }

    /// Whether "Saved to ShareCraft" shows: after a Save, a stored version holds every change of
    /// this person's.
    pub fn saved_shown(&self) -> bool {
        self.shared.saved_shown.get()
    }

    /// Whether the room ended before a change of this person's could reach it.
    pub fn lost_work(&self) -> bool {
        self.lost_work
    }

    /// Takes note of an entry sent: no stored version holds it yet.
    fn note_sent(&mut self) {
        if self.shared.entry_sent.take() {
            self.unsaved.sent();
            self.shared.saved_shown.set(false);
        }
    }

    /// Shows a Save done once a stored version holds everything of this window's.
    fn follow_save(&mut self) {
        if self.mode != Mode::Joined || !self.shared.connected.get() {
            return;
        }
        let Ok(waiting) = self.shared.seat().try_borrow().map(|seat| seat.waiting() > 0) else { return };
        if waiting {
            return;
        }
        self.unsaved.confirmed();
        if !self.unsaved.unsaved && self.shared.save_asked.take() {
            self.shared.saved_shown.set(true);
            self.shared.ctx.request_repaint();
        }
    }

    /// Once per frame, before the app runs, minimised or not: the room's events go to the seat
    /// and the seat's messages to the room.
    pub fn pump(&mut self, now_ms: u64) {
        self.shared.now_ms.set(now_ms);
        let since = *self.since_ms.get_or_insert(now_ms);
        // Sent by the app's own changes, before anything the room says about them.
        self.note_sent();
        loop {
            match self.events.try_recv() {
                Ok(event) => self.event(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // A thread that ended without releasing has died; its pipe goes with it.
                    if !self.released {
                        self.released = true;
                        self.end(LiveState::NotLive(Why::Other));
                    }
                    break;
                }
            }
        }
        let out = self.shared.core.drain(now_ms);
        self.shared.post_all(&out);
        if let Some(state) = self.shared.over.take() {
            self.end(state);
        }
        match self.mode {
            Mode::Joining => {
                // Joined once the room's document is loaded and up to date.
                if self.shared.seat().try_borrow().is_ok_and(|seat| seat.is_active() && !seat.offline()) {
                    self.mode = Mode::Joined;
                    self.was_joined = true;
                    self.shared.connected.set(true);
                    self.shared.send(Command::Live);
                    log::info!("live: joined");
                } else if now_ms.saturating_sub(since) >= JOIN_LIMIT_MS {
                    log::info!("live: not joined in time; not live");
                    self.end(LiveState::NotLive(Why::Unreachable));
                }
            }
            Mode::Joined => {
                let back = self.shared.seat().try_borrow().is_ok_and(|seat| seat.is_active() && !seat.offline());
                if back && !self.shared.connected.get() {
                    self.shared.connected.set(true);
                    self.shared.send(Command::Live);
                }
            }
            Mode::Ending(_) | Mode::Ended(_) => {}
        }
        self.note_sent();
        self.follow_save();
        if let Mode::Ending(state) = self.mode
            && (self.released || self.pipe.close())
        {
            // DriveCraft holds the file no longer.
            self.mode = Mode::Ended(state);
        }
        let next = match self.mode {
            Mode::Joining => Some(Duration::from_millis(JOIN_LIMIT_MS.saturating_sub(now_ms.saturating_sub(since)))),
            Mode::Ending(_) => Some(CLOSING_WAIT),
            Mode::Joined | Mode::Ended(_) => None,
        };
        if let Some(next) = next {
            self.shared.ctx.request_repaint_after(next);
        }
    }

    fn event(&mut self, event: Event) {
        let now = self.shared.now_ms.get();
        let message = match event {
            Event::Pass { document, can_edit } => {
                let format = match self.shared.seat().try_borrow_mut() {
                    Ok(mut seat) => {
                        seat.adapter_mut().set_document(&document);
                        // Actions are numbered from the wall clock, so those made before a restart
                        // and never sent stay apart from those made after it.
                        seat.adapter_mut().set_action_floor(wall_clock_ms());
                        seat.adapter().format().to_string()
                    }
                    Err(_) => return,
                };
                LivePageMsg::Start { document, format, can_edit }
            }
            Event::Open => LivePageMsg::Open,
            Event::Frame(frame) => LivePageMsg::Frame(frame),
            Event::Closed => {
                self.shared.connected.set(false);
                LivePageMsg::Closed
            }
            Event::Base(base) => {
                self.shared.bases.set(self.shared.bases.get() + 1);
                LivePageMsg::Base(base)
            }
            Event::People(people) => {
                self.people.clone_from(&people);
                LivePageMsg::People(people)
            }
            Event::Tick => LivePageMsg::Tick,
            Event::Media { sha256, bytes } => {
                if let (Some(hash), Ok(mut seat)) = (unhex(&sha256), self.shared.seat().try_borrow_mut()) {
                    media_fetched(&mut seat, now, hash, bytes);
                }
                return;
            }
            Event::MediaStored { sha256, ok } => {
                self.shared.uploading.borrow_mut().remove(&sha256);
                let out = match (unhex(&sha256), self.shared.seat().try_borrow_mut()) {
                    (Some(hash), Ok(mut seat)) => media_stored(&mut seat, now, hash, ok),
                    _ => return,
                };
                return self.shared.post_all(&out);
            }
            Event::Retrying => {
                self.shared.connected.set(false);
                return;
            }
            Event::Ended(end) => {
                // The thread has closed the socket: what still waits cannot go out.
                self.shared.connected.set(false);
                return self.end(LiveState::ended(end));
            }
            Event::Released => {
                self.released = true;
                return;
            }
            // For the strip's "Saved to ShareCraft".
            Event::Saved { through } => return self.unsaved.saved(through),
            Event::Head(head) => return self.unsaved.head(head),
        };
        if matches!(self.mode, Mode::Joining | Mode::Joined) {
            let out = self.shared.core.hear(message, now);
            self.shared.post_all(&out);
        }
    }

    /// The room is over: the seat leaves, the thread releases DriveCraft's hold, and the window is
    /// settled once the pipe is closed.
    pub fn end(&mut self, state: LiveState) {
        if matches!(self.mode, Mode::Ending(_) | Mode::Ended(_)) {
            return;
        }
        self.mode = Mode::Ending(state);
        // Before the seat leaves, which sends what it can.
        self.lost_work = self.shared.seat().try_borrow().is_ok_and(|seat| self.shared.would_lose(&seat));
        self.shared.save_asked.set(false);
        self.shared.saved_shown.set(false);
        let out = self.shared.core.hear(LivePageMsg::Stop, self.shared.now_ms.get());
        self.shared.post_all(&out);
        self.shared.send(Command::Leave);
        self.shared.over.set(None);
    }

    /// The session the room's document was in, unshared, once the room stopped.
    pub fn take_finished(&self) -> Option<Session> {
        self.shared.seat().try_borrow_mut().ok()?.take_finished()
    }

    /// Runs one call into the app with the room's session lent to it and the app's link to the
    /// room set, and takes the session back after the call, as the browser editor does. Before the
    /// join and after the room, the call runs on the app as it is.
    pub fn during<T>(&self, app: &mut PdfCraftApp, call: impl FnOnce(&mut PdfCraftApp) -> T) -> T {
        if self.mode != Mode::Joined {
            return call(app);
        }
        let now = self.shared.now_ms.get();
        self.shared.send_due(now, submit_recalculation);
        self.shared.send_due(now, submit_upkeep);
        self.shared.send_media(now);
        let mut shown = std::mem::take(&mut app.session);
        let (before, result) = self.shared.core.during(&mut shown, now, |session| {
            std::mem::swap(session, &mut app.session);
            let lent = self.shared.core.is_lent();
            let kept = app.live.take();
            if lent {
                app.live = Some(Box::new(DesktopLink(Rc::clone(&self.shared))));
            } else {
                app.live = kept;
            }
            let result = call(app);
            if lent {
                // Outside the call nothing reaches the room's document: the read-only link again.
                app.live = Some(Box::<super::ReadOnlyLink>::default());
            }
            std::mem::swap(session, &mut app.session);
            result
        });
        app.session = shown;
        self.shared.post_all(&before);
        result
    }

    /// The window is closing: leaves the room and releases DriveCraft's hold, waiting a short
    /// while for the leave to go out.
    pub fn leave(&mut self) {
        if std::mem::replace(&mut self.left, true) {
            return;
        }
        self.end(LiveState::NotLive(Why::Other));
        let deadline = super::now() + LEAVE_WAIT;
        while !self.released {
            match self.events.recv_timeout(deadline.saturating_duration_since(super::now())) {
                Ok(Event::Released) => self.released = true,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        // Busy only if the thread is still asking for a pass: the process's end closes it then.
        let _ = self.pipe.close();
    }
}

impl Drop for Room {
    /// The thread keeps a sender of its own, so a dropped [`Worker`] would leave it in the room.
    fn drop(&mut self) {
        self.leave();
    }
}

/// The app's link while the window is in the room: each call moves the shown session into the seat
/// and back, and sends what it produced.
struct DesktopLink(Rc<Shared>);

impl DesktopLink {
    fn local(&self, session: &mut Session, call: impl FnOnce(&mut Seat, u64) -> Result<Vec<LiveEditorMsg>, Refused>) -> Result<(), LiveRefusal> {
        let now = self.0.now_ms.get();
        let result = {
            let mut seat = self.0.seat().try_borrow_mut().map_err(|_| LiveRefusal::Text("The document is busy; try again.".into()))?;
            seat.with_session(session, |seat| call(seat, now))
        };
        match result {
            Ok(out) => {
                self.0.post_all(&out);
                // A change that waits for its media asks for the upload now, not next frame.
                self.0.send_media(now);
                Ok(())
            }
            Err(refused) => {
                self.0.post_all(&refused.out);
                Err(refusal(&refused.error))
            }
        }
    }
}

fn refusal(error: &SeatError) -> LiveRefusal {
    match error {
        SeatError::Editor(text) if text == NOT_AVAILABLE_TEXT => LiveRefusal::NotAvailable,
        SeatError::Editor(text) => LiveRefusal::Text(text.clone()),
        SeatError::Local(_) => LiveRefusal::Text("You can only view this document now.".into()),
        SeatError::NotLive | SeatError::Client(_) => LiveRefusal::Text("The document is reconnecting; try again in a moment.".into()),
    }
}

impl LiveLink for DesktopLink {
    fn may_edit(&self) -> bool {
        self.0.seat().try_borrow().is_ok_and(|seat| seat.may_edit())
    }

    fn submit(&self, session: &mut Session, _id: DocId, edit: Edit) -> Result<(), LiveRefusal> {
        self.local(session, |seat, now| submit_edit(seat, now, edit))
    }

    fn history(&self, session: &mut Session, _id: DocId, redo: bool) -> Result<(), LiveRefusal> {
        self.local(session, |seat, now| submit_undo(seat, now, redo))
    }

    fn others(&self) -> Vec<OtherPlace> {
        let Ok(seat) = self.0.seat().try_borrow() else { return Vec::new() };
        seat.others()
            .into_iter()
            .map(|other| OtherPlace {
                name: other.person.name.clone(),
                initials: other.person.initials.clone(),
                colour: colour(&other.person.colour),
                page: presence_page(&other.note),
            })
            .collect()
    }

    fn holds(&self) -> Vec<HeldMark> {
        // The seat's cache: while the screen runs, the room's session is lent to it.
        let Ok(seat) = self.0.seat().try_borrow() else { return Vec::new() };
        let people = seat.people();
        seat.adapter()
            .held()
            .iter()
            .map(|place| {
                let person = people.iter().find(|p| p.participant == place.participant);
                HeldMark {
                    page: place.page,
                    rect: place.rect,
                    name: person.map_or_else(|| format!("Person {}", place.participant), |p| p.name.clone()),
                    initials: person.map_or_else(|| place.participant.to_string(), |p| p.initials.clone()),
                    colour: person.map_or(egui::Color32::GRAY, |p| colour(&p.colour)),
                    what: match place.kind {
                        HeldKind::Comment => HeldWhat::Comment,
                        HeldKind::Field => HeldWhat::Field,
                        HeldKind::Page => HeldWhat::PageContent,
                        HeldKind::Document => HeldWhat::Document,
                    },
                }
            })
            .collect()
    }

    fn set_presence(&self, note: Option<String>) {
        if let Ok(mut seat) = self.0.seat().try_borrow_mut() {
            seat.adapter_mut().set_presence(note);
        }
    }

    fn document(&self) -> Option<(DocId, u64)> {
        let seat = self.0.seat().try_borrow().ok()?;
        seat.editor().map(|editor| (editor.doc(), self.0.bases.get()))
    }

    fn changes(&self) -> u64 {
        let Ok(seat) = self.0.seat().try_borrow() else { return 0 };
        seat.editor().map_or(0, pdfcraft_live::editor::PdfLiveEditor::changes)
    }

    fn unsaved(&self) -> bool {
        self.0.seat().try_borrow().is_ok_and(|seat| self.0.would_lose(&seat))
    }
}

/// A room colour (`#rrggbb`) as egui's; grey for anything else.
fn colour(text: &str) -> egui::Color32 {
    let hex = text.trim().trim_start_matches('#');
    let channel = |at: usize| hex.get(at..at + 2).and_then(|c| u8::from_str_radix(c, 16).ok());
    match (hex.len(), channel(0), channel(2), channel(4)) {
        (6, Some(r), Some(g), Some(b)) => egui::Color32::from_rgb(r, g, b),
        _ => egui::Color32::GRAY,
    }
}

/// The page another person said they look at, from their presence note.
fn presence_page(note: &str) -> Option<usize> {
    let note: Json = serde_json::from_str(note).ok()?;
    note.get("page")?.as_u64().and_then(|page| usize::try_from(page).ok())
}

/// A SHA-256 as the room names it: 64 lowercase hexadecimal digits.
fn hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A SHA-256 from the room, only in the form [`hex`] writes.
fn unhex(text: &str) -> Option<[u8; 32]> {
    let digits = text.as_bytes();
    if digits.len() != 64 || !digits.iter().all(|d| d.is_ascii_digit() || (b'a'..=b'f').contains(d)) {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
