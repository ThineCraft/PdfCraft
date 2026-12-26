//! The browser side of editing together. The page messages, the seat and its queue are
//! ShareCraft's `live-seat`; PdfCraft's part of it is `pdfcraft_live::seat`.
//!
//! Nothing here logs a name, a frame, a payload, typed text or file bytes: log lines name kinds
//! and positions.
//!
//! The helpers outside [`web`] are used by the browser build; native builds compile them only for
//! their tests.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

/// What the embedding page's own bridge may still do while the document is live: the room's
/// document is the only one, so `pdfcraft:open` is ignored, and the room keeps the file, so
/// `pdfcraft:save` is never posted.
pub mod gate {
    /// Whether a `pdfcraft:open` from the host is opened.
    pub fn accepts_open(live: bool) -> bool {
        !live
    }

    /// Whether a save is posted to the host as `pdfcraft:save`.
    pub fn posts_save(live: bool) -> bool {
        !live
    }
}

/// A page colour (`#rrggbb`) as egui's; grey when the page sent something else.
pub fn colour(text: &str) -> egui::Color32 {
    let hex = text.trim().trim_start_matches('#');
    let channel = |at: usize| hex.get(at..at + 2).and_then(|c| u8::from_str_radix(c, 16).ok());
    match (hex.len(), channel(0), channel(2), channel(4)) {
        (6, Some(r), Some(g), Some(b)) => egui::Color32::from_rgb(r, g, b),
        _ => egui::Color32::GRAY,
    }
}

/// The page another person said they look at, from their presence note.
pub fn presence_page(note: &str) -> Option<usize> {
    let note: serde_json::Value = serde_json::from_str(note).ok()?;
    note.get("page")?.as_u64().and_then(|page| usize::try_from(page).ok())
}

