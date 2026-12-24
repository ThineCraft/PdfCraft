//! What others hold, drawn on the pages: a coloured outline with the holder's initials round a
//! comment or field, a coloured frame round a page whose content someone edits (D500).

use egui::{Color32, Painter, Stroke, StrokeKind};

use crate::canvas::PageXform;

/// What kind of thing is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldWhat {
    Comment,
    Field,
    PageContent,
    Document,
}

/// Something another person holds, where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldMark {
    /// The page (from 0).
    pub page: usize,
    /// Its rectangle in PDF user space, for a comment or field.
    pub rect: Option<[f64; 4]>,
    pub name: String,
    pub initials: String,
    pub colour: Color32,
    pub what: HeldWhat,
}

impl HeldMark {
    /// What the strip says: "Ann is editing a comment on page 2".
    pub fn holder_text(&self) -> String {
        let page = self.page + 1;
        match self.what {
            HeldWhat::Comment => format!("{} is editing a comment on page {page}", self.name),
            HeldWhat::Field => format!("{} is filling in a field on page {page}", self.name),
            HeldWhat::PageContent => format!("{} is editing page {page}", self.name),
            HeldWhat::Document => format!("{} is changing the document", self.name),
        }
    }
}

/// Paints the marks on `page`, placed by `xf`.
pub fn paint_marks(painter: &Painter, xf: &PageXform, info: &pdfcraft_render::DocInfo, page: usize, marks: &[HeldMark]) {
    for mark in marks.iter().filter(|m| m.page == page) {
        let stroke = Stroke::new(2.0, mark.colour);
        match mark.rect {
            Some(rect) => {
                let on_screen = xf.user_rect_f64(info, page, rect).expand(3.0);
                painter.rect_stroke(on_screen, 3.0, stroke, StrokeKind::Outside);
                let tag = painter.layout_no_wrap(mark.initials.clone(), egui::FontId::proportional(11.0), Color32::WHITE);
                let at = on_screen.left_top() - egui::vec2(0.0, tag.size().y + 2.0);
                painter.rect_filled(egui::Rect::from_min_size(at, tag.size() + egui::vec2(6.0, 2.0)), 2.0, mark.colour);
                painter.galley(at + egui::vec2(3.0, 1.0), tag, Color32::WHITE);
            }
            // Page content: a thin frame round the page.
            None => {
                painter.rect_stroke(xf.rect, 0.0, Stroke::new(1.5, mark.colour), StrokeKind::Outside);
            }
        }
    }
}
