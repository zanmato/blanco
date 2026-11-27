//! Recognising what a stored value holds, so the inspector can show it
//! readably: compression frames, JSON, MessagePack and JSON Web Tokens.
//!
//! Every decoder must consume the whole value, so text that merely starts
//! like a format is left alone.

use std::io::Read as _;

use base64::Engine as _;
use blanco_core::{DecodedValue, RedisElement};

/// Decompressed values are capped so a hostile value cannot exhaust memory.
const DECOMPRESSED_LIMIT: u64 = 64 * 1024 * 1024;

/// Values larger than this are shown as stored, since decoding them would
/// hold the inspector up.
const DECODE_LIMIT: usize = 16 * 1024 * 1024;

/// `bytes` with what they decode to.
pub fn element(bytes: Vec<u8>) -> RedisElement {
    let decoded = decode(&bytes);
    RedisElement {
        bytes: blanco_core::RedisBytes(bytes),
        decoded,
    }
}

/// What `bytes` decode to, `None` when they are best shown as stored.
pub fn decode(bytes: &[u8]) -> Option<DecodedValue> {
    if bytes.len() > DECODE_LIMIT {
        return None;
    }
    let mut formats = Vec::new();
    let mut current = bytes.to_vec();
    // A compressed value may hold another compressed one, so unpack a few
    // layers.
    for _ in 0..3 {
        match decompress(&current) {
            Some((format, inner)) => {
                formats.push(format);
                current = inner;
            }
            None => break,
        }
    }
    let text = match std::str::from_utf8(&current) {
        Ok(text) => {
            if let Some(json) = pretty_json(text) {
                formats.push("JSON");
                json
            } else if let Some(token) = json_web_token(text) {
                formats.push("JWT");
                token
            } else if formats.is_empty() {
                return None;
            } else {
                text.to_string()
            }
        }
        Err(_) => match message_pack(&current) {
            Some(json) => {
                formats.push("MessagePack");
                json
            }
            None if formats.is_empty() => return None,
            None => blanco_core::binary::encode(&current),
        },
    };
    Some(DecodedValue { formats, text })
}

fn decompress(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    let mut out = Vec::new();
    if bytes.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(bytes)
            .take(DECOMPRESSED_LIMIT)
            .read_to_end(&mut out)
            .ok()?;
        Some(("gzip", out))
    } else if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        zstd::stream::read::Decoder::new(bytes)
            .ok()?
            .take(DECOMPRESSED_LIMIT)
            .read_to_end(&mut out)
            .ok()?;
        Some(("zstd", out))
    } else if bytes.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
        lz4_flex::frame::FrameDecoder::new(bytes)
            .take(DECOMPRESSED_LIMIT)
            .read_to_end(&mut out)
            .ok()?;
        Some(("lz4", out))
    } else if bytes.starts_with(b"\xff\x06\x00\x00sNaPpY") {
        snap::read::FrameDecoder::new(bytes)
            .take(DECOMPRESSED_LIMIT)
            .read_to_end(&mut out)
            .ok()?;
        Some(("snappy", out))
    } else if bytes.starts_with(&[0x78]) && bytes.len() > 2 && zlib_header(bytes) {
        flate2::read::ZlibDecoder::new(bytes)
            .take(DECOMPRESSED_LIMIT)
            .read_to_end(&mut out)
            .ok()?;
        Some(("zlib", out))
    } else {
        None
    }
}

/// zlib's two header bytes carry a check that makes a false match on text
/// starting with `x` unlikely.
fn zlib_header(bytes: &[u8]) -> bool {
    let header = u16::from(bytes[0]) << 8 | u16::from(bytes[1]);
    header % 31 == 0 && matches!(bytes[1], 0x01 | 0x5e | 0x9c | 0xda)
}

/// JSON objects and arrays laid out. Scalars (`12`, `"text"`) read as well
/// as stored and are left alone.
fn pretty_json(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    serde_json::to_string_pretty(&value).ok()
}

/// A JWT's header and claims as JSON, with the signature named but not
/// checked.
fn json_web_token(text: &str) -> Option<String> {
    let mut parts = text.trim().split('.');
    let (header, claims, signature) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !header.starts_with("eyJ") {
        return None;
    }
    let decode_part = |part: &str| -> Option<serde_json::Value> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part.trim_end_matches('='))
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let token = serde_json::json!({
        "header": decode_part(header)?,
        "claims": decode_part(claims)?,
        "signature": signature,
    });
    serde_json::to_string_pretty(&token).ok()
}

