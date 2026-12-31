//! One PdfCraft per Windows sign-in or Linux/BSD display: a launch that only names files hands them
//! to the PdfCraft that is already running, where they open as tabs, and exits (#282, #317, #1726).
//!
//! Outlook attachments, Explorer double-clicks and Open With all start `pdfcraft.exe "<file>"`, and
//! a file manager or `xdg-open` starts `pdfcraft <file>` the same way, so until now every file got
//! its own process and window. The first PdfCraft listens on a Unix domain socket. On Windows (10
//! 1803 and later) it is in `%LOCALAPPDATA%\PdfCraft` (a portable copy's too, as
//! `portable-instance-…` and never in its own folder, #889) and is named after the Windows
//! session (`instance-s1.sock` for session 1), so two sign-ins of the same
//! user never open files in each other's windows. On Linux and the BSDs it is in
//! `$XDG_RUNTIME_DIR/pdfcraft` and is named after the display (`instance-wayland-0.sock`), so a
//! launch on another display or seat opens its own window there. Either way it lives in a folder
//! only the user can reach, so other accounts can't create, replace or reach it: nobody else can
//! intercept a launch or open files in this user's window. Inside a Flatpak, `$XDG_RUNTIME_DIR` is
//! the app's own and is shared by every run of it, so the handoff works there too. The exchange is
//! one line each way, a JSON request naming absolute paths and `ok`, and the running app opens the
//! paths exactly as File ▸ Open would. A `--combine` launch (File Explorer's "Combine files in
//! PdfCraft", #585, one launch per selected file) hands them over the same way with
//! `"combine": true`, and the running app adds them to its Combine files tab instead.
//!
//! Every failure falls back to the old behaviour: a launch that can't hand its files over within
//! a few seconds opens its own window. `--new-window`, any other option, or no files at all also
//! starts a window of its own, as before. macOS keeps its current behaviour (it already routes
//! Finder opens to the running app through Apple events).
//!
//! In the ThineCraft bundle a file opened live from ShareCraft (`--sharecraft`) has a process of
//! its own ([`claim_live`]): its socket is named after the file's address, it opens nothing it is
//! handed, and a second open of the same file only brings its window forward. The live process
//! also listens on a socket named after its local copy's canonical path: an ordinary launch of
//! that one file is handed to the live window, and an ordinary window asks it forward rather than
//! open the file ([`bring_live_forward`]) and writes nothing over it ([`held_live`]). A live window
//! that will never join its room gives both sockets up ([`Server::releaser`]).
//!
//! On Windows the socket comes from `uds_windows`, already in the lockfile through zbus: `std` has
//! no Unix sockets on Windows, and calling Winsock directly would need `unsafe`, which the
//! workspace forbids.

#[cfg(feature = "thinecraft-bundle")]
use std::path::{Path, PathBuf};
#[cfg(feature = "thinecraft-bundle")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use std::time::Duration;

#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use craft::host::Wake;
use craft::platform::open::{FileIntake, IntakeSender};

/// Longest request read: one line of JSON, far longer than any real list of paths.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
const MAX_REQUEST: u64 = 1 << 20;

/// How long either side waits for the other before giving up.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
const TIMEOUT: Duration = Duration::from_secs(5);

/// What this launch should do.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub enum Claim {
    /// The running PdfCraft took the files: exit without a window.
    HandedOff,
    /// This is the first PdfCraft: open a window and accept later launches' files.
    Primary(Server),
    /// Open a window of its own and accept nothing (the behaviour before #282).
    Alone,
}

/// The first PdfCraft's end of the socket. A background thread accepts launches until the
/// process exits and queues their files on an intake; the UI takes the intake through
/// [`Server::connect`]. The intake exists before the window does, so files that a launch hands
/// over at once are kept until the UI takes them.
pub struct Server {
    /// Feeds `intake`; the socket thread keeps a clone.
    sender: IntakeSender,
    /// The window's context, set by [`Server::connect`]; a batch that arrives earlier wakes nothing.
    ctx: Arc<OnceLock<egui::Context>>,
    /// Handed out once by [`Server::connect`].
    intake: Mutex<Option<FileIntake>>,
    /// Set in a live window when its file is opened again.
    #[cfg(feature = "thinecraft-bundle")]
    asked: Arc<AtomicBool>,
    /// Where it listens.
    #[cfg(feature = "thinecraft-bundle")]
    sockets: Vec<PathBuf>,
}

