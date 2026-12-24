//! What each command and edit does in a live room: shared within one target, a document step,
//! local to this person, or not available while editing together (D511, D524).

use pdfcraft_engine::Edit;

/// The kind of target a shared change holds (D500).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetKind {
    /// One comment (annotation) and its popup.
    Comment,
    /// One form field and its widgets.
    Field,
    /// One page's own content.
    Page,
}

/// How a command or edit goes in a live room.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    /// Shared at once, holding the targets it changes.
    Shared(TargetKind),
    /// A document step: it applies once nobody else holds anything (D511).
    Step,
    /// Changes nothing in the document: an export, a panel, a check.
    Local,
    /// "Not available while editing together" (D524).
    Refused,
}

use Route::{Local, Refused, Shared, Step};
use TargetKind::{Comment, Field, Page};

/// Every command of the tool catalogue (`pdfcraft_engine::catalog`), with its route.
pub const ROUTES: &[(&str, Route)] = &[
    // The catalogue's tool groups open panels.
    ("accessibility", Local),
    ("actions", Local),
    ("ai", Local),
    ("certificate", Local),
    ("combine", Local),
    ("comment", Local),
    ("compare", Local),
    ("compress", Local),
    ("create", Local),
    ("edit", Local),
    ("export", Local),
    ("fill_sign", Local),
    ("form", Local),
    ("javascript", Local),
    ("measure", Local),
    ("organize", Local),
    ("print_production", Local),
    ("protect", Local),
    ("redact", Local),
    ("scan", Local),
    ("search_index", Local),
    ("stamp", Local),
    ("standards", Local),
    // Comments, links, measurements, redaction marks and Fill & Sign marks: one annotation each.
    ("comment.arrow", Shared(Comment)),
    ("comment.attach", Shared(Comment)),
    ("comment.circle", Shared(Comment)),
    ("comment.cloud", Shared(Comment)),
    ("comment.freetext", Shared(Comment)),
    ("comment.highlight", Shared(Comment)),
    ("comment.ink", Shared(Comment)),
    ("comment.line", Shared(Comment)),
    ("comment.note", Shared(Comment)),
    ("comment.square", Shared(Comment)),
    ("comment.squiggly", Shared(Comment)),
    ("comment.stamp", Shared(Comment)),
    ("comment.strikeout", Shared(Comment)),
    ("comment.underline", Shared(Comment)),
    ("edit.link", Shared(Comment)),
    ("measure.area", Shared(Comment)),
    ("measure.distance", Shared(Comment)),
    ("measure.perimeter", Shared(Comment)),
    ("redact.mark", Shared(Comment)),
    ("sign.fill.check", Shared(Comment)),
    ("sign.fill.cross", Shared(Comment)),
    ("sign.fill.date", Shared(Comment)),
    ("sign.fill.dot", Shared(Comment)),
    ("sign.fill.initials", Shared(Comment)),
    ("sign.fill.initials.change", Shared(Comment)),
    ("sign.fill.line", Shared(Comment)),
    ("sign.fill.signature", Shared(Comment)),
    ("sign.fill.signature.change", Shared(Comment)),
    ("sign.fill.text", Shared(Comment)),
    // Form fields: one field and its widgets each.
    ("form.add.button", Shared(Field)),
    ("form.add.checkbox", Shared(Field)),
    ("form.add.combo", Shared(Field)),
    ("form.add.date", Shared(Field)),
    ("form.add.image", Shared(Field)),
    ("form.add.list", Shared(Field)),
    ("form.add.radio", Shared(Field)),
    ("form.add.signature", Shared(Field)),
    ("form.add.text", Shared(Field)),
    ("form.add.text_table", Shared(Field)),
    ("form.field.properties", Shared(Field)),
    // Text and images on one page.
    ("edit.edit_text", Shared(Page)),
    ("edit.image", Shared(Page)),
    ("edit.text", Shared(Page)),
    ("ocr.correct", Shared(Page)),
    // Pages, marks on every page, tags, scripts, form-wide and whole-file changes.
    ("a11y.alt_text", Step),
    ("a11y.autotag", Step),
    ("a11y.autotag_fields", Step),
    ("a11y.reading_order", Step),
    ("a11y.tags", Step),
    ("comment.flatten", Step),
    ("edit.attach", Step),
    ("edit.background", Step),
    ("edit.background.remove", Step),
    ("edit.background.update", Step),
    ("edit.bates", Step),
    ("edit.header_footer", Step),
    ("edit.header_footer.remove", Step),
    ("edit.header_footer.update", Step),
    ("edit.watermark", Step),
    ("edit.watermark.remove", Step),
    ("edit.watermark.update", Step),
    ("form.calculation_order", Step),
    ("form.clear", Step),
    ("form.detect", Step),
    ("form.flatten", Step),
    ("form.import_data", Step),
    ("form.tab_order.column", Step),
    ("form.tab_order.row", Step),
    ("js.actions", Step),
    ("js.document", Step),
    ("measure.scale", Step),
    ("ocr.enhance", Step),
    ("ocr.enhance_camera", Step),
    ("ocr.recognize", Step),
    ("page.boxes", Step),
    ("page.combine", Step),
    ("page.crop", Step),
    ("page.delete", Step),
    ("page.duplicate", Step),
    ("page.insert", Step),
    ("page.number", Step),
    ("page.organize", Step),
    ("page.replace", Step),
    ("page.reverse", Step),
    ("page.rotate", Step),
    ("page.transitions", Step),
    ("prepress.convert_colors", Step),
    ("prepress.hairlines", Step),
    ("prepress.marks", Step),
    ("protect.remove_hidden", Step),
    ("redact.pages", Step),
    ("redact.sanitize", Step),
    ("redact.search", Step),
    // Reading, checking and making other files.
    ("a11y.check", Local),
    ("a11y.find_untagged", Local),
    ("a11y.reading_options", Local),
    ("a11y.report", Local),
    ("ai.ask", Local),
    ("ai.summary", Local),
    ("ai.translate", Local),
    ("comment.list", Local),
    ("create.blank", Local),
    ("create.clipboard", Local),
    ("create.file", Local),
    ("create.images", Local),
    ("create.multiple", Local),
    ("create.multiple_separate", Local),
    ("doc.compare", Local),
    ("edit.bates_files", Local),
    ("export.all_images", Local),
    ("export.docx", Local),
    ("export.html", Local),
    ("export.image", Local),
    ("export.pptx", Local),
    ("export.ps", Local),
    ("export.rtf", Local),
    ("export.text", Local),
    ("export.xlsx", Local),
    ("form.export_data", Local),
    ("form.fields", Local),
    ("measure.export", Local),
    ("measure.geo", Local),
    ("measure.info", Local),
    ("measure.snap", Local),
    ("ocr.recognize_batch", Local),
    ("optimize.audit", Local),
    ("page.extract", Local),
    ("page.split", Local),
    ("preflight.run", Local),
    ("prepress.output_preview", Local),
    ("protect.properties", Local),
    ("redact.properties", Local),
    ("search.index", Local),
    ("sign.validate", Local),
    // Signing, protection, conversion to a standard, rewriting the whole file and scripts typed
    // at a console change the file in ways a room cannot share (D524).
    ("actions.archive", Refused),
    ("actions.distribution", Refused),
    ("actions.make_accessible", Refused),
    ("actions.optimize_scans", Refused),
    ("actions.wizard", Refused),
    ("js.console", Refused),
    ("optimize.advanced", Refused),
    ("optimize.reduce", Refused),
    ("protect.certificate", Refused),
    ("protect.password", Refused),
    ("protect.remove", Refused),
    ("sign.certify", Refused),
    ("sign.certify_invisible", Refused),
    ("sign.digital", Refused),
    ("sign.timestamp", Refused),
    ("standards.pdfa", Refused),
    ("standards.pdfua", Refused),
    ("standards.pdfx", Refused),
];

