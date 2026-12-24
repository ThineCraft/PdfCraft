//! Who is editing what (D500, D512–D514): the first change to a comment, field or page holds it
//! for that person; others' changes to it do nothing until the hold ends, except in a race, which
//! the lower rank wins. Everything here is judged from the log (positions, server stamps, ranks),
//! so every editor judges alike.

use std::collections::BTreeMap;

use collab_core::ids::Seq;
use protocol::live::ParticipantNo;

use crate::entry::Target;

/// Two changes to one target within this much log time, neither having seen the other, race.
pub const RACE_WINDOW_MS: i64 = 2_000;
/// A hold with no change or keep for this much log time is free.
pub const STALE_MS: i64 = 30_000;
/// A person still editing a target says so this often, so the hold stays.
pub const KEEP_EVERY_MS: i64 = 10_000;
/// A person who stops editing a target lets it go after this long.
pub const IDLE_RELEASE_MS: i64 = 10_000;

/// Who sent a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sender {
    pub participant: ParticipantNo,
    /// The lowest participant number the same person has had in the session (D501).
    pub rank: u32,
}

/// A person's hold on a target.
#[derive(Clone, PartialEq, Eq)]
pub struct Holder {
    pub participant: ParticipantNo,
    pub rank: u32,
    /// The log position of the change that took it.
    pub since: Seq,
    /// When it was taken, in log time.
    pub at_ms: i64,
    /// When the holder last changed the target or kept it.
    pub last_ms: i64,
    /// What the holder typed last, offered back to them if they lose a race.
    pub kept_text: Option<String>,
}

/// People's text stays out of logs.
impl std::fmt::Debug for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Holder")
            .field("participant", &self.participant.0)
            .field("rank", &self.rank)
            .field("since", &self.since.0)
            .field("at_ms", &self.at_ms)
            .field("last_ms", &self.last_ms)
            .finish()
    }
}

/// What a change to one target meets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nobody holds it (or the hold went stale).
    Free,
    /// The sender holds it already (the same person, whatever participant number they have now).
    Yours,
    /// Someone holds it, but took it within the race window without the sender having seen it,
    /// and the sender's rank is lower: the sender wins and `loser`'s change is overwritten.
    RaceWon { loser: Holder },
    /// Someone else holds it.
    Held { by: Holder },
}

/// The holds in force.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holds {
    pub(crate) held: BTreeMap<Target, Holder>,
}

impl Holds {
    /// What a change to `target` from `sender`, who had seen the log up to `seen`, meets at log
    /// time `at_ms`.
    pub fn judge(&self, target: &Target, sender: &Sender, seen: Seq, at_ms: i64) -> Verdict {
        let Some(holder) = self.live_holder(target, at_ms) else { return Verdict::Free };
        if holder.participant == sender.participant || holder.rank == sender.rank {
            return Verdict::Yours;
        }
        let raced = seen < holder.since && at_ms - holder.at_ms <= RACE_WINDOW_MS;
        if raced && sender.rank < holder.rank {
            return Verdict::RaceWon { loser: holder.clone() };
        }
        Verdict::Held { by: holder.clone() }
    }

    /// The people whose holds keep a document step from `sender` waiting (D511).
    pub fn step_blocked_by(&self, sender: &Sender, at_ms: i64) -> Vec<Holder> {
        let mut by: Vec<Holder> = Vec::new();
        for holder in self.held.values() {
            let mine = holder.participant == sender.participant || holder.rank == sender.rank;
            if !mine && at_ms - holder.last_ms < STALE_MS && !by.iter().any(|h| h.participant == holder.participant) {
                by.push(holder.clone());
            }
        }
        by
    }

    /// The hold on `target`, if any, at log time `at_ms`.
    pub fn holder(&self, target: &Target, at_ms: i64) -> Option<&Holder> {
        self.live_holder(target, at_ms)
    }

    fn live_holder(&self, target: &Target, at_ms: i64) -> Option<&Holder> {
        self.held.get(target).filter(|h| at_ms - h.last_ms < STALE_MS)
    }

    /// `sender` changed `target` at log position `seq`, time `at_ms`: they hold it now.
    pub fn take(&mut self, target: Target, sender: &Sender, seq: Seq, at_ms: i64, kept_text: Option<String>) {
        let fresh = Holder { participant: sender.participant, rank: sender.rank, since: seq, at_ms, last_ms: at_ms, kept_text: kept_text.clone() };
        match self.held.get_mut(&target) {
            Some(holder) if at_ms - holder.last_ms < STALE_MS && (holder.participant == sender.participant || holder.rank == sender.rank) => {
                holder.participant = sender.participant;
                holder.last_ms = at_ms;
                holder.kept_text = kept_text;
            }
            _ => {
                self.held.insert(target, fresh);
            }
        }
    }

    /// `sender` is still editing `targets`: their holds stay.
    pub fn keep(&mut self, targets: &[Target], sender: &Sender, at_ms: i64) {
        for target in targets {
            if let Some(holder) = self.held.get_mut(target)
                && (holder.participant == sender.participant || holder.rank == sender.rank)
            {
                holder.last_ms = holder.last_ms.max(at_ms);
            }
        }
    }

    /// `sender` is done with `targets`: their holds end at once.
    pub fn release(&mut self, targets: &[Target], sender: &Sender) {
        self.held.retain(|target, holder| !(targets.contains(target) && (holder.participant == sender.participant || holder.rank == sender.rank)));
    }

    /// Every hold in force at log time `at_ms`.
    pub fn all(&self, at_ms: i64) -> impl Iterator<Item = (&Target, &Holder)> {
        self.held.iter().filter(move |(_, h)| at_ms - h.last_ms < STALE_MS)
    }
}