/// Where the accept thread puts what a launch asks.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[derive(Clone)]
enum Sink {
    /// An ordinary window: the files go to its intake.
    Files(IntakeSender),
    /// A live window opens nothing it is handed; it only comes forward.
    #[cfg(feature = "thinecraft-bundle")]
    Live { asked: Arc<AtomicBool>, ctx: Arc<OnceLock<egui::Context>> },
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
impl Sink {
    fn take(&self, paths: Vec<String>, combine: bool) {
        match self {
            Self::Files(sender) => deliver(sender, paths, combine),
            #[cfg(feature = "thinecraft-bundle")]
            Self::Live { asked, ctx } => {
                asked.store(true, Ordering::SeqCst);
                if let Some(ctx) = ctx.get() {
                    ctx.request_repaint();
                }
            }
        }
    }
}

impl Server {
    #[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
    fn new() -> Self {
        let ctx: Arc<OnceLock<egui::Context>> = Arc::default();
        let woken = Arc::clone(&ctx);
        let wake = Wake::new(move || {
            if let Some(ctx) = woken.get() {
                ctx.request_repaint();
            }
        });
        let (intake, sender) = FileIntake::new(wake);
        Self {
            sender,
            ctx,
            intake: Mutex::new(Some(intake)),
            #[cfg(feature = "thinecraft-bundle")]
            asked: Arc::default(),
            #[cfg(feature = "thinecraft-bundle")]
            sockets: Vec::new(),
        }
    }

    /// For a live window: the flag set when its file is opened again (the window given to
    /// [`Server::connect`] is woken then).
    #[cfg(feature = "thinecraft-bundle")]
    pub fn asked_forward(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.asked)
    }

    /// Whether this live window holds both of its file's claims, the ShareCraft address and the
    /// local copy: only then is it the one window that may write the file.
    #[cfg(feature = "thinecraft-bundle")]
    pub fn holds_live_file(&self) -> bool {
        self.sockets.len() >= 2
    }

    /// What gives the claim up: the sockets are removed, so no later launch or window reaches this
    /// one, and the next to claim the same names listens in its place.
    #[cfg(feature = "thinecraft-bundle")]
    pub fn releaser(&self) -> impl FnOnce() + 'static {
        let sockets = self.sockets.clone();
        move || {
            #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
            for socket in sockets {
                // In turn with launches that are claiming it now.
                let _election = election(&socket);
                if let Err(e) = std::fs::remove_file(&socket) {
                    log::warn!("single instance: couldn't give the claim up ({e})");
                }
            }
            #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
            drop(sockets);
        }
    }

    /// Listens at `path` too, as the same live window. Best effort.
    #[cfg(all(feature = "thinecraft-bundle", any(windows, all(unix, not(target_os = "macos")))))]
    fn also_listen(&mut self, path: &Path) {
        let _election = election(path);
        if UnixStream::connect(path).is_ok() {
            log::warn!("single instance: another window holds this claim");
            return;
        }
        // Left by a PdfCraft that didn't exit cleanly; a failure shows in the bind.
        let _ = std::fs::remove_file(path);
        let sink = Sink::Live { asked: Arc::clone(&self.asked), ctx: Arc::clone(&self.ctx) };
        match UnixListener::bind(path).and_then(|listener| listen(listener, sink)) {
            Ok(()) => self.sockets.push(path.to_path_buf()),
            Err(e) => log::warn!("single instance: can't listen at {} ({e})", path.display()),
        }
    }

    /// The intake the UI drains every frame. Files that arrived before the window existed are in
    /// the first batch, and later batches wake `ctx`. The first call hands out the server's own
    /// intake; a second call gets an empty one that nothing feeds, since the files go to the first.
    pub fn connect(&self, ctx: &egui::Context) -> FileIntake {
        // A second `connect` keeps the context of the first, which is the one the window runs on.
        let _ = self.ctx.set(ctx.clone());
        let taken = self.intake.lock().unwrap_or_else(PoisonError::into_inner).take();
        taken.unwrap_or_else(|| FileIntake::new(Wake::none()).0)
    }
}