/// The route of command `id`. A command not in [`ROUTES`] is refused: a new command is not shared
/// until someone decides how.
pub fn route(id: &str) -> Route {
    ROUTES.iter().find(|(listed, _)| *listed == id).map_or(Refused, |(_, route)| *route)
}

/// The route of an edit the engine is asked to make: the check every change passes before it is
/// sent, whichever command made it. The change itself then says which targets it holds.
pub fn route_edit(edit: &Edit) -> Route {
    match edit {
        Edit::AddMeasurement(..)
        | Edit::AddAnnotation(..)
        | Edit::AddCustomStamp { .. }
        | Edit::DeleteAnnotation { .. }
        | Edit::SetAnnotationContents { .. }
        | Edit::ReplyToAnnotation { .. }
        | Edit::SetAnnotationStatus { .. }
        | Edit::EraseInk { .. }
        | Edit::ReplaceText { .. }
        | Edit::MarkAnnotation { .. }
        | Edit::LockAnnotation { .. }
        | Edit::MoveAnnotation { .. }
        | Edit::ReshapeAnnotation { .. }
        | Edit::SetAnnotationPopup { .. }
        | Edit::SetMarkupRange { .. }
        | Edit::ResizeAnnotation { .. }
        | Edit::StyleAnnotation { .. }
        | Edit::FillAnnotation { .. }
        | Edit::PartOpacity { .. }
        | Edit::FontSizeAnnotation { .. }
        | Edit::BorderColorAnnotation { .. }
        | Edit::BorderShapeAnnotation { .. }
        | Edit::SetAnnotationInfo { .. }
        | Edit::AddLink { .. }
        | Edit::SetLink { .. }
        | Edit::DeleteLink { .. } => Shared(Comment),
        Edit::SetFieldValue { .. }
        | Edit::AddField { .. }
        | Edit::SetFieldProps { .. }
        | Edit::SetFieldImage { .. }
        | Edit::SetFieldImageTarget { .. }
        | Edit::DuplicateField { .. }
        | Edit::PasteField { .. }
        | Edit::CopyField { .. }
        | Edit::DeleteField { .. }
        | Edit::DeleteWidget { .. }
        | Edit::SetFieldScript { .. } => Shared(Field),
        Edit::EditTextLine { .. }
        | Edit::EditTextBlock { .. }
        | Edit::EditPageImage { .. }
        | Edit::MoveObjects { .. }
        | Edit::DeleteObjects { .. }
        | Edit::AddText { .. }
        | Edit::AddImage { .. }
        | Edit::UpdateContent { .. }
        | Edit::DeleteContent { .. }
        | Edit::ReplaceImage { .. }
        | Edit::PasteContent { .. }
        | Edit::PasteObjects { .. }
        | Edit::LayoutTableToBlocks { .. } => Shared(Page),
        Edit::ConvertPdfA { .. }
        | Edit::RemoveStandardId { .. }
        | Edit::XfaToStatic
        | Edit::Protect { .. }
        | Edit::RemoveProtection
        | Edit::ApplyScriptChanges { .. }
        | Edit::XfaEvent { .. } => Refused,
        Edit::Batch { edits, .. } => {
            let routes: Vec<Route> = edits.iter().map(route_edit).collect();
            if routes.contains(&Refused) {
                Refused
            } else if let Some(first) = routes.first()
                && routes.iter().all(|r| r == first)
            {
                *first
            } else {
                Step
            }
        }
        // Everything else changes pages, the outline, tags, scripts, marks on every page or the
        // whole file.
        _ => Step,
    }
}
