//! Lasting identities of PDF objects.
//!
//! An object of the room's base PDF is named `LiveId(0, n)` after its object number `n` there.
//! An object someone adds is named by an id they made ([`collab_live::ids::IdMaker`]), and each
//! editor gives it an object number when the change that adds it is applied, in log order, so
//! the numbers agree on every editor. An identity never changes when numbers do (a full
//! rewrite renumbers the file; the room keeps naming objects the same way).

use std::collections::BTreeMap;

use collab_live::ids::LiveId;
use pdfcraft_cos::{Document, ObjRef};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Identities and the object numbers they have in this editor's copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdTable {
    /// Past the base's highest object number (or its `/Size`): a number below it that no added
    /// object has is a base object's.
    base_end: u32,
    /// Base objects whose generation is not 0.
    generations: BTreeMap<u32, u16>,
    /// Added objects: identity to number, and back.
    added: BTreeMap<LiveId, u32>,
    numbers: BTreeMap<u32, LiveId>,
}

/// Why identity data was refused.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum IdError {
    #[error("the identity data can't be read")]
    Malformed,
    #[error("the identity data is inconsistent: {0}")]
    Invalid(&'static str),
}

/// The identity data as stored in a checkpoint's session data: lists, not maps, because JSON
/// map keys are strings.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Stored {
    base_end: u32,
    generations: Vec<(u32, u16)>,
    added: Vec<(LiveId, u32)>,
}

impl IdTable {
    /// The identities of `base`, the PDF a room starts from: every object `(0, number)`.
    pub fn from_base(base: &Document) -> Self {
        let numbers = base.object_numbers();
        let highest = numbers.last().copied().map_or(0, |n| n.saturating_add(1));
        let size = base.trailer().int(b"Size").and_then(|s| u32::try_from(s).ok()).unwrap_or(0);
        let generations = numbers.iter().filter(|&&n| base.generation(n) != 0).map(|&n| (n, base.generation(n))).collect();
        Self { base_end: highest.max(size), generations, added: BTreeMap::new(), numbers: BTreeMap::new() }
    }

    /// The identity of the object `reference` names, if it has one.
    pub fn id_of(&self, reference: ObjRef) -> Option<LiveId> {
        if let Some(id) = self.numbers.get(&reference.num) {
            return Some(*id);
        }
        (reference.num < self.base_end).then_some(LiveId(0, reference.num))
    }

    /// The reference this editor's copy has for `id`.
    pub fn num_of(&self, id: LiveId) -> Option<ObjRef> {
        if let Some(&num) = self.added.get(&id) {
            return Some(ObjRef::new(num, 0));
        }
        if id.0 == 0 {
            let num = id.1;
            return (num < self.base_end && !self.numbers.contains_key(&num))
                .then(|| ObjRef::new(num, self.generations.get(&num).copied().unwrap_or(0)));
        }
        None
    }

    /// The identities after a full rewrite renumbered the file: `moved` gives each object's new
    /// number by its old one. Every identity is then held by number, base ones included; an
    /// object the rewrite left out has no number any more.
    pub fn renumbered(&self, moved: &BTreeMap<u32, u32>) -> Self {
        let mut table = Self::default();
        for (&old, &new) in moved {
            let generation = self.generations.get(&old).copied().unwrap_or(0);
            if let Some(id) = self.id_of(ObjRef::new(old, generation)) {
                table.added.insert(id, new);
                table.numbers.insert(new, id);
            }
        }
        table
    }

    /// Give the added object `id` the number `next_number` (the engine's next free one), as its
    /// change is applied; an identity that already has a number keeps it.
    pub fn assign(&mut self, id: LiveId, next_number: u32) -> ObjRef {
        if let Some(&num) = self.added.get(&id) {
            return ObjRef::new(num, 0);
        }
        self.added.insert(id, next_number);
        self.numbers.insert(next_number, id);
        ObjRef::new(next_number, 0)
    }

    /// The identities added since the base, for a checkpoint's session data.
    pub fn to_session_data(&self) -> Vec<u8> {
        // Integers and lists only: serialising cannot fail.
        serde_json::to_vec(&self.stored()).unwrap_or_default()
    }

    /// Identity data written by [`Self::to_session_data`], checked.
    pub fn from_session_data(data: &[u8]) -> Result<Self, IdError> {
        let stored: Stored = serde_json::from_slice(data).map_err(|_| IdError::Malformed)?;
        Self::from_stored(stored)
    }

    pub(crate) fn stored(&self) -> Stored {
        Stored {
            base_end: self.base_end,
            generations: self.generations.iter().map(|(n, g)| (*n, *g)).collect(),
            added: self.added.iter().map(|(id, n)| (*id, *n)).collect(),
        }
    }

    pub(crate) fn from_stored(stored: Stored) -> Result<Self, IdError> {
        let mut table = Self { base_end: stored.base_end, ..Self::default() };
        for (num, generation) in stored.generations {
            if num >= table.base_end || generation == 0 || table.generations.insert(num, generation).is_some() {
                return Err(IdError::Invalid("a base generation is out of place"));
            }
        }
        for (id, num) in stored.added {
            if id.0 == 0 && id.1 < table.base_end {
                return Err(IdError::Invalid("a base object is given a number of its own"));
            }
            if table.added.insert(id, num).is_some() || table.numbers.insert(num, id).is_some() {
                return Err(IdError::Invalid("an identity or number is given twice"));
            }
        }
        Ok(table)
    }
}

/// The `/NM` of a comment made in a live room: from the document and the comment's identity,
/// never from the clock, so two people commenting in the same second get different names.
/// Participant numbers never repeat within a document, so neither do the names.
pub fn comment_name(document: &str, id: LiveId) -> String {
    format!("pc-{document}-{}-{}", id.0, id.1)
}
