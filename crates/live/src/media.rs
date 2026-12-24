//! Live media: stream data over [`INLINE_STREAM_MAX`] travels beside an entry, by its SHA-256
//! (D520). An editor applies a change whose media it has not fetched yet with a placeholder
//! (an empty stream that names the media), and fills it in when the media arrives; until then
//! it writes no checkpoint.
//!
//! [`INLINE_STREAM_MAX`]: crate::body::INLINE_STREAM_MAX

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

use crate::body::{MediaSource, sha256};
use crate::entry::Change;

/// The most data one piece of live media may hold (D520).
pub const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;

/// Live media this editor has: what it sent, and what it fetched.
#[derive(Default)]
pub struct MediaStore {
    have: HashMap<[u8; 32], Vec<u8>>,
    /// Asked for while applying and not here: the placeholders shown.
    missing: RefCell<BTreeSet<[u8; 32]>>,
}

impl MediaStore {
    /// The media `change` names that this store does not have.
    pub fn needed(&self, change: &Change) -> Vec<[u8; 32]> {
        let mut out: Vec<[u8; 32]> = change
            .set
            .iter()
            .flat_map(|s| s.body.media())
            .chain(change.add.iter().flat_map(|a| a.body.media()))
            .filter(|hash| !self.have(hash))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn have(&self, sha256: &[u8; 32]) -> bool {
        self.have.contains_key(sha256)
    }

    pub fn bytes(&self, sha256: &[u8; 32]) -> Option<Vec<u8>> {
        self.have.get(sha256).cloned()
    }

    /// Keep `bytes`; their SHA-256.
    pub fn insert(&mut self, bytes: Vec<u8>) -> [u8; 32] {
        let hash = sha256(&bytes);
        self.missing.get_mut().remove(&hash);
        self.have.insert(hash, bytes);
        hash
    }

    /// The media placeholders stand for.
    pub fn missing(&self) -> Vec<[u8; 32]> {
        self.missing.borrow().iter().copied().collect()
    }

    pub(crate) fn set_missing(&mut self, missing: &[[u8; 32]]) {
        *self.missing.get_mut() = missing.iter().copied().collect();
    }
}

impl MediaSource for MediaStore {
    fn media(&self, sha256: &[u8; 32]) -> Option<Vec<u8>> {
        let found = self.have.get(sha256).cloned();
        if found.is_none() {
            self.missing.borrow_mut().insert(*sha256);
        }
        found
    }

    fn placeholders(&self) -> bool {
        true
    }
}