/// Queue files from another launch (to open, or to combine) on `sender`, which wakes the UI.
/// Several launches arriving apart are several batches, in the order they arrived, so an Open that
/// follows a Combine is handled after it and comes to the front instead of opening behind the
/// Combine files tab.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
fn deliver(sender: &IntakeSender, paths: Vec<String>, combine: bool) {
    // `open` and `open_for` make each path absolute and sort the batch.
    let paths: Vec<std::path::PathBuf> = paths.into_iter().map(std::path::PathBuf::from).collect();
    if combine {
        sender.open_for(paths, "combine");
    } else {
        sender.open(paths);
    }
}

/// The request a launch sends: `{"open":[…]}` (with `"combine":true` for `--combine`) and a
/// newline.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub fn request(paths: &[String], combine: bool) -> String {
    let mut value = serde_json::json!({ "open": paths });
    if combine {
        value["combine"] = serde_json::Value::Bool(true);
    }
    let mut line = value.to_string();
    line.push('\n');
    line
}

/// The paths a request names and whether they are for Combine files, or `None` when it isn't a
/// request: anything but one JSON object whose `open` is a non-empty list of non-empty strings
/// (`combine`, when there, must be a boolean).
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub fn parse_request(line: &str) -> Option<(Vec<String>, bool)> {
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).ok()?;
    let open = value.get("open")?.as_array()?;
    let paths = open.iter().map(|p| p.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect::<Option<Vec<String>>>()?;
    let combine = match value.get("combine") {
        None => false,
        Some(c) => c.as_bool()?,
    };
    (!paths.is_empty()).then_some((paths, combine))
}

/// File arguments made absolute against this launch's working folder, which the running app
/// doesn't share. A path that can't be made absolute is sent as it is. Of a file named with open
/// parameters (`manual.pdf#nameddest=Intro`, #3425), only the file is made absolute and the
/// parameters are sent as given: as part of the path, `//` and `/./` in a destination name were
/// folded, and on Windows `/` became `\`, `..` took the file name with it and a trailing dot went.
pub fn absolute(paths: &[String]) -> Vec<String> {
    let made = |p: &str| std::path::absolute(p).map_or_else(|_| p.to_string(), |a| a.to_string_lossy().into_owned());
    paths
        .iter()
        .map(|p| match pdfcraft_engine::open_parameters::split(p, |f| std::path::Path::new(f).is_file()) {
            // `file` is what comes before one of `p`'s `#`, so the rest starts at that `#`.
            Some((file, _)) => format!("{}{}", made(&file), p.get(file.len()..).unwrap_or_default()),
            None => made(p),
        })
        .collect()
}

/// Decide what this launch does. `files` are absolute ([`absolute`]); `may_hand_off` is false
/// when the launch asked for anything besides opening (or, with `combine`, combining) files, so
/// it gets its own window.
pub fn claim(files: &[String], may_hand_off: bool, combine: bool, profile_root: Option<&std::path::Path>) -> Claim {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        match socket_path(profile_root) {
            Some(path) => claim_ordinary_at(&path, files, may_hand_off, combine),
            None => Claim::Alone,
        }
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        let _ = (files, may_hand_off, combine, profile_root);
        Claim::Alone
    }
}

/// [`claim`] for a file opened live from ShareCraft: a window of its own, on a socket named after
/// the ShareCraft `address`, and on one named after `local`, its copy on this computer. `files`
/// are what a second open hands over.
#[cfg(feature = "thinecraft-bundle")]
pub fn claim_live(address: &str, local: &Path, files: &[String], profile_root: Option<&Path>) -> Claim {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        match socket_path(profile_root) {
            Some(path) => claim_live_at(&path, address, local, files),
            None => Claim::Alone,
        }
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        let _ = (address, local, files, profile_root);
        Claim::Alone
    }
}

/// Whether a live window holds `file`; it is then asked to come forward.
#[cfg(feature = "thinecraft-bundle")]
pub fn bring_live_forward(file: &Path, profile_root: Option<&Path>) -> bool {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        socket_path(profile_root).is_some_and(|ordinary| ask_live(&ordinary, file).is_some())
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        let _ = (file, profile_root);
        false
    }
}

