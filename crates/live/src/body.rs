//! Canonical object bodies: a PDF object as JSON that names other objects by identity.
//!
//! The form is strict (unknown keys are refused) and canonical (an object has exactly one body,
//! so equal objects give equal JSON on every editor), and it round-trips exactly: dictionary
//! order, string spelling (literal or hex), real numbers to the bit and stream data as stored.
//! Stream data travels inline up to [`INLINE_STREAM_MAX`]; above that the body names it by
//! SHA-256 and the bytes go through the room's live media.

use base64::Engine as _;
use collab_live::ids::LiveId;
use pdfcraft_cos::{Dict, Object, PdfString, Stream};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::ids::IdTable;

/// The most stream data a body carries inline (D520).
pub const INLINE_STREAM_MAX: usize = 48 * 1024;

/// How deep objects may nest: deeper ones are refused, not followed.
const MAX_DEPTH: usize = 256;

/// One PDF object.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Body {
    #[serde(rename = "null")]
    Null,
    #[serde(rename = "bool")]
    Bool(bool),
    #[serde(rename = "int")]
    Int(i64),
    /// The bits of an IEEE 754 double, in hexadecimal, so every value comes back exactly.
    #[serde(rename = "real")]
    Real(String),
    /// A string written literally, `(…)`.
    #[serde(rename = "str")]
    Str(Text),
    /// A string written in hexadecimal, `<…>`.
    #[serde(rename = "hex")]
    Hex(Text),
    #[serde(rename = "name")]
    Name(Text),
    #[serde(rename = "array")]
    Array(Vec<Body>),
    /// Keys in the dictionary's own order.
    #[serde(rename = "dict")]
    Dict(Vec<(Text, Body)>),
    #[serde(rename = "stream")]
    Stream { dict: Vec<(Text, Body)>, data: Data },
    #[serde(rename = "ref")]
    Ref(LiveId),
}

/// A stream's data as stored (still filtered).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Data {
    /// Base64.
    #[serde(rename = "inline")]
    Inline(String),
    /// Live media: the SHA-256 of the data, in hexadecimal, and its length.
    #[serde(rename = "media")]
    Media { sha256: String, len: u64 },
}

/// Bytes: a JSON string when they are UTF-8, else `{"b": base64}`.
#[derive(Clone, PartialEq, Eq)]
pub struct Text(pub Vec<u8>);

/// What a body holds is people's text: Debug says only what kind of object it is.
impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Body::Null => "null",
            Body::Bool(_) => "bool",
            Body::Int(_) => "int",
            Body::Real(_) => "real",
            Body::Str(_) | Body::Hex(_) => "string",
            Body::Name(_) => "name",
            Body::Array(items) => return write!(f, "Body(array of {})", items.len()),
            Body::Dict(entries) => return write!(f, "Body(dict of {})", entries.len()),
            Body::Stream { dict, .. } => return write!(f, "Body(stream, dict of {})", dict.len()),
            Body::Ref(id) => return write!(f, "Body(ref {id:?})"),
        };
        write!(f, "Body({kind})")
    }
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Text({} bytes)", self.0.len())
    }
}

