//! PDFs for the tests, made here or by the engine: no binary fixtures.

use std::collections::HashMap;
use std::sync::Arc;

use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString, SaveOptions, Stream, write_full};
use pdfcraft_engine::{Edit, NewAnnotation, NoteIcon, Session, Shape, Style};
use pdfcraft_live::body::{INLINE_STREAM_MAX, MediaSource, sha256};

pub fn dict<const N: usize>(entries: [(&str, Object); N]) -> Dict {
    let mut out = Dict::new();
    for (key, value) in entries {
        out.set(key.as_bytes().to_vec(), value);
    }
    out
}

/// A sticky note on `page` (0-based).
pub fn note(page: usize, text: &str) -> Edit {
    let shape = Shape::Note { at: [50.0, 50.0], icon: NoteIcon::Comment };
    let style = Style::default_for(&shape);
    Edit::AddAnnotation(NewAnnotation { page, style, shape, contents: text.into(), author: "Ann".into() })
}

/// Add a page with `extra` entries to `doc`'s page tree (which then holds only it).
pub fn one_page(doc: &mut Document, extra: Dict) -> ObjRef {
    let pages = doc.get(doc.root().unwrap()).as_dict().unwrap().reference(b"Pages").unwrap();
    let mut page = dict([
        ("Type", Object::name("Page")),
        ("Parent", Object::Ref(pages)),
        ("MediaBox", Object::Array([0, 0, 612, 792].map(Object::Int).to_vec())),
    ]);
    for (key, value) in extra.iter() {
        page.set(key.clone(), value.clone());
    }
    let page = doc.add(page);
    doc.set(pages, dict([("Type", Object::name("Pages")), ("Kids", Object::Array(vec![Object::Ref(page)])), ("Count", Object::Int(1))]));
    page
}

/// A one-page PDF whose content stream is `len` bytes.
pub fn large_stream(len: usize) -> Arc<Vec<u8>> {
    let mut doc = Document::new_empty();
    let mut body = b"% filler\n".repeat(len / 9 + 1);
    body.truncate(len);
    let content = doc.add(Object::Stream(Stream::from_raw(Dict::new(), body)));
    one_page(&mut doc, dict([("Contents", Object::Ref(content))]));
    Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())
}

/// A one-page PDF with three comments: one without `/NM`, two sharing one.
pub fn named_comments() -> Arc<Vec<u8>> {
    let mut doc = Document::new_empty();
    let annot = |name: Option<&str>| {
        let mut d = dict([
            ("Type", Object::name("Annot")),
            ("Subtype", Object::name("Text")),
            ("Rect", Object::Array([10, 10, 30, 30].map(Object::Int).to_vec())),
        ]);
        if let Some(name) = name {
            d.set(b"NM".to_vec(), Object::String(PdfString::text(name)));
        }
        d
    };
    let refs: Vec<Object> = [None, Some("same"), Some("same")].into_iter().map(|n| Object::Ref(doc.add(annot(n)))).collect();
    one_page(&mut doc, dict([("Annots", Object::Array(refs))]));
    Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())
}

/// The documents every object of which must round-trip: blank pages, text, comments, a large
/// stream and comments with clashing names.
pub fn corpus() -> Vec<(&'static str, Arc<Vec<u8>>)> {
    let maker = Session::new().with_clock(|| 1_700_000_000);
    let blank = maker.create_blank(612.0, 792.0, 3).unwrap();
    let text = maker.create_from_text("Minutes", &"The meeting began at nine and ended at noon. ".repeat(400)).unwrap();
    let mut session = Session::new().with_clock(|| 1_700_000_000);
    let id = session.open_new("commented.pdf", blank.clone()).unwrap();
    for (page, words) in [(0, "First"), (1, "Second"), (2, "Third")] {
        session.apply(id, note(page, words)).unwrap();
    }
    let commented = session.save_bytes(id).unwrap();
    vec![("blank", blank), ("text", text), ("commented", commented), ("large stream", large_stream(60 * 1024)), ("named comments", named_comments())]
}

/// Live media kept in memory, by SHA-256.
#[derive(Default)]
pub struct Media(pub HashMap<[u8; 32], Vec<u8>>);

impl Media {
    /// Keep `object`'s stream data if it is too large to travel inline.
    pub fn keep(&mut self, object: &Object) {
        if let Object::Stream(stream) = object
            && stream.raw.len() > INLINE_STREAM_MAX
        {
            self.0.insert(sha256(&stream.raw), stream.raw.to_vec());
        }
    }
}

impl MediaSource for Media {
    fn media(&self, sha256: &[u8; 32]) -> Option<Vec<u8>> {
        self.0.get(sha256).cloned()
    }
}