/// Whether a live window holds `file`, asking nothing of it: it stays where it is (a connection
/// with no request on it).
#[cfg(feature = "thinecraft-bundle")]
pub fn held_live(file: &Path, profile_root: Option<&Path>) -> bool {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        socket_path(profile_root).is_some_and(|ordinary| UnixStream::connect(path_socket(&ordinary, file)).is_ok())
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        let _ = (file, profile_root);
        false
    }
}

/// Asks the live window holding `file` forward: `None` when no live window holds it.
#[cfg(all(feature = "thinecraft-bundle", any(windows, all(unix, not(target_os = "macos")))))]
fn ask_live(ordinary: &Path, file: &Path) -> Option<std::io::Result<()>> {
    let stream = UnixStream::connect(path_socket(ordinary, file)).ok()?;
    Some(hand_off(&stream, &[file.to_string_lossy().into_owned()], false))
}

/// [`claim`] beside the ordinary socket at `ordinary`: a launch of one file that is live goes to
/// its window. A `--combine` launch only reads the file, so it goes where it always did.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn claim_ordinary_at(ordinary: &std::path::Path, files: &[String], may_hand_off: bool, combine: bool) -> Claim {
    #[cfg(feature = "thinecraft-bundle")]
    if may_hand_off
        && !combine
        && let [file] = files
    {
        match ask_live(ordinary, Path::new(file)) {
            Some(Ok(())) => return Claim::HandedOff,
            // The window opened instead is refused the file.
            Some(Err(e)) => log::warn!("couldn't reach the live PdfCraft window ({e})"),
            None => {}
        }
    }
    claim_at(ordinary, files, may_hand_off, combine)
}

/// [`claim_live`] beside the ordinary socket at `ordinary`.
#[cfg(all(feature = "thinecraft-bundle", any(windows, all(unix, not(target_os = "macos")))))]
fn claim_live_at(ordinary: &Path, address: &str, local: &Path, files: &[String]) -> Claim {
    let socket = hashed_socket(ordinary, "live", address.as_bytes());
    let mut claimed = claim_socket(&socket, files, true, false, true);
    if let Claim::Primary(server) = &mut claimed {
        server.also_listen(&path_socket(ordinary, local));
    }
    claimed
}

/// The live window's socket for its local copy, the same however `file` is spelled, open
/// parameters left out.
#[cfg(all(feature = "thinecraft-bundle", any(windows, all(unix, not(target_os = "macos")))))]
fn path_socket(ordinary: &Path, file: &Path) -> PathBuf {
    let text = file.to_string_lossy();
    let file = match pdfcraft_engine::open_parameters::split(&text, |f| Path::new(f).is_file()) {
        Some((alone, _)) => PathBuf::from(alone),
        None => file.to_path_buf(),
    };
    // As the file system knows it; a file that is not there is found by its folder and name.
    let found = file
        .canonicalize()
        .ok()
        .or_else(|| Some(file.parent()?.canonicalize().ok()?.join(file.file_name()?)))
        .or_else(|| std::path::absolute(&file).ok())
        .unwrap_or(file);
    let key = if cfg!(windows) { found.to_string_lossy().to_lowercase().into() } else { found.into_os_string() };
    hashed_socket(ordinary, "path", key.as_encoded_bytes())
}

/// A socket beside the ordinary one: its name with `kind` and the FNV-1a hash of `of` (a URL or a
/// whole path, never a file name) added.
#[cfg(all(feature = "thinecraft-bundle", any(windows, all(unix, not(target_os = "macos")))))]
fn hashed_socket(ordinary: &Path, kind: &str, of: &[u8]) -> PathBuf {
    let hash = of.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3));
    let stem = ordinary.file_stem().map_or_else(|| "instance".into(), |s| s.to_string_lossy().into_owned());
    ordinary.with_file_name(format!("{stem}-{kind}-{hash:016x}.sock"))
}

