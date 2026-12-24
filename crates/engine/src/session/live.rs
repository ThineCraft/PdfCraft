//! The session's side of a live room: see [`crate::live_hooks`].

use std::sync::{Arc, Mutex};

use pdfcraft_cos::{ObjRef, Object};

use super::editing::{discard_edit_callbacks, run_checked_edit, take_xfa_output};
use super::{DocId, Edit, EditError, Session, guard};
use crate::live_hooks::{ChangedObjects, LIVE_ONLY, RefreshScope, StampSource};

impl Session {
    /// Let only the live room change document `id` (`on`): edits, undo, scripts and signing made
    /// straight on the session are refused with [`LIVE_ONLY`], while the room's own paths
    /// ([`Session::run_for_live`], [`Session::apply_objects`]) go on. Without this, a screen path
    /// that commits directly would change one person's copy and nobody else's.
    pub fn set_live_only(&mut self, id: DocId, on: bool) {
        self.live.entry(id).or_default().only = on;
    }

    /// `Err` when document `id` takes changes only from its live room.
    pub(crate) fn live_refuses(&self, id: DocId) -> Result<(), EditError> {
        if self.live.get(&id).is_some_and(|l| l.only) { Err(EditError::ReadOnly(LIVE_ONLY.to_owned())) } else { Ok(()) }
    }

    /// Take the dates and annotation names of document `id`'s edits from `source` (a live
    /// room's log) instead of this machine's clock and generator.
    pub fn set_stamp_source(&mut self, id: DocId, source: Box<dyn StampSource>) {
        self.live.entry(id).or_default().stamps = Some(Arc::new(Mutex::new(source)));
    }

    /// Turn snapshot undo of document `id` off (`on`) or back on. In a live room a snapshot
    /// would take back other people's work, so none is kept, and those already kept go.
    pub fn set_live_undo(&mut self, id: DocId, on: bool) {
        self.live.entry(id).or_default().undo_off = on;
        if on
            && let Ok(doc) = self.doc_mut(id)
            && let Some(editor) = doc.editor.as_mut()
        {
            editor.undo.clear();
            editor.redo.clear();
        }
    }

    /// Run `edit` on a copy of document `id` and say which objects it changed, keeping none of
    /// it: the change comes back through [`Session::apply_objects`] once the room has ordered
    /// it. What the edit's scripts said and its notices are kept.
    pub fn run_for_live(&mut self, id: DocId, edit: Edit) -> Result<ChangedObjects, EditError> {
        let label = edit.label();
        let Some(mut begun) = self.begin_edit(id, edit)? else { return Ok(ChangedObjects::none(label)) };
        let checked = run_checked_edit(&mut begun.next, &begun.edit, &mut begun.cx);
        let Some(settled) = self.settle_edit(id, begun, checked)? else { return Ok(ChangedObjects::none(label)) };
        let doc = self.doc_mut(id)?;
        let reason = doc.read_only_reason.clone().unwrap_or_default();
        let editor = doc.editor.as_ref().ok_or(EditError::ReadOnly(reason))?;
        let changes = ChangedObjects::between(&editor.cos, &settled.next, settled.label).inspect_err(|_| discard_edit_callbacks(&settled.cx))?;
        doc.edit_notices = settled.notices;
        if let Some(js) = settled.cx.js {
            doc.js_output.append(js.output);
        }
        take_xfa_output(doc, settled.cx.xfa_out, settled.cx.xfa_ran_away);
        Ok(changes)
    }

    /// Set the objects `set` and remove those in `remove` in document `id`, as one change from
    /// the live room, and read again what `scope` says they can have changed. No undo snapshot
    /// is kept, and those kept before go: undoing one would take the change away again. If the
    /// result cannot be shown, the document is left as it was.
    pub fn apply_objects(&mut self, id: DocId, set: Vec<(ObjRef, Object)>, remove: Vec<ObjRef>, scope: RefreshScope) -> Result<(), EditError> {
        let mut next = self.live_snapshot(id).ok_or_else(|| self.read_only(id))?;
        for (reference, object) in set {
            next.set(reference, object);
        }
        for reference in remove {
            next.free(reference);
        }
        self.live_restore(id, next, scope)
    }

    /// A copy of document `id`'s objects, to go back to with [`Session::live_restore`] (cheap:
    /// unchanged objects are shared). `None`: the document is not open for editing.
    pub fn live_snapshot(&self, id: DocId) -> Option<pdfcraft_cos::Document> {
        self.get(id)?.editor.as_ref().map(|e| e.cos.clone())
    }

    /// Make `objects` document `id`'s objects (a copy [`Session::live_snapshot`] took, or one
    /// with a change from the room applied), and read again what `scope` says can have changed.
    /// No undo snapshot is kept, and those kept before go. If the result cannot be shown, the
    /// document is left as it was.
    pub fn live_restore(&mut self, id: DocId, objects: pdfcraft_cos::Document, scope: RefreshScope) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        let reason = doc.read_only_reason.clone().unwrap_or_default();
        let editor = doc.editor.as_mut().ok_or(EditError::ReadOnly(reason))?;
        let previous = std::mem::replace(&mut editor.cos, objects);
        let scope = scope.scope();
        let refreshed = guard(|| Self::refresh_scoped(doc, scope)).unwrap_or_else(|m| Err(EditError::Reopen(m)));
        if let Err(e) = refreshed {
            if let Some(editor) = doc.editor.as_mut() {
                editor.cos = previous;
            }
            if !matches!(guard(|| Self::refresh(doc)), Ok(Ok(()))) {
                Self::show_released(doc);
            }
            return Err(e);
        }
        if let Some(editor) = doc.editor.as_mut() {
            editor.undo.clear();
            editor.redo.clear();
        }
        Self::sync_dirty(doc);
        if let Ok(mut runtime) = doc.js_runtime.lock() {
            runtime.sync_field_ids(doc.form.iter().map(|f| crate::js::field_object_id(f.obj)));
        }
        doc.edit_notices.clear();
        doc.generation += 1;
        Ok(())
    }

    /// A number past every object document `id` holds or has changed: where numbers for objects
    /// added from the room start.
    pub fn next_object_number(&self, id: DocId) -> u32 {
        let Some(cos) = self.get(id).and_then(|d| d.editor.as_ref()).map(|e| &e.cos) else { return 1 };
        let held = cos.object_numbers().last().copied().unwrap_or(0);
        let changed = cos.modified_objects().last().copied().unwrap_or(0);
        held.max(changed).saturating_add(1)
    }

    /// Why document `id` can't be changed: not open, or open read-only.
    fn read_only(&self, id: DocId) -> EditError {
        match self.get(id) {
            None => EditError::NoDocument,
            Some(doc) => EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()),
        }
    }

    /// The live room's time for document `id`'s edits, when it is in one.
    pub(crate) fn live_now(&self, id: DocId) -> Option<i64> {
        let stamps = self.live.get(&id)?.stamps.as_ref()?;
        stamps.lock().ok().map(|s| s.now().0)
    }

    /// The live room's stamp source for document `id`, for an edit to take its names from.
    pub(crate) fn live_stamps(&self, id: DocId) -> Option<crate::live_hooks::SharedStamps> {
        self.live.get(&id)?.stamps.clone()
    }

    /// Snapshot undo of document `id` is off ([`Session::set_live_undo`]).
    pub(crate) fn live_undo_off(&self, id: DocId) -> bool {
        self.live.get(&id).is_some_and(|l| l.undo_off)
    }
}
