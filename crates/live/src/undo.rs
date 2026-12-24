//! Each person's own Undo (D517): it takes back only what that person changed, as it was
//! before, and leaves whatever someone else has changed since, or holds.

use std::collections::VecDeque;

use collab_live::ids::LiveId;

use crate::apply::Versions;
use crate::body::Body;
use crate::entry::{Change, ListChange, ListOp, SetObject, Target, Version};
use crate::holds::Holds;

/// The most actions one person can undo.
pub const MAX_ACTIONS: usize = 100;
/// The most data the kept actions may hold.
pub const MAX_BYTES: usize = 128 * 1024 * 1024;

/// What an Undo or Redo takes back, and what it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoReport {
    /// Objects put back as they were.
    pub restored: usize,
    /// Objects someone else changed since: they stay as they are.
    pub left: usize,
}

/// One action of this person's, as applied: how to put it back.
#[derive(Clone, Debug)]
pub(crate) struct Done {
    pub(crate) label: String,
    pub(crate) step: bool,
    /// The version the action gave the objects it set and added.
    pub(crate) version: Version,
    pub(crate) targets: Vec<Target>,
    /// The objects it set: each with the version and body it had before.
    pub(crate) sets: Vec<(LiveId, Version, Body)>,
    pub(crate) adds: Vec<LiveId>,
    pub(crate) lists: Vec<ListChange>,
    pub(crate) bytes: usize,
}

/// What kind of action an own change was, so its record goes to the right list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    New,
    Undo,
    Redo,
}

/// A planned Undo or Redo.
pub(crate) enum Plan {
    Nothing,
    /// Nothing can go back now: someone else holds what it touched, or changed all of it.
    Refused {
        left: usize,
        keep: bool,
    },
    Ready {
        change: Change,
        report: UndoReport,
        step: bool,
    },
}

/// One person's Undo and Redo lists.
#[derive(Default)]
pub struct PersonalHistory {
    undo: VecDeque<Done>,
    redo: Vec<Done>,
    bytes: usize,
}

impl PersonalHistory {
    /// An own change was applied.
    pub(crate) fn record(&mut self, done: Done, kind: Kind) {
        match kind {
            Kind::New => {
                self.redo.clear();
                self.push_undo(done);
            }
            Kind::Undo => self.redo.push(done),
            Kind::Redo => self.push_undo(done),
        }
        self.bytes = self.undo.iter().chain(&self.redo).map(|d| d.bytes).sum();
    }

    fn push_undo(&mut self, done: Done) {
        self.undo.push_back(done);
        while self.undo.len() > MAX_ACTIONS || self.undo.iter().map(|d| d.bytes).sum::<usize>() > MAX_BYTES {
            self.undo.pop_front();
        }
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The change that undoes (or with `redo`, redoes) the last action, as `me` sees the room.
    pub(crate) fn plan(&mut self, redo: bool, versions: &Versions, holds: &Holds, me: (u32, u32), at_ms: i64, action: u64) -> Plan {
        let last = if redo { self.redo.last() } else { self.undo.back() };
        let Some(done) = last else { return Plan::Nothing };
        let plan = plan_for(done, versions, holds, me, at_ms, action, redo);
        let pop = match &plan {
            Plan::Ready { .. } => true,
            Plan::Refused { keep, .. } => !keep,
            Plan::Nothing => false,
        };
        if pop {
            if redo {
                self.redo.pop();
            } else {
                self.undo.pop_back();
            }
        }
        plan
    }
}

fn plan_for(done: &Done, versions: &Versions, holds: &Holds, me: (u32, u32), at_ms: i64, action: u64, redo: bool) -> Plan {
    let count = done.sets.len() + done.adds.len();
    // What someone else is editing is theirs until they let it go (D517).
    let held = done.targets.iter().any(|t| holds.holder(t, at_ms).is_some_and(|h| h.participant.0 != me.0 && h.rank != me.1));
    if held {
        return Plan::Refused { left: count.max(1), keep: true };
    }
    let mine = |id: &LiveId| !versions.removed(*id) && versions.of(*id) == done.version;
    let mut change =
        Change { action, label: format!("{} {}", if redo { "Redo" } else { "Undo" }, done.label), holds: done.targets.clone(), ..Change::default() };
    let mut left = 0;
    for (id, _, body) in &done.sets {
        if mine(id) {
            change.set.push(SetObject { id: *id, base: done.version, body: body.clone() });
        } else {
            left += 1;
        }
    }
    // What the action added leaves its list and stays, unlinked, so a Redo can put it back
    // (review I4): a removed identity could never come back.
    let mut taken_out = 0;
    for id in &done.adds {
        if mine(id) {
            taken_out += 1;
        } else {
            left += 1;
        }
    }
    // A step is one piece: it goes back whole or not at all.
    if done.step && left > 0 {
        return Plan::Refused { left, keep: false };
    }
    let kept: Vec<LiveId> = done.adds.iter().copied().filter(|id| !mine(id)).collect();
    for list in done.lists.iter().rev() {
        let op = match &list.op {
            ListOp::Insert { item, .. } | ListOp::Append { item } if !kept.contains(item) => ListOp::Remove { item: *item },
            ListOp::Remove { item } if !versions.removed(*item) => ListOp::Append { item: *item },
            _ => continue,
        };
        change.lists.push(ListChange { owner: list.owner, path: list.path.clone(), op });
    }
    let restored = change.set.len() + taken_out;
    if restored == 0 && change.lists.is_empty() {
        return Plan::Refused { left: left.max(1), keep: false };
    }
    Plan::Ready { change, report: UndoReport { restored, left }, step: done.step }
}