/// The socket in `%LOCALAPPDATA%\PdfCraft` (beside the crash-recovery folder), or inside the
/// nightly profile's `single-instance` folder when running isolated; none when `%LOCALAPPDATA%` is unset.
#[cfg(windows)]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let name = socket_name(session_id(), std::env::var("SESSIONNAME").ok().as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // %LOCALAPPDATA% is private to the user's sign-in, so other accounts can't receive this
    // user's file paths or send it files to open. A portable copy uses it too (#889), under its
    // own name so it never hands files to an installed copy (which keeps its settings elsewhere).
    // Never the portable folder itself: it may sit where other accounts can write (`C:\Tools`).
    let name = if pdfcraft_ui_egui::settings::portable_dir().is_some() { format!("portable-{name}") } else { name };
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|d| std::path::PathBuf::from(d).join("PdfCraft").join(name))
}

/// The socket in `$XDG_RUNTIME_DIR/pdfcraft`, or inside the nightly profile's `single-instance`
/// folder when running isolated; none when `$XDG_RUNTIME_DIR` is unset.
#[cfg(all(unix, not(target_os = "macos")))]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let name = display_socket_name(var("WAYLAND_DISPLAY").or_else(|| var("DISPLAY")).as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // The XDG base directory spec makes it the user's own (mode 0700), so the folder inside it is
    // out of other accounts' reach whatever the umask.
    var("XDG_RUNTIME_DIR").map(|d| std::path::PathBuf::from(d).join("pdfcraft").join(name))
}

/// The socket's file name for a display (`WAYLAND_DISPLAY`, else `DISPLAY`): a launch opens its
/// files on the display it was started on, never in a window on another seat, a nested
/// compositor or a remote X display. Letters, digits, `-`, `_` and `.` are kept, and of those the
/// last 32, where an absolute `WAYLAND_DISPLAY` (`/run/user/1000/wayland-1`) differs.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn display_socket_name(display: Option<&str>) -> String {
    let kept: Vec<char> = display.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
    let display: String = kept.get(kept.len().saturating_sub(32)..).unwrap_or_default().iter().collect();
    if display.is_empty() { "instance.sock".to_string() } else { format!("instance-{display}.sock") }
}

/// The Windows session this process runs in, from its access token: the console, each Remote
/// Desktop sign-in and session 0 (services) each have their own. `None` if Windows won't say.
#[cfg(windows)]
fn session_id() -> Option<u32> {
    use winsafe::{HACCESSTOKEN, TokenInfo, co::TOKEN_INFORMATION_CLASS};
    match HACCESSTOKEN::GetCurrentProcessToken().GetTokenInformation(TOKEN_INFORMATION_CLASS::SessionId) {
        Ok(TokenInfo::SessionId(id)) => Some(*id),
        _ => None,
    }
}

/// The socket's file name for a Windows session. The same user signed in twice (at the console
/// and over Remote Desktop) gets one socket per session, so a file never opens in a window on the
/// other screen. The session is the token's session id (`session`): a launch from Task Scheduler,
/// a service or a remote shell has no `SESSIONNAME` but still runs in a session, so it finds the
/// window of the session it runs in (#3338), and never one in another session (review on #3340).
/// Only if the id can't be read does `SESSIONNAME` (`Console`, `RDP-Tcp#3`…) name it, letters,
/// digits and `-` kept.
#[cfg_attr(not(windows), allow(dead_code))]
fn socket_name(session: Option<u32>, session_name: Option<&str>) -> String {
    if let Some(id) = session {
        return format!("instance-s{id}.sock");
    }
    let name: String = session_name.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect();
    if name.is_empty() { "instance.sock".to_string() } else { format!("instance-{name}.sock") }
}

/// Held while a launch finds out whether it is the first, so launches that start together (several
/// files selected in Explorer and opened at once) take turns: the first one is listening before
/// the next one looks. Without it a launch could find the socket bound but not yet listening,
/// fail to clear it ("Access is denied") and open a window of its own. The lock is on a file
/// beside the socket, which is never deleted; the system releases it when the process ends,
/// however it ends. Best effort: without the lock the launch goes on as before.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn election(socket: &std::path::Path) -> Option<std::fs::File> {
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(socket.with_extension("lock")).ok()?;
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                log::info!("single instance: no election lock ({e})");
                return None;
            }
        }
    }
}

/// [`claim`] with the socket at `path`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn claim_at(path: &std::path::Path, files: &[String], may_hand_off: bool, combine: bool) -> Claim {
    claim_socket(path, files, may_hand_off, combine, false)
}

