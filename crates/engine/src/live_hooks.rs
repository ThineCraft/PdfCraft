//! What a live room (several people editing one PDF at once) drives a document through.
//!
//! In a live room an edit is not kept where it is made. It runs on a copy
//! ([`Session::run_for_live`](crate::Session::run_for_live)), which reports the objects it
//! changed; those go to the room, and every editor, the sender included, applies them in the
//! room's order ([`Session::apply_objects`](crate::Session::apply_objects)). The dates and
//! annotation names such an edit stamps come from the room ([`StampSource`]), not from this
//! machine's clock, and snapshot undo, which would take back other people's work, is off
//! ([`Session::set_live_undo`](crate::Session::set_live_undo)). Nothing here changes a document
//! that is not in a live room.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use pdfcraft_cos::{ObjRef, Object};

use crate::{EditError, Label};

/// A time from the live room's log: seconds since the Unix epoch, the same on every machine for
/// one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp(pub i64);

/// Why a live document refuses an edit made straight on the session: only the room changes it.
pub const LIVE_ONLY: &str = "not available while editing together";

/// Where a live edit takes its date and the names of the annotations it makes.
pub trait StampSource: Send {
    /// The date an edit made now is stamped with (`/M`, `/CreationDate`, `/ModDate`).
    fn now(&self) -> Stamp;
    /// A new annotation name (`/NM`), unique in the document across everyone editing it.
    fn annotation_name(&mut self) -> String;
}

/// The objects an edit run for a live room changed: each one's body before and after (`None`:
/// it did not exist, or the edit removed it), under the same references in both maps.
pub struct ChangedObjects {
    pub before: BTreeMap<ObjRef, Option<Arc<Object>>>,
    pub after: BTreeMap<ObjRef, Option<Arc<Object>>>,
    /// What the edit is called in the Edit menu.
    pub label: Label,
    /// The edit also changed the trailer (a new `/Info`, say), which no object carries.
    pub trailer_changed: bool,
}

impl ChangedObjects {
    fn nothing(label: Label) -> Self {
        Self { before: BTreeMap::new(), after: BTreeMap::new(), label, trailer_changed: false }
    }

    /// The edit changed nothing.
    pub fn is_empty(&self) -> bool {
        self.after.is_empty() && !self.trailer_changed
    }
}

/// Counts only: object bodies hold people's text.
impl std::fmt::Debug for ChangedObjects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangedObjects")
            .field("objects", &self.after.len())
            .field("removed", &self.after.values().filter(|o| o.is_none()).count())
            .field("trailer_changed", &self.trailer_changed)
            .finish_non_exhaustive()
    }
}

/// What applied objects can have changed, and so what the view is read again from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshScope {
    /// A comment on `page` (0-based): the comment list.
    Comment { page: usize },
    /// A form field's value or appearance: the field values.
    Field,
    /// The content of `page` (0-based): the drawn pages, not the page tree or annotations.
    Page { page: usize },
    /// Anything else: the whole document is inspected again.
    Document,
}

impl RefreshScope {
    pub(crate) fn scope(self) -> crate::history::Scope {
        use crate::history::Scope;
        match self {
            Self::Comment { .. } => Scope::Comments,
            Self::Field => Scope::Form,
            Self::Page { .. } => Scope::Content,
            Self::Document => Scope::Full,
        }
    }
}

/// One document's place in a live room: where its stamps come from, and whether snapshot undo
/// is off.
#[derive(Default)]
pub(crate) struct LiveDoc {
    pub(crate) stamps: Option<SharedStamps>,
    pub(crate) undo_off: bool,
    /// Only the room changes it ([crate::Session::set_live_only]).
    pub(crate) only: bool,
}

/// A stamp source shared by the session and the edits it runs (an XFA click runs on a worker).
pub(crate) type SharedStamps = Arc<Mutex<Box<dyn StampSource>>>;

impl ChangedObjects {
    /// What `next` changed relative to `prev`, its state before the edit. When the edit kept
    /// the file the two were read from, only their unsaved edits can differ; otherwise (a
    /// rewrite) every object is compared.
    pub(crate) fn between(prev: &pdfcraft_cos::Document, next: &pdfcraft_cos::Document, label: Label) -> Result<Self, EditError> {
        let mut changes = Self::nothing(label);
        let prev_nums: BTreeSet<u32> = prev.object_numbers().into_iter().collect();
        let next_nums: BTreeSet<u32> = next.object_numbers().into_iter().collect();
        let candidates: BTreeSet<u32> = if Arc::ptr_eq(prev.bytes(), next.bytes()) {
            prev.modified_objects().into_iter().chain(next.modified_objects()).collect()
        } else {
            prev_nums.union(&next_nums).copied().collect()
        };
        let read = |doc: &pdfcraft_cos::Document, live: &BTreeSet<u32>, num: u32| -> Result<Option<Arc<Object>>, EditError> {
            if !live.contains(&num) {
                return Ok(None);
            }
            doc.try_get(num).map(Some).map_err(|e| EditError::Invalid(format!("object {num} can't be read: {e}")))
        };
        for num in candidates {
            let before = read(prev, &prev_nums, num)?;
            let after = read(next, &next_nums, num)?;
            let same = match (&before, &after) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                (None, None) => true,
                _ => false,
            };
            if same {
                continue;
            }
            let generation = if before.is_some() { prev.generation(num) } else { next.generation(num) };
            let reference = ObjRef::new(num, generation);
            changes.before.insert(reference, before);
            changes.after.insert(reference, after);
        }
        changes.trailer_changed = prev.trailer() != next.trailer();
        Ok(changes)
    }

    pub(crate) fn none(label: Label) -> Self {
        Self::nothing(label)
    }
}

#[cfg(debug_assertions)]
thread_local! {
    static FULL_REFRESHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread inspected a whole document again (debug builds): a check that a
/// change from the room refreshed only what it touched.
#[cfg(debug_assertions)]
pub fn full_refreshes() -> u64 {
    FULL_REFRESHES.with(std::cell::Cell::get)
}

pub(crate) fn note_full_refresh() {
    #[cfg(debug_assertions)]
    FULL_REFRESHES.with(|c| c.set(c.get().wrapping_add(1)));
}