impl std::fmt::Debug for Data {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Data::Inline(b) => write!(f, "Data(inline, {} base64 chars)", b.len()),
            Data::Media { len, .. } => write!(f, "Data(media, {len} bytes)"),
        }
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match std::str::from_utf8(&self.0) {
            Ok(text) => s.serialize_str(text),
            Err(_) => {
                use serde::ser::SerializeMap;
                let mut map = s.serialize_map(Some(1))?;
                map.serialize_entry("b", &base64::engine::general_purpose::STANDARD.encode(&self.0))?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct TextVisitor;
        impl<'de> Visitor<'de> for TextVisitor {
            type Value = Text;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string or {\"b\": base64}")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Text, E> {
                Ok(Text(v.as_bytes().to_vec()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Text, A::Error> {
                let key: String = map.next_key()?.ok_or_else(|| de::Error::missing_field("b"))?;
                if key != "b" {
                    return Err(de::Error::unknown_field(&key, &["b"]));
                }
                let encoded: String = map.next_value()?;
                if map.next_key::<String>()?.is_some() {
                    return Err(de::Error::custom("bytes take one key"));
                }
                let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(de::Error::custom)?;
                // One form per value: UTF-8 bytes are written as a string.
                if std::str::from_utf8(&bytes).is_ok() {
                    return Err(de::Error::custom("UTF-8 bytes are written as a string"));
                }
                Ok(Text(bytes))
            }
        }
        d.deserialize_any(TextVisitor)
    }
}

/// Why an object could not be written as a body, or a body read back.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum BodyError {
    /// A reference to an object number with no identity (a dangling reference past the file).
    #[error("object {0} has no identity")]
    UnknownObject(u32),
    /// A body names an identity this editor has no object for.
    #[error("no object has the identity {0:?}")]
    UnknownIdentity(LiveId),
    /// Live media the body needs has not arrived.
    #[error("live media {} is missing", hex(.0))]
    MissingMedia([u8; 32]),
    /// Live media that does not match its hash or length.
    #[error("live media does not match its hash")]
    BadMedia,
    #[error("the body is malformed: {0}")]
    Malformed(&'static str),
    #[error("the object nests too deeply")]
    TooDeep,
}

/// Where the data of large streams comes from: the room's live media, by SHA-256.
pub trait MediaSource {
    fn media(&self, sha256: &[u8; 32]) -> Option<Vec<u8>>;
    /// Whether data not here yet is put in as a placeholder ([`PLACEHOLDER_KEY`]) rather than
    /// refused: an editor shows the change at once and fills it in when the media arrives.
    fn placeholders(&self) -> bool {
        false
    }
}

/// The stream dictionary key of a placeholder for live media not here yet: its SHA-256, with
/// its length under [`PLACEHOLDER_LEN_KEY`]. A placeholder reads as the media it stands for.
pub const PLACEHOLDER_KEY: &[u8] = b"PCLiveMedia";
pub const PLACEHOLDER_LEN_KEY: &[u8] = b"PCLiveMediaLength";

/// The media a placeholder stream stands for, with its length.
pub fn placeholder_of(dict: &Dict) -> Option<([u8; 32], u64)> {
    let Some(Object::String(hash)) = dict.get(PLACEHOLDER_KEY) else { return None };
    let hash: [u8; 32] = hash.bytes.as_slice().try_into().ok()?;
    let len = u64::try_from(dict.int(PLACEHOLDER_LEN_KEY)?).ok()?;
    Some((hash, len))
}

/// SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// `object` as a body, its references written as identities.
pub fn encode(object: &Object, ids: &IdTable) -> Result<Body, BodyError> {
    encode_at(object, ids, 0)
}

fn encode_dict(dict: &Dict, ids: &IdTable, depth: usize) -> Result<Vec<(Text, Body)>, BodyError> {
    dict.iter().map(|(key, value)| Ok((Text(key.clone()), encode_at(value, ids, depth + 1)?))).collect()
}

fn encode_at(object: &Object, ids: &IdTable, depth: usize) -> Result<Body, BodyError> {
    if depth > MAX_DEPTH {
        return Err(BodyError::TooDeep);
    }
    Ok(match object {
        Object::Null => Body::Null,
        Object::Bool(b) => Body::Bool(*b),
        Object::Int(i) => Body::Int(*i),
        // As the writer prints it, so a body reads the same before and after a save: a whole
        // number within the integer range is an integer, and what is not finite is 0.
        Object::Real(r) if !r.is_finite() => Body::Int(0),
        Object::Real(r) if r.fract() == 0.0 && r.abs() <= f64::from(i32::MAX) => Body::Int(i64::from(*r as i32)),
        Object::Real(r) => Body::Real(format!("{:016x}", r.to_bits())),
        Object::String(s) if s.hex => Body::Hex(Text(s.bytes.clone())),
        Object::String(s) => Body::Str(Text(s.bytes.clone())),
        Object::Name(n) => Body::Name(Text(n.clone())),
        Object::Array(items) => Body::Array(items.iter().map(|o| encode_at(o, ids, depth + 1)).collect::<Result<_, _>>()?),
        Object::Dict(dict) => Body::Dict(encode_dict(dict, ids, depth)?),
        Object::Stream(stream) if placeholder_of(&stream.dict).is_some() => {
            let (hash, len) = placeholder_of(&stream.dict).unwrap_or(([0; 32], 0));
            let mut dict = stream.dict.clone();
            for key in [PLACEHOLDER_KEY, PLACEHOLDER_LEN_KEY, b"Length"] {
                dict.remove(key);
            }
            Body::Stream { dict: encode_dict(&dict, ids, depth)?, data: Data::Media { sha256: hex(&hash), len } }
        }
        Object::Stream(stream) => {
            let raw: &[u8] = &stream.raw;
            let data = if raw.len() > INLINE_STREAM_MAX {
                Data::Media { sha256: hex(&sha256(raw)), len: raw.len() as u64 }
            } else {
                Data::Inline(base64::engine::general_purpose::STANDARD.encode(raw))
            };
            // The writer sets /Length from the data.
            let mut dict = stream.dict.clone();
            dict.remove(b"Length");
            Body::Stream { dict: encode_dict(&dict, ids, depth)?, data }
        }
        Object::Ref(reference) => Body::Ref(ids.id_of(*reference).ok_or(BodyError::UnknownObject(reference.num))?),
    })
}

/// The object `body` describes, its identities read as this editor's references, its large
/// stream data taken from `media`.
pub fn decode(body: &Body, ids: &IdTable, media: &dyn MediaSource) -> Result<Object, BodyError> {
    decode_at(body, ids, media, 0)
}

fn decode_dict(entries: &[(Text, Body)], ids: &IdTable, media: &dyn MediaSource, depth: usize) -> Result<Dict, BodyError> {
    let mut dict = Dict::new();
    for (key, value) in entries {
        if dict.contains(&key.0) {
            return Err(BodyError::Malformed("a dictionary repeats a key"));
        }
        dict.set(key.0.clone(), decode_at(value, ids, media, depth + 1)?);
    }
    Ok(dict)
}

fn decode_at(body: &Body, ids: &IdTable, media: &dyn MediaSource, depth: usize) -> Result<Object, BodyError> {
    if depth > MAX_DEPTH {
        return Err(BodyError::TooDeep);
    }
    Ok(match body {
        Body::Null => Object::Null,
        Body::Bool(b) => Object::Bool(*b),
        Body::Int(i) => Object::Int(*i),
        Body::Real(bits) => {
            if bits.len() != 16 {
                return Err(BodyError::Malformed("a real number is not 16 hexadecimal digits"));
            }
            Object::Real(f64::from_bits(u64::from_str_radix(bits, 16).map_err(|_| BodyError::Malformed("a real number is not hexadecimal"))?))
        }
        Body::Str(text) => Object::String(PdfString { bytes: text.0.clone(), hex: false }),
        Body::Hex(text) => Object::String(PdfString { bytes: text.0.clone(), hex: true }),
        Body::Name(text) => Object::Name(text.0.clone()),
        Body::Array(items) => Object::Array(items.iter().map(|b| decode_at(b, ids, media, depth + 1)).collect::<Result<_, _>>()?),
        Body::Dict(entries) => Object::Dict(decode_dict(entries, ids, media, depth)?),
        Body::Stream { dict, data } => {
            let raw = match data {
                Data::Inline(encoded) => {
                    let raw =
                        base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|_| BodyError::Malformed("inline data is not base64"))?;
                    if raw.len() > INLINE_STREAM_MAX {
                        return Err(BodyError::Malformed("inline data is over the limit"));
                    }
                    raw
                }
                Data::Media { sha256: hash, len } => {
                    let hash = unhex32(hash).ok_or(BodyError::Malformed("a media hash is not 64 hexadecimal digits"))?;
                    match media.media(&hash) {
                        Some(raw) if raw.len() as u64 != *len || sha256(&raw) != hash => return Err(BodyError::BadMedia),
                        Some(raw) => raw,
                        None if media.placeholders() => {
                            let mut dict = decode_dict(dict, ids, media, depth)?;
                            dict.set(PLACEHOLDER_KEY.to_vec(), Object::String(PdfString { bytes: hash.to_vec(), hex: true }));
                            dict.set(PLACEHOLDER_LEN_KEY.to_vec(), Object::Int(i64::try_from(*len).unwrap_or(i64::MAX)));
                            return Ok(Object::Stream(Stream::from_raw(dict, Vec::new())));
                        }
                        None => return Err(BodyError::MissingMedia(hash)),
                    }
                }
            };
            Object::Stream(Stream::from_raw(decode_dict(dict, ids, media, depth)?, raw))
        }
        Body::Ref(id) => Object::Ref(ids.num_of(*id).ok_or(BodyError::UnknownIdentity(*id))?),
    })
}

impl Body {
    /// This body with every string written the same way, for comparing what two editors hold.
    /// How a string is spelled, literally or in hexadecimal, is not part of what it says, and a
    /// save chooses it: an editor that opened the saved file holds hexadecimal where one that
    /// kept editing holds literal, in mostly binary text (UTF-16, say) and, in an encrypted file,
    /// in any string.
    pub fn unspelled(self) -> Body {
        let entries = |dict: Vec<(Text, Body)>| dict.into_iter().map(|(key, value)| (key, value.unspelled())).collect();
        match self {
            Body::Hex(text) => Body::Str(text),
            Body::Array(items) => Body::Array(items.into_iter().map(Body::unspelled).collect()),
            Body::Dict(dict) => Body::Dict(entries(dict)),
            Body::Stream { dict, data } => Body::Stream { dict: entries(dict), data },
            other => other,
        }
    }

    /// The live media this body needs, by SHA-256.
    pub fn media(&self) -> Vec<[u8; 32]> {
        let mut out = Vec::new();
        self.collect_media(&mut out);
        out
    }

    fn collect_media(&self, out: &mut Vec<[u8; 32]>) {
        match self {
            Body::Stream { data: Data::Media { sha256, .. }, dict } => {
                out.extend(unhex32(sha256));
                dict.iter().for_each(|(_, b)| b.collect_media(out));
            }
            Body::Stream { dict, .. } | Body::Dict(dict) => dict.iter().for_each(|(_, b)| b.collect_media(out)),
            Body::Array(items) => items.iter().for_each(|b| b.collect_media(out)),
            _ => {}
        }
    }
}