/// [`claim_at`]; `live` makes a server this launch starts a live window's.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn claim_socket(path: &std::path::Path, files: &[String], may_hand_off: bool, combine: bool, live: bool) -> Claim {
    // Released when this function returns: by then this launch listens, or has handed over.
    let _election = election(path);
    // Two launches can start together: the one that loses the race to bind hands over to the
    // one that won. A third round is for a socket that vanishes in between.
    for _ in 0..3 {
        match UnixStream::connect(path) {
            Ok(stream) => {
                if !may_hand_off {
                    return Claim::Alone;
                }
                return match hand_off(&stream, files, combine) {
                    Ok(()) => Claim::HandedOff,
                    Err(e) => {
                        log::warn!("couldn't hand the files to the running PdfCraft ({e}); opening a new window");
                        Claim::Alone
                    }
                };
            }
            // Nobody is listening: no socket yet, or one left by a PdfCraft that didn't exit
            // cleanly (connecting to it is refused). Clear it and become the first. Removed
            // without asking `path.exists()` first: on Windows that follows the socket's reparse
            // point, which can fail, and a leftover socket would then block every later start.
            Err(_) => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // Another launch has bound the socket and is about to listen: try it again.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => {
                    log::info!("single instance off: can't clear {} ({e})", path.display());
                    return Claim::Alone;
                }
            },
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match UnixListener::bind(path) {
            Ok(listener) => return serve(listener, path, live),
            // Another launch bound it first: hand over to that one on the next round.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            // Older Windows, a path too long for a socket address, a file system without socket
            // support (some network or removable drives): this launch works as before.
            Err(e) => {
                log::info!("single instance off: can't listen at {} ({e})", path.display());
                return Claim::Alone;
            }
        }
    }
    Claim::Alone
}

/// Send `files` over `stream` and wait for the running app's `ok`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn hand_off(stream: &UnixStream, files: &[String], combine: bool) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut writer = stream;
    writer.write_all(request(files, combine).as_bytes())?;
    let mut reply = String::new();
    std::io::BufReader::new(stream.take(16)).read_line(&mut reply)?;
    if reply == "ok\n" { Ok(()) } else { Err(std::io::Error::other("the running PdfCraft didn't confirm")) }
}

/// Accept launches on a background thread for as long as the process runs.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn serve(listener: UnixListener, path: &std::path::Path, live: bool) -> Claim {
    #[cfg(not(feature = "thinecraft-bundle"))]
    let _ = (path, live);
    #[cfg_attr(not(feature = "thinecraft-bundle"), expect(unused_mut))]
    let mut server = Server::new();
    #[cfg(feature = "thinecraft-bundle")]
    server.sockets.push(path.to_path_buf());
    let sink = Sink::Files(server.sender.clone());
    #[cfg(feature = "thinecraft-bundle")]
    let sink = if live { Sink::Live { asked: Arc::clone(&server.asked), ctx: Arc::clone(&server.ctx) } } else { sink };
    match listen(listener, sink) {
        Ok(()) => Claim::Primary(server),
        Err(e) => {
            log::warn!("single instance off: no listener thread ({e})");
            Claim::Alone
        }
    }
}

