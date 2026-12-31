use collab_live::ids::LiveId;
use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString, Stream};
use pdfcraft_live::body::{Body, BodyError, INLINE_STREAM_MAX, decode, encode, sha256};
use pdfcraft_live::ids::IdTable;

use crate::support::{Media, corpus};

#[test]
fn every_object_round_trips() {
    for (name, bytes) in corpus() {
        let doc = Document::open(bytes).unwrap();
        let ids = IdTable::from_base(&doc);
        let mut media = Media::default();
        let mut count = 0;
        for (reference, object) in doc.scan_objects() {
            let body = encode(&object, &ids).unwrap_or_else(|e| panic!("{name} {reference}: {e}"));
            media.keep(&object);
            let back = decode(&body, &ids, &media).unwrap_or_else(|e| panic!("{name} {reference}: {e}"));
            // The same object as the file has it: a whole real is written as an integer, and
            // /Length is the data's.
            let written = |o: &Object| {
                let mut out = Vec::new();
                pdfcraft_cos::serialize(o, &mut out);
                out
            };
            assert_eq!(written(&back), written(&object), "{name} {reference}");
            let again = encode(&back, &ids).unwrap();
            assert_eq!(serde_json::to_string(&again).unwrap(), serde_json::to_string(&body).unwrap(), "{name} {reference}: one canonical form");
            count += 1;
        }
        assert!(count > 3, "{name} has objects");
    }
}

#[test]
fn refs_become_identities() {
    let (_, bytes) = corpus().swap_remove(0);
    let doc = Document::open(bytes).unwrap();
    let mut ids = IdTable::from_base(&doc);
    let added = ids.assign(LiveId(4, 2), 77);
    let object = Object::Array(vec![Object::Ref(ObjRef::new(1, 0)), Object::Ref(added)]);
    let body = encode(&object, &ids).unwrap();
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("[0,1]") && json.contains("[4,2]"), "references are written as identities: {json}");
    assert!(!json.contains("77"), "object numbers are not sent: {json}");
    // Another editor gave the identity another number.
    let mut theirs = IdTable::from_base(&doc);
    theirs.assign(LiveId(4, 2), 80);
    assert_eq!(
        decode(&body, &theirs, &Media::default()).unwrap(),
        Object::Array(vec![Object::Ref(ObjRef::new(1, 0)), Object::Ref(ObjRef::new(80, 0))])
    );
    // An identity nobody gave a number is refused, not guessed.
    let unknown: Body = serde_json::from_str(&json.replace("[4,2]", "[9,9]")).unwrap();
    assert!(matches!(decode(&unknown, &theirs, &Media::default()), Err(BodyError::UnknownIdentity(LiveId(9, 9)))));
}

#[test]
fn large_stream_goes_to_media() {
    assert_eq!(INLINE_STREAM_MAX, 48 * 1024);
    let ids = IdTable::from_base(&Document::new_empty());
    let stream = |len: usize| Object::Stream(Stream::from_raw(Dict::new(), vec![b'x'; len]));
    let big = encode(&stream(49 * 1024), &ids).unwrap();
    assert_eq!(big.media(), vec![sha256(&vec![b'x'; 49 * 1024])], "over 48 KiB goes through live media");
    let small = encode(&stream(INLINE_STREAM_MAX), &ids).unwrap();
    assert!(small.media().is_empty(), "48 KiB travels inline");
    assert!(matches!(decode(&big, &ids, &Media::default()), Err(BodyError::MissingMedia(_))), "missing media is an error");
    let mut media = Media::default();
    media.keep(&stream(49 * 1024));
    assert_eq!(decode(&big, &ids, &media).unwrap(), stream(49 * 1024));
}

#[test]
fn bodies_are_strict() {
    let ids = IdTable::from_base(&Document::new_empty());
    let body = encode(&Object::Stream(Stream::from_raw(Dict::new(), b"abc".to_vec())), &ids).unwrap();
    let mut json: serde_json::Value = serde_json::to_value(&body).unwrap();
    let stream = json.as_object_mut().unwrap().values_mut().next().unwrap().as_object_mut().unwrap();
    stream.insert("surprise".into(), serde_json::Value::Bool(true));
    assert!(serde_json::from_value::<Body>(json).is_err(), "unknown keys are refused");
    assert!(serde_json::from_str::<Body>(r#"{"nonsense":1}"#).is_err());
}

/// The rule two editors are compared by: how a string is spelled is not part of what it says. A
/// save chooses the spelling, so one who opened the file holds hexadecimal where one who kept
/// editing holds literal. The body sent to others still carries it.
#[test]
fn spelling_is_not_compared() {
    let ids = IdTable::from_base(&Document::new_empty());
    let holding = |bytes: &[u8], hex: bool| {
        let string = || Object::String(PdfString { bytes: bytes.to_vec(), hex });
        let mut dict = Dict::new();
        dict.set(b"T".to_vec(), Object::Array(vec![string()]));
        Object::Array(vec![string(), Object::Dict(dict.clone()), Object::Stream(Stream::from_raw(dict, b"data".to_vec()))])
    };
    // UTF-16 text, and ASCII with escapes and unbalanced parentheses.
    for bytes in [&[0xFE, 0xFF, 0x03, 0x95][..], b"a ) ( ( \\ \t\n"] {
        let (literal, hex) = (encode(&holding(bytes, false), &ids).unwrap(), encode(&holding(bytes, true), &ids).unwrap());
        assert_ne!(literal, hex, "an entry keeps the spelling");
        assert_eq!(literal.unspelled(), hex.unspelled());
    }
    let other = encode(&holding(b"b", true), &ids).unwrap();
    assert_ne!(other.unspelled(), encode(&holding(b"a", false), &ids).unwrap().unspelled(), "different text still differs");
}
