//! PdfCraft in a ShareCraft live room, where several people edit one PDF at once.
//!
//! Every object of the PDF has a lasting identity ([`ids`]) that does not change when object
//! numbers do, and a canonical body ([`body`]) that names other objects by identity, so an
//! editor can send the objects an edit changed and every other editor can apply them.

pub mod body;
pub mod ids;