/// The accept thread of one socket.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn listen(listener: UnixListener, sink: Sink) -> std::io::Result<()> {
    std::thread::Builder::new().name("single-instance".into()).spawn(move || {
        for stream in listener.incoming() {
            let result = stream.and_then(|s| receive(&s, &sink));
            if let Err(e) = result {
                log::warn!("single instance: a launch's request failed ({e})");
                // Don't spin if accepting keeps failing.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    })?;
    Ok(())
}

/// Read one launch's request, queue its files and confirm.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn receive(stream: &UnixStream, sink: &Sink) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    std::io::BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut line)?;
    // A launch that wanted its own window only checked that this one is running.
    if line.is_empty() {
        return Ok(());
    }
    let (paths, combine) = parse_request(&line).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not an open request"))?;
    sink.take(paths, combine);
    let mut writer = stream;
    writer.write_all(b"ok\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    use craft::platform::open::Intake;

    #[test]
    fn a_request_names_the_paths_and_round_trips() {
        let paths = vec![r"C:\Users\me\Documents\Quote.pdf".to_string(), r"D:\Scans\Plan „A“ 1.pdf".to_string()];
        let line = request(&paths, false);
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'), "one line");
        assert_eq!(parse_request(&line), Some((paths.clone(), false)));
        assert!(!line.contains("combine"), "an open request says nothing about combining");
        let line = request(&paths, true);
        assert_eq!(parse_request(&line), Some((paths, true)), "a --combine launch's request");
    }

    #[test]
    fn anything_but_a_list_of_paths_is_refused() {
        for line in [
            "",
            "ok\n",
            "{}",
            r#"{"open":[]}"#,
            r#"{"open":[""]}"#,
            r#"{"open":["a.pdf",3]}"#,
            r#"{"open":"a.pdf"}"#,
            "[\"a.pdf\"]",
            r#"{"open":["a.pdf"],"combine":"yes"}"#,
            r#"{"open":["a.pdf"],"combine":1}"#,
        ] {
            assert_eq!(parse_request(line), None, "{line:?}");
        }
        assert_eq!(parse_request(r#"{"open":["a.pdf"],"combine":false}"#), Some((vec!["a.pdf".to_string()], false)));
    }

    #[test]
    fn relative_paths_are_made_absolute_against_this_launch() {
        let out = absolute(&["Quote.pdf".to_string()]);
        assert_eq!(out, vec![std::env::current_dir().unwrap().join("Quote.pdf").to_string_lossy().into_owned()]);
        let already = std::env::current_dir().unwrap().join("x.pdf").to_string_lossy().into_owned();
        assert_eq!(absolute(std::slice::from_ref(&already)), vec![already]);
    }

    /// #3425: the open parameters after a file reach the running app as they were given. Made
    /// absolute with the file, `a//b/./c` became `a/b/c` (`a\b\c` on Windows), and on Windows
    /// `x/../y` lost the file name and `Intro.` its dot.
    #[test]
    fn only_the_file_before_open_parameters_is_made_absolute() {
        let dir = std::env::temp_dir().join(format!("pdfcraft-instance-{}-open-parameters", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (manual, notes) = (dir.join("manual.pdf"), dir.join("notes#2.pdf"));
        std::fs::write(&manual, b"%PDF-1.7").unwrap();
        std::fs::write(&notes, b"%PDF-1.7").unwrap();
        let made = |p: &std::path::Path| std::path::absolute(p).unwrap().to_string_lossy().into_owned();
        for parameters in ["#nameddest=a//b/./c", "#nameddest=x/../y", "#Intro.", "#page=2"] {
            let given = format!("{}{parameters}", manual.to_string_lossy());
            assert_eq!(absolute(&[given]), vec![format!("{}{parameters}", made(&manual))], "{parameters}");
        }
        // A file with `#` in its name is made absolute whole, as before.
        assert_eq!(absolute(&[notes.to_string_lossy().into_owned()]), vec![made(&notes)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_windows_session_gets_its_own_socket_name() {
        // The session id decides: #3338, a launch from Task Scheduler (no SESSIONNAME) in the
        // console's session finds the window opened from Explorer there...
        assert_eq!(socket_name(Some(1), None), socket_name(Some(1), Some("Console")));
        // ...and (review on #3340) one in a Remote Desktop session never reaches the console's.
        assert_ne!(socket_name(Some(2), None), socket_name(Some(1), Some("Console")));
        assert_ne!(socket_name(Some(2), Some("RDP-Tcp#3")), socket_name(Some(3), Some("RDP-Tcp#3")));
        assert_eq!(socket_name(Some(4_000_000_000), None), "instance-s4000000000.sock");
        // Only without an id does SESSIONNAME name it.
        assert_eq!(socket_name(None, Some("Console")), "instance-Console.sock");
        assert_eq!(socket_name(None, Some("RDP-Tcp#3")), "instance-RDP-Tcp3.sock");
        assert_ne!(socket_name(None, Some("RDP-Tcp#3")), socket_name(None, Some("RDP-Tcp#4")));
        assert_eq!(socket_name(None, Some(r"..\x/y:z")), "instance-xyz.sock", "never a path");
        assert_eq!(socket_name(None, None), "instance.sock");
        assert_eq!(socket_name(None, Some("")), "instance.sock");
    }

    #[test]
    fn each_display_gets_its_own_socket_name() {
        assert_eq!(display_socket_name(Some("wayland-0")), "instance-wayland-0.sock");
        assert_eq!(display_socket_name(Some(":0")), "instance-0.sock");
        assert_ne!(display_socket_name(Some(":1.0")), display_socket_name(Some(":10")));
        assert_ne!(display_socket_name(Some("wayland-0")), display_socket_name(Some("wayland-1")));
        // An absolute WAYLAND_DISPLAY keeps the end of its path, where nested compositors differ.
        let nested = display_socket_name(Some("/home/someone/.cache/nested-compositor/run/wayland-1"));
        assert!(nested.ends_with("wayland-1.sock") && !nested.contains('/'), "{nested}");
        assert_eq!(display_socket_name(Some("../../x/y")), "instance-....xy.sock", "never a path");
        assert_eq!(display_socket_name(None), "instance.sock");
        assert_eq!(display_socket_name(Some("")), "instance.sock");
    }

    /// The socket is named by the session the process runs in, which Windows always gives.
    #[cfg(windows)]
    #[test]
    fn this_process_has_a_session_id() {
        let id = super::session_id();
        assert!(id.is_some(), "the access token names the session");
        let name = socket_name(id, None);
        assert!(socket_path(None).is_none_or(|p| p.file_name().is_some_and(|f| f.to_string_lossy().ends_with(&name))), "{name}");
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    fn socket(test: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pdfcraft-instance-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(socket_name(None, None))
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_second_launch_hands_its_files_to_the_first() {
        let path = socket("hand-off");
        let Claim::Primary(first) = claim_at(&path, &[], true, false) else { panic!("the first launch listens") };
        let intake = first.connect(&egui::Context::default());
        // Absolute on every platform, so the intake keeps the path as it was sent.
        let file = |name: &str| std::env::temp_dir().join(name);
        let text = |name: &str| file(name).to_string_lossy().into_owned();
        // The reply `ok` is sent after the batch is queued, so it is there once the launch returns.
        assert!(matches!(claim_at(&path, &[text("a.pdf")], true, false), Claim::HandedOff));
        assert_eq!(intake.take(), vec![Intake::Open(vec![file("a.pdf")])]);
        // A --combine launch hands its file over for the Combine files tab (#585).
        assert!(matches!(claim_at(&path, &[text("c.pdf")], true, true), Claim::HandedOff));
        assert_eq!(intake.take(), vec![Intake::OpenFor { paths: vec![file("c.pdf")], action: "combine".to_string() }]);
        // A launch with options keeps its own window and doesn't take over the socket.
        assert!(matches!(claim_at(&path, &[text("b.pdf")], false, false), Claim::Alone));
        assert!(intake.take().is_empty());
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn launches_started_together_share_one_window() {
        // Several files selected in Explorer or a file manager and opened at once: one process per file.
        let path = socket("together");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let launches: Vec<_> = (0..8)
            .map(|i| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    claim_at(&path, &[format!("C:\\{i}.pdf")], true, false)
                })
            })
            .collect();
        // The first launch's listener lives until every other launch has handed over.
        let claims: Vec<Claim> = launches.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::Primary(_))).count(), 1, "one window");
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::HandedOff)).count(), 7, "the rest hand over");
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_socket_left_by_a_crashed_instance_is_replaced() {
        let path = socket("stale");
        // Bind and drop: the file stays, nobody listens.
        drop(UnixListener::bind({
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            &path
        }));
        // `symlink_metadata`, not `exists`, which follows the socket's reparse point and can fail.
        assert!(std::fs::symlink_metadata(&path).is_ok(), "the socket file stays behind");
        assert!(matches!(claim_at(&path, &["C:\\a.pdf".into()], true, false), Claim::Primary(_)));
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn nightly_profile_root_isolates_the_single_instance_socket() {
        let root = std::env::temp_dir().join(format!("pdfcraft-si-nightly-{}", std::process::id()));
        let path = socket_path(Some(&root)).unwrap();
        assert_eq!(path.parent(), Some(root.join("single-instance").as_path()));
    }
}