/// A SHA-256 as the page writes it: 64 lowercase hexadecimal digits.
pub fn hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A SHA-256 from the page, only in the form [`hex`] writes.
pub fn unhex(text: &str) -> Option<[u8; 32]> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_go_to_the_page_as_lowercase_hex_and_back() {
        let mut hash = [0u8; 32];
        hash[0] = 0xab;
        hash[31] = 0x07;
        let text = hex(&hash);
        assert_eq!(text.len(), 64);
        assert!(text.starts_with("ab") && text.ends_with("07"));
        assert_eq!(unhex(&text), Some(hash));
        assert_eq!(unhex(&text.to_uppercase()), None, "only the page's own form");
        assert_eq!(unhex(&text[..62]), None);
        assert_eq!(unhex(&format!("{}zz", &text[..62])), None);
    }

    #[test]
    fn live_mode_ignores_open_and_never_saves() {
        assert!(gate::accepts_open(false) && gate::posts_save(false), "a file session opens and saves through the host");
        assert!(!gate::accepts_open(true), "a live document is never replaced by the host's open");
        assert!(!gate::posts_save(true), "a live document is never posted to the host to save");
    }

    #[test]
    fn page_colours_and_presence_notes_are_read() {
        assert_eq!(colour("#c83c3c"), egui::Color32::from_rgb(200, 60, 60));
        assert_eq!(colour("red"), egui::Color32::GRAY);
        assert_eq!(presence_page(r#"{"page":2,"selected":null,"tool":"select"}"#), Some(2));
        assert_eq!(presence_page("not json"), None);
    }
}

/// The browser side: hears the parent's live messages, converts them, and posts the answers.
/// Nothing here decides anything; [`LiveCore`] and [`LiveSeat`] do.
#[cfg(target_arch = "wasm32")]
pub mod web {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;

    use eframe::wasm_bindgen::closure::Closure;
    use eframe::wasm_bindgen::{JsCast as _, JsValue};
    use live_seat::{
        CrashNotes, LiveCore, LiveEditorMsg, LiveMsgError, LivePageMsg, LiveSeat, MAX_FRAME_BYTES, MAX_PEOPLE, PageBinaries, Refused, SeatError,
        accepts_message, check_base_sizes, is_live_type, parse_page_msg,
    };
    use pdfcraft_engine::{DocId, Edit, Session};
    use pdfcraft_live::editor::HeldKind;
    use pdfcraft_live::media::MAX_MEDIA_BYTES;
    use pdfcraft_live::seat::{
        MEDIA_TYPE, PdfSeatAdapter, media_fetched, media_stored, media_to_fetch, submit_edit, submit_recalculation, submit_undo, submit_upkeep,
        take_media_puts,
    };
    use pdfcraft_ui_egui::PdfCraftApp;
    use pdfcraft_ui_egui::live::{HeldMark, HeldWhat, LiveLink, LiveRefusal, OtherPlace};
    use serde_json::{Map, Value as Json};

    type Seat = LiveSeat<PdfSeatAdapter>;

    /// PdfCraft's live message prefix (`pdfcraft:live-*`).
    const PREFIX: &str = "pdfcraft";

    /// The longest message `type` read; anything longer is not a live message.
    const MAX_TYPE_CHARS: u32 = 64;

    /// The scalar fields a live message may carry, besides `type`.
    const FIELDS: &[&str] = &["document", "format", "canEdit", "frame", "revision", "at"];
    const PERSON_FIELDS: &[&str] = &["participant", "name", "initials", "colour", "connected"];

    /// The text of the editor's refusal for a command not available while editing together.
    const NOT_AVAILABLE_TEXT: &str = "not available while editing together";

    /// The crash note in the frame's session storage. A storage failure is logged without content.
    pub struct SessionNotes;

    fn session_storage() -> Option<web_sys::Storage> {
        web_sys::window()?.session_storage().ok()?
    }

    impl CrashNotes for SessionNotes {
        fn read(&self, key: &str) -> Option<String> {
            session_storage()?.get_item(key).ok()?
        }

        fn write(&self, key: &str, value: &str) {
            if session_storage().is_none_or(|storage| storage.set_item(key, value).is_err()) {
                log::warn!("live: the crash note could not be stored");
            }
        }

        fn remove(&self, key: &str) {
            if session_storage().is_none_or(|storage| storage.remove_item(key).is_err()) {
                log::warn!("live: the crash note could not be cleared");
            }
        }
    }

    struct Shared {
        core: LiveCore<PdfSeatAdapter>,
        parent: web_sys::Window,
        origin: String,
        ctx: egui::Context,
        /// Counts the bases loaded, so the screen knows the shown document was replaced.
        bases: Cell<u64>,
    }

    /// The live seat beside the egui app, shared with the message handler.
    #[derive(Clone)]
    pub struct LiveHost {
        shared: Rc<Shared>,
    }

    impl LiveHost {
        /// Listens to a same-origin parent window; `None` without one. `active` is the live flag
        /// the host bridge reads before opening or saving.
        pub fn connect(ctx: egui::Context, active: Rc<Cell<bool>>) -> Option<Self> {
            let window = web_sys::window()?;
            let parent = window.parent().ok().flatten()?;
            if js_sys::Object::is(&parent, &window) {
                return None;
            }
            let origin = window.location().origin().ok()?;
            if parent.location().origin().ok()? != origin {
                return None;
            }
            let seat = LiveSeat::new(PdfSeatAdapter::new(""), Arc::new(SessionNotes));
            let core = LiveCore::with_flag(seat, active);
            let shared = Rc::new(Shared { core, parent: parent.clone(), origin: origin.clone(), ctx, bases: Cell::new(0) });
            let host = Self { shared };
            let listener = host.clone();
            let on_message = Closure::<dyn Fn(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
                let from_parent = event.source().is_some_and(|source| js_sys::Object::is(&source, &parent));
                if accepts_message(&event.origin(), &origin, from_parent) {
                    listener.hear(&event.data());
                }
            });
            if window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_err() {
                return None;
            }
            on_message.forget();
            Some(host)
        }

        fn seat(&self) -> &RefCell<Seat> {
            self.shared.core.seat()
        }

        /// Runs one call into the app with the room's session lent to it and the app's live link
        /// set, and takes the session back after the call, as [`LiveCore::during`] does: eframe
        /// runs a hidden tab without `ui`, and the seat must keep the session between calls to
        /// apply frames.
        pub fn during<T>(&self, app: &mut PdfCraftApp, call: impl FnOnce(&mut PdfCraftApp) -> T) -> T {
            let now = now_ms();
            self.send_due(now, submit_recalculation);
            self.send_due(now, submit_upkeep);
            self.send_media(now);
            let mut shown = std::mem::take(&mut app.session);
            let (before, result) = self.shared.core.during(&mut shown, now, |session| {
                std::mem::swap(session, &mut app.session);
                let live = self.shared.core.is_lent();
                app.live = live.then(|| Box::new(WebLink(self.clone())) as Box<dyn LiveLink>);
                app.files_locked = app.files_locked || live;
                let result = call(app);
                app.live = None;
                std::mem::swap(session, &mut app.session);
                result
            });
            app.session = shown;
            self.post_all(&before);
            result
        }

        /// Sends what is due without a screen action: what the form calculated, when the seat
        /// asked this person to, and the release of holds after a quiet while.
        fn send_due(&self, now: u64, due: fn(&mut Seat, u64) -> Result<Option<Vec<LiveEditorMsg>>, Refused>) {
            let Ok(mut seat) = self.seat().try_borrow_mut() else { return };
            match due(&mut seat, now) {
                Ok(Some(out)) => {
                    drop(seat);
                    self.post_all(&out);
                }
                Ok(None) => {}
                Err(refused) => {
                    drop(seat);
                    self.post_all(&refused.out);
                }
            }
        }

        /// Asks the page to upload this person's live media and to fetch what others added
        /// (D520): ShareCraft's host answers with `live-media-stored` and `live-media`.
        fn send_media(&self, now: u64) {
            let (puts, fetches) = {
                let Ok(mut seat) = self.seat().try_borrow_mut() else { return };
                (take_media_puts(&mut seat), media_to_fetch(&mut seat, now))
            };
            for put in puts {
                let array = js_sys::Uint8Array::from(put.bytes.as_slice());
                let fields =
                    [("sha256", JsValue::from(super::hex(&put.sha256))), ("mime", JsValue::from(MEDIA_TYPE)), ("bytes", array.clone().into())];
                self.post_raw("live-media-put", &fields, Some(&array.buffer()));
            }
            for hash in fetches {
                self.post_raw("live-media-get", &[("sha256", JsValue::from(super::hex(&hash)))], None);
            }
        }

        /// Posts one message the seat does not make, `pdfcraft:<kind>`, moving `transfer`.
        fn post_raw(&self, kind: &str, fields: &[(&str, JsValue)], transfer: Option<&js_sys::ArrayBuffer>) {
            let object = js_sys::Object::new();
            let mut set = js_sys::Reflect::set(&object, &"type".into(), &format!("{PREFIX}:{kind}").into()).is_ok();
            for (name, value) in fields {
                set &= js_sys::Reflect::set(&object, &(*name).into(), value).is_ok();
            }
            let posted = set
                && match transfer {
                    Some(buffer) => self.shared.parent.post_message_with_transfer(&object, &self.shared.origin, &js_sys::Array::of1(buffer)).is_ok(),
                    None => self.shared.parent.post_message(&object, &self.shared.origin).is_ok(),
                };
            if !posted {
                log::warn!("live: {kind} could not be posted");
            }
        }

        /// The host's answers about live media; `true` when `data` was one.
        fn hear_media(&self, data: &JsValue) -> bool {
            let Some(kind) = field(data, "type")
                .and_then(|kind| kind.dyn_ref::<js_sys::JsString>().filter(|kind| kind.length() <= MAX_TYPE_CHARS).and_then(|kind| kind.as_string()))
            else {
                return false;
            };
            let stored = kind == format!("{PREFIX}:live-media-stored");
            if !stored && kind != format!("{PREFIX}:live-media") {
                return false;
            }
            let hash = field(data, "sha256").and_then(|value| value.as_string()).and_then(|text| super::unhex(&text));
            let Some(hash) = hash else {
                log::warn!("live: a media answer without its hash was refused");
                return true;
            };
            let Ok(mut seat) = self.seat().try_borrow_mut() else {
                log::warn!("live: a media answer came while the seat was busy");
                return true;
            };
            let now = now_ms();
            if stored {
                let ok = field(data, "ok").and_then(|value| value.as_bool()) == Some(true);
                let out = media_stored(&mut seat, now, hash, ok);
                drop(seat);
                self.post_all(&out);
            } else {
                let bytes = field(data, "bytes")
                    .and_then(|value| bytes_view(&value))
                    .filter(|bytes| bytes.length() as usize <= MAX_MEDIA_BYTES)
                    .map(|bytes| bytes.to_vec());
                media_fetched(&mut seat, now, hash, bytes);
            }
            self.shared.ctx.request_repaint();
            true
        }

        /// Posts what the screen's own change produced.
        pub fn post_all(&self, out: &[LiveEditorMsg]) {
            for message in out {
                self.post(message);
            }
        }

        fn hear(&self, data: &JsValue) {
            if self.hear_media(data) {
                return;
            }
            let message = match read(data) {
                Ok(Some(message)) => message,
                Ok(None) => return,
                Err(error) => {
                    log::warn!("live: a page message was refused: {error}");
                    return;
                }
            };
            match &message {
                LivePageMsg::Start { document, .. } => {
                    if let Ok(mut seat) = self.seat().try_borrow_mut() {
                        seat.adapter_mut().set_document(document);
                        // Actions are numbered from the wall clock, so those made before a
                        // reload and never sent stay apart from those made after it.
                        seat.adapter_mut().set_action_floor(js_sys::Date::now().max(0.0) as u64);
                    }
                }
                LivePageMsg::Base(_) => self.shared.bases.set(self.shared.bases.get() + 1),
                _ => {}
            }
            for out in self.shared.core.hear(message, now_ms()) {
                self.post(&out);
            }
            self.shared.ctx.request_repaint();
        }

        fn post(&self, message: &LiveEditorMsg) {
            if let Err(error) = post_to(&self.shared.parent, &self.shared.origin, message) {
                log::warn!("live: {} could not be posted ({error})", message.kind(PREFIX));
            }
        }
    }

    /// The screen's link to the seat. Each call moves the shown session into the seat and back,
    /// and posts what it produced.
    struct WebLink(LiveHost);

    impl WebLink {
        fn local(&self, session: &mut Session, call: impl FnOnce(&mut Seat, u64) -> Result<Vec<LiveEditorMsg>, Refused>) -> Result<(), LiveRefusal> {
            let result = {
                let mut seat = self.0.seat().try_borrow_mut().map_err(|_| LiveRefusal::Text("The document is busy; try again.".into()))?;
                seat.with_session(session, |seat| call(seat, now_ms()))
            };
            match result {
                Ok(out) => {
                    self.0.post_all(&out);
                    // A change that waits for its media asks for the upload now, not next frame.
                    self.0.send_media(now_ms());
                    Ok(())
                }
                Err(refused) => {
                    // Frames the client's flush took go out with the refusal.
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

    impl LiveLink for WebLink {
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
                    colour: super::colour(&other.person.colour),
                    page: super::presence_page(&other.note),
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
                        colour: person.map_or(egui::Color32::GRAY, |p| super::colour(&p.colour)),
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
            seat.editor().map(|editor| (editor.doc(), self.0.shared.bases.get()))
        }

        fn changes(&self) -> u64 {
            let Ok(seat) = self.0.seat().try_borrow() else { return 0 };
            seat.editor().map_or(0, |editor| editor.changes())
        }
    }

    /// The page's clock: monotonic, in milliseconds.
    pub fn now_ms() -> u64 {
        let now = web_sys::window().and_then(|window| window.performance()).map_or(0.0, |performance| performance.now());
        if now.is_finite() && now > 0.0 { now as u64 } else { 0 }
    }

    fn post_to(parent: &web_sys::Window, origin: &str, message: &LiveEditorMsg) -> Result<(), String> {
        let error = |e: JsValue| e.as_string().unwrap_or_else(|| "a browser error".to_string());
        let object = js_sys::JSON::parse(&message.fields().to_string()).map_err(error)?;
        js_sys::Reflect::set(&object, &"type".into(), &message.kind(PREFIX).into()).map_err(error)?;
        let transfer = js_sys::Array::new();
        for (name, bytes) in message.binaries() {
            let array = js_sys::Uint8Array::from(bytes);
            transfer.push(&array.buffer());
            js_sys::Reflect::set(&object, &name.into(), &array).map_err(error)?;
        }
        if transfer.length() == 0 {
            parent.post_message(&object, origin).map_err(error)
        } else {
            parent.post_message_with_transfer(&object, origin, &transfer).map_err(error)
        }
    }

    /// Reads a page message: its scalar fields into JSON (bounded before anything is copied), its
    /// file bytes apart. `Ok(None)` for anything that is not a live message.
    fn read(data: &JsValue) -> Result<Option<LivePageMsg>, LiveMsgError> {
        let Some(kind) = field(data, "type") else { return Ok(None) };
        let Some(kind) = kind.dyn_ref::<js_sys::JsString>().filter(|kind| kind.length() <= MAX_TYPE_CHARS).and_then(|kind| kind.as_string()) else {
            return Ok(None);
        };
        if !is_live_type(PREFIX, &kind) {
            return Ok(None);
        }
        let mut map = scalars(data, FIELDS)?;
        map.insert("type".into(), Json::String(kind.clone()));
        if let Some(stamp) = field(data, "stamp").filter(JsValue::is_object) {
            map.insert("stamp".into(), Json::Object(scalars(&stamp, &["atMs", "seed"])?));
        }
        if let Some(people) = field(data, "people") {
            map.insert("people".into(), people_json(&people)?);
        }
        let binaries = if kind == format!("{PREFIX}:live-base") { base_binaries(data)? } else { PageBinaries::default() };
        parse_page_msg(PREFIX, &Json::Object(map), binaries)
    }

    fn field(data: &JsValue, name: &str) -> Option<JsValue> {
        js_sys::Reflect::get(data, &name.into()).ok().filter(|value| !value.is_undefined())
    }

    fn scalars(data: &JsValue, names: &[&'static str]) -> Result<Map<String, Json>, LiveMsgError> {
        let mut map = Map::new();
        for name in names {
            if let Some(value) = field(data, name) {
                map.insert((*name).to_string(), scalar(&value, name)?);
            }
        }
        Ok(map)
    }

    /// One scalar: a string is measured before it is copied (UTF-16 units never exceed UTF-8
    /// bytes, so a longer one is over the frame limit); anything else that is not a number,
    /// boolean or null becomes null and fails the field's check.
    fn scalar(value: &JsValue, name: &'static str) -> Result<Json, LiveMsgError> {
        if let Some(text) = value.dyn_ref::<js_sys::JsString>() {
            if text.length() as usize > MAX_FRAME_BYTES {
                return Err(LiveMsgError::TooLarge(name));
            }
            return Ok(value.as_string().map_or(Json::Null, Json::String));
        }
        if let Some(number) = value.as_f64() {
            const SAFE: f64 = 9_007_199_254_740_991.0;
            if number.fract() == 0.0 && number.abs() <= SAFE {
                return Ok(Json::from(number as i64));
            }
            return Ok(serde_json::Number::from_f64(number).map_or(Json::Null, Json::Number));
        }
        Ok(value.as_bool().map_or(Json::Null, Json::Bool))
    }

    fn people_json(people: &JsValue) -> Result<Json, LiveMsgError> {
        let Some(list) = people.dyn_ref::<js_sys::Array>() else { return Ok(Json::Null) };
        if list.length() as usize > MAX_PEOPLE {
            return Err(LiveMsgError::TooLarge("people"));
        }
        list.iter().map(|person| scalars(&person, PERSON_FIELDS).map(Json::Object)).collect::<Result<Vec<_>, _>>().map(Json::Array)
    }

    fn base_binaries(data: &JsValue) -> Result<PageBinaries, LiveMsgError> {
        let bytes = field(data, "bytes").and_then(|value| bytes_view(&value));
        let session_data = field(data, "sessionData").and_then(|value| bytes_view(&value));
        let Some(bytes) = bytes else { return Err(LiveMsgError::Invalid("bytes")) };
        check_base_sizes(f64::from(bytes.length()), session_data.as_ref().map(|data| f64::from(data.length())))?;
        Ok(PageBinaries { bytes: Some(bytes.to_vec()), session_data: session_data.map(|data| data.to_vec()) })
    }

    /// A `Uint8Array`, or a view of an `ArrayBuffer`, without copying.
    fn bytes_view(value: &JsValue) -> Option<js_sys::Uint8Array> {
        if let Some(array) = value.dyn_ref::<js_sys::Uint8Array>() {
            return Some(array.clone());
        }
        value.dyn_ref::<js_sys::ArrayBuffer>().map(|buffer| js_sys::Uint8Array::new(buffer))
    }
}