/// MessagePack as JSON, when the bytes are exactly one MessagePack value
/// that is a map or an array. Any byte string starts some MessagePack value,
/// so scalars are not taken.
fn message_pack(bytes: &[u8]) -> Option<String> {
    let mut reader = bytes;
    let value = rmpv::decode::read_value(&mut reader).ok()?;
    if !reader.is_empty() || !(value.is_map() || value.is_array()) {
        return None;
    }
    serde_json::to_string_pretty(&message_pack_json(value)).ok()
}

fn message_pack_json(value: rmpv::Value) -> serde_json::Value {
    use rmpv::Value as Pack;
    use serde_json::Value as Json;
    match value {
        Pack::Nil => Json::Null,
        Pack::Boolean(value) => Json::Bool(value),
        Pack::Integer(number) => number
            .as_i64()
            .map(Json::from)
            .or_else(|| number.as_u64().map(Json::from))
            .unwrap_or(Json::Null),
        Pack::F32(number) => serde_json::Number::from_f64(f64::from(number))
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Pack::F64(number) => serde_json::Number::from_f64(number)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Pack::String(text) => match text.into_str() {
            Some(text) => Json::String(text),
            None => Json::Null,
        },
        Pack::Binary(bytes) => Json::String(blanco_core::binary::encode(&bytes)),
        Pack::Array(items) => Json::Array(items.into_iter().map(message_pack_json).collect()),
        Pack::Map(entries) => Json::Object(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let key = match key {
                        Pack::String(text) => text.into_str().unwrap_or_default(),
                        other => other.to_string(),
                    };
                    (key, message_pack_json(value))
                })
                .collect(),
        ),
        Pack::Ext(kind, bytes) => serde_json::json!({
            "ext": kind,
            "data": blanco_core::binary::encode(&bytes),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn compressed_values_are_recognised() {
        let decoded = decode(&gzip(b"hello")).unwrap();
        assert_eq!(
            (decoded.formats, decoded.text.as_str()),
            (vec!["gzip"], "hello")
        );

        let zstd = zstd::encode_all(&b"hello"[..], 0).unwrap();
        assert_eq!(decode(&zstd).unwrap().formats, vec!["zstd"]);

        let lz4 = {
            let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
            encoder.write_all(b"hello").unwrap();
            encoder.finish().unwrap()
        };
        assert_eq!(decode(&lz4).unwrap().formats, vec!["lz4"]);

        let snappy = {
            let mut encoder = snap::write::FrameEncoder::new(Vec::new());
            encoder.write_all(b"hello").unwrap();
            encoder.into_inner().unwrap()
        };
        assert_eq!(decode(&snappy).unwrap().formats, vec!["snappy"]);
    }

    #[test]
    fn compressed_json_names_both_layers() {
        let decoded = decode(&gzip(br#"{"a":1}"#)).unwrap();
        assert_eq!(decoded.formats, vec!["gzip", "JSON"]);
        assert_eq!(decoded.text, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn plain_text_and_scalars_are_left_alone() {
        assert_eq!(decode(b"hello"), None);
        assert_eq!(decode(b"12"), None);
        assert_eq!(decode(b"{not json"), None);
        assert_eq!(decode(b"x marks the spot"), None);
    }

    #[test]
    fn message_pack_reads_as_json() {
        // {"a": 1, "b": [true, nil]}
        let bytes = [0x82, 0xa1, b'a', 0x01, 0xa1, b'b', 0x92, 0xc3, 0xc0];
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.formats, vec!["MessagePack"]);
        let json: serde_json::Value = serde_json::from_str(&decoded.text).unwrap();
        assert_eq!(json, serde_json::json!({"a": 1, "b": [true, null]}));
    }

    #[test]
    fn json_web_tokens_show_their_claims() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI0MiJ9.c2lnbmF0dXJl";
        let decoded = decode(token.as_bytes()).unwrap();
        assert_eq!(decoded.formats, vec!["JWT"]);
        let json: serde_json::Value = serde_json::from_str(&decoded.text).unwrap();
        assert_eq!(json["claims"]["sub"], "42");
    }

    #[test]
    fn binary_that_is_no_format_stays_bytes() {
        assert_eq!(decode(&[0xff, 0xfe, 0x00]), None);
    }
}
