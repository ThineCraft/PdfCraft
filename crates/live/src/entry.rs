//! The entries PdfCraft puts in a live room's log, as JSON payloads of the `pdfcraft/1` format.
//!
//! An entry is one person's change: the objects it sets, adds and removes, named by identity,
//! with the version each set or removal was based on; the changes to merged lists (D510); and
//! the targets the change holds (D500). Parsing is strict: an unknown key, kind or shape is
//! refused, so an editor never half-applies an entry it does not understand.

use collab_live::ids::LiveId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::body::{Body, Text};

/// The change format of PdfCraft's live sessions.
pub const FORMAT: &str = "pdfcraft/1";

/// The most an entry may take: the room's payload limit.
pub const MAX_ENTRY_BYTES: usize = 256 * 1024;

/// What one person may change at a time (D500).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Target {
    /// One annotation and its popup.
    #[serde(rename = "comment")]
    Comment(LiveId),
    /// One form field, with its widgets.
    #[serde(rename = "field")]
    Field(LiveId),
    /// One page's own content.
    #[serde(rename = "page")]
    Page(LiveId),
    /// The whole document: a document step (D511).
    #[serde(rename = "document")]
    Document,
}

/// Which entry made an object what it is: the sender's participant number and action number.
/// `Version::BASE` is the room's base file. An entry names the version each object it sets or
/// removes was at when it was made; if the object has moved on since, the entry does nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Version(pub u32, pub u64);

impl Version {
    pub const BASE: Version = Version(0, 0);
}

/// An object set to a new body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetObject {
    pub id: LiveId,
    pub base: Version,
    pub body: Body,
}

/// A new object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddObject {
    pub id: LiveId,
    pub body: Body,
}

/// An object removed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveObject {
    pub id: LiveId,
    pub base: Version,
}

/// A change to a list several people add to at once (D510): the references in `path` (keys
/// from the object `owner` down to the array) gain or lose `item`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListChange {
    pub owner: LiveId,
    pub path: Vec<Text>,
    pub op: ListOp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ListOp {
    /// Put `item` after `after` (`None`: first). An `after` no longer in the list puts it last.
    #[serde(rename = "insert")]
    Insert { item: LiveId, after: Option<LiveId> },
    /// Put `item` last: two people adding to the end of one list both add, in log order.
    #[serde(rename = "append")]
    Append { item: LiveId },
    /// Take `item` out, wherever it is.
    #[serde(rename = "remove")]
    Remove { item: LiveId },
}

/// One change.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// The sender's own counter, for their personal undo and for versions.
    pub action: u64,
    /// What it is called in the Edit menu ("Add sticky note").
    pub label: String,
    /// The targets it holds.
    pub holds: Vec<Target>,
    pub set: Vec<SetObject>,
    pub add: Vec<AddObject>,
    pub remove: Vec<RemoveObject>,
    pub lists: Vec<ListChange>,
    /// What the form calculated from this change (D516): applied with it, under no hold and
    /// whatever version it left, so the last one in the log wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived: Vec<SetObject>,
}

/// An entry of the log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Entry {
    /// A change within the targets it holds.
    #[serde(rename = "objects")]
    Objects(Change),
    /// Still editing these: the holds stay (D514).
    #[serde(rename = "keep")]
    Keep { targets: Vec<Target> },
    /// Done with these: the holds end at once.
    #[serde(rename = "release")]
    Release { targets: Vec<Target> },
    /// A document step (D511): applies only when nobody else holds anything.
    #[serde(rename = "step")]
    Step(Change),
    /// What a form's calculations derived from someone's change (D516): no hold, last wins.
    #[serde(rename = "derived")]
    Derived(Change),
}

/// Why a payload is not an entry.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EntryError {
    #[error("the entry is {0} bytes, over the limit of {MAX_ENTRY_BYTES}")]
    TooLarge(usize),
    #[error("the entry is not a pdfcraft/1 entry")]
    Malformed,
}

/// The entry in `payload`.
pub fn parse(payload: &str) -> Result<Entry, EntryError> {
    if payload.len() > MAX_ENTRY_BYTES {
        return Err(EntryError::TooLarge(payload.len()));
    }
    serde_json::from_str(payload).map_err(|_| EntryError::Malformed)
}

/// `entry` as a payload. Over [`MAX_ENTRY_BYTES`] it is refused here, before it is sent.
pub fn write(entry: &Entry) -> Result<String, EntryError> {
    // Plain data: serialising cannot fail.
    let payload = serde_json::to_string(entry).map_err(|_| EntryError::Malformed)?;
    if payload.len() > MAX_ENTRY_BYTES {
        return Err(EntryError::TooLarge(payload.len()));
    }
    Ok(payload)
}
