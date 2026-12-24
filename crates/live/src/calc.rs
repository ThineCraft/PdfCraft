//! Form calculations in a live room (D516). What a calculation derives is not part of the
//! change that set a field: two people filling two fields at once would otherwise make each
//! other's change stale through the total. One editor, the connected person of lowest rank who
//! may edit, recalculates after changes and sends what it derived; the last derived value wins.

use std::collections::BTreeSet;

use collab_live::ids::LiveId;
use pdfcraft_cos::Document;
use protocol::live::ParticipantNo;

use crate::body::{Body, encode};
use crate::entry::Change;
use crate::ids::IdTable;

/// One person in the room, as calculations need them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Person {
    pub participant: ParticipantNo,
    pub rank: u32,
    pub connected: bool,
    pub may_edit: bool,
}

/// Whether `me` is the one who recalculates: the connected person of lowest rank who may edit.
pub fn should_recalculate(me: ParticipantNo, people: &[Person]) -> bool {
    people.iter().filter(|p| p.connected && p.may_edit).min_by_key(|p| (p.rank, p.participant.0)).is_some_and(|p| p.participant == me)
}

/// The calculated fields (the form's `/CO`) and what draws them: the fields, their kids and
/// their appearance streams, as `change` leaves them over `doc`.
pub(crate) fn calculated(doc: &Document, ids: &IdTable, change: &Change) -> (BTreeSet<LiveId>, BTreeSet<LiveId>) {
    let body_of = |id: LiveId| -> Option<Body> {
        if let Some(set) = change.set.iter().find(|s| s.id == id) {
            return Some(set.body.clone());
        }
        if let Some(add) = change.add.iter().find(|a| a.id == id) {
            return Some(add.body.clone());
        }
        let r = ids.num_of(id)?;
        encode(&*doc.try_get(r.num).ok()?, ids).ok()
    };
    let entry = |body: &Body, key: &[u8]| -> Option<Body> {
        match body {
            Body::Dict(entries) | Body::Stream { dict: entries, .. } => entries.iter().find(|(k, _)| k.0 == key).map(|(_, v)| v.clone()),
            _ => None,
        }
    };
    let resolve = |body: Body| match body {
        Body::Ref(id) => body_of(id),
        other => Some(other),
    };
    let mut roots = BTreeSet::new();
    let mut objects = BTreeSet::new();
    let catalog = doc.root().and_then(|r| ids.id_of(r)).and_then(body_of);
    let order = catalog.and_then(|c| entry(&c, b"AcroForm")).and_then(resolve).and_then(|form| entry(&form, b"CO")).and_then(resolve);
    let Some(Body::Array(order)) = order else { return (roots, objects) };
    let mut fields: Vec<LiveId> = order.iter().filter_map(|b| if let Body::Ref(id) = b { Some(*id) } else { None }).collect();
    roots.extend(fields.iter().copied());
    while let Some(field) = fields.pop() {
        if !objects.insert(field) {
            continue;
        }
        let Some(body) = body_of(field) else { continue };
        if let Some(Body::Array(kids)) = entry(&body, b"Kids").and_then(resolve) {
            fields.extend(kids.iter().filter_map(|b| if let Body::Ref(id) = b { Some(*id) } else { None }));
        }
        if let Some(appearance) = entry(&body, b"AP") {
            appearances(appearance, &body_of, &mut objects, 0);
        }
    }
    (roots, objects)
}

/// The streams of an appearance dictionary (`/N`, `/R`, `/D`, each a stream or a dictionary
/// of states).
fn appearances(body: Body, body_of: &dyn Fn(LiveId) -> Option<Body>, out: &mut BTreeSet<LiveId>, depth: usize) {
    if depth > 3 {
        return;
    }
    match body {
        Body::Ref(id) => {
            if out.insert(id)
                && let Some(inner @ Body::Dict(_)) = body_of(id)
            {
                appearances(inner, body_of, out, depth + 1);
            }
        }
        Body::Dict(entries) => {
            for (_, value) in entries {
                appearances(value, body_of, out, depth + 1);
            }
        }
        _ => {}
    }
}
