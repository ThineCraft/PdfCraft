//! PdfCraft in a ShareCraft live room, where several people edit one PDF at once.
//!
//! Every object of the PDF has a lasting identity ([`ids`]) that does not change when object
//! numbers do, and a canonical body ([`body`]) that names other objects by identity, so an
//! editor can send the objects an edit changed and every other editor can apply them.

pub mod apply;
pub mod body;
pub mod calc;
pub mod checkpoint;
pub mod diff;
pub mod editor;
pub mod entry;
pub mod holds;
pub mod host;
pub mod ids;
pub mod lists;
pub mod media;
pub mod routes;
pub mod seat;
pub mod undo;

/// This build's name in a live join, set by the build script: a room admits only editors naming
/// the same one.
pub const ENGINE_ID: &str = env!("PDFCRAFT_ENGINE_ID");
