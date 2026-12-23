//! Strict JSON parsing and RFC 8785 (JCS, integer subset) canonicalization for
//! plugin V2 metadata (`manifest.json`, `hashes.json`, `signature.json`,
//! `index.json`).
//!
//! Normative text: `rushhush-docs/specs/plugin-package-and-registry.md` §2.4
//! (strict parsing) and §4.3 (canonical JSON).
//!
//! The strict parser rejects, at parse time:
//! - a UTF-8 BOM, invalid UTF-8 and lone surrogates (`\uD800`),
//! - duplicate object keys,
//! - `NaN` / `Infinity` and **any** floating point literal (`2.0`, `1e2`),
//! - integers outside the I-JSON safe range `[-(2^53-1), 2^53-1]`.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Largest integer allowed in plugin metadata (I-JSON / IEEE-754 safe).
pub const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

/// Domain separator prefixed to the canonical signing document (§4.4).
pub const SIGNING_DOMAIN: &[u8] = b"RushHush-Plugin-Signature-v1\n";

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(StrictValue)
    }
}

struct StrictVisitor;

fn safe_int<E: de::Error>(v: i128) -> Result<Value, E> {
    if v > MAX_SAFE_INTEGER as i128 || v < -(MAX_SAFE_INTEGER as i128) {
        return Err(E::custom(format!(
            "integer {v} outside the I-JSON safe range"
        )));
    }
    Ok(Value::Number(Number::from(v as i64)))
}

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a strict JSON value (no floats, no duplicate keys)")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        safe_int(v as i128)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        safe_int(v as i128)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Err(E::custom(format!(
            "floating point number {v} is not allowed in plugin metadata"
        )))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(StrictValue(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate JSON key {key:?}")));
            }
            let StrictValue(v) = map.next_value()?;
            out.insert(key, v);
        }
        Ok(Value::Object(out))
    }
}

/// Parses `data` as strict JSON (§2.4). The error string is a human readable
/// reason; callers map it to the file-specific `PLUGIN_*_INVALID` code.
pub fn strict_parse(data: &[u8]) -> Result<Value, String> {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err("UTF-8 BOM is not allowed".to_string());
    }
    if std::str::from_utf8(data).is_err() {
        return Err("invalid UTF-8".to_string());
    }
    let mut de = serde_json::Deserializer::from_slice(data);
    let StrictValue(v) = StrictValue::deserialize(&mut de).map_err(|e| format!("invalid JSON: {e}"))?;
    de.end().map_err(|e| format!("invalid JSON: {e}"))?;
    Ok(v)
}

fn jcs_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Compares two object keys by UTF-16 code units (RFC 8785 §3.2.3).
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn jcs_value(v: &Value, out: &mut String) -> Result<(), String> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            let i = if let Some(i) = n.as_i64() {
                i as i128
            } else if let Some(u) = n.as_u64() {
                u as i128
            } else {
                return Err("floating point numbers are not allowed in signed documents".into());
            };
            if i > MAX_SAFE_INTEGER as i128 || i < -(MAX_SAFE_INTEGER as i128) {
                return Err("integer outside the I-JSON safe range".into());
            }
            out.push_str(&i.to_string());
        }
        Value::String(s) => jcs_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                jcs_value(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| utf16_cmp(a, b));
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                jcs_string(k, out);
                out.push(':');
                jcs_value(&map[*k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// RFC 8785 canonical form restricted to integers (§4.3).
pub fn canonicalize(v: &Value) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    jcs_value(v, &mut out)?;
    Ok(out.into_bytes())
}

/// Builds the Ed25519 signing message (§4.4):
/// `"RushHush-Plugin-Signature-v1\n" || JCS({hashes, keyId, manifest, signedAt})`.
pub fn signing_message(
    manifest: &Value,
    hashes: &Value,
    key_id: &str,
    signed_at: &str,
) -> Result<Vec<u8>, String> {
    let mut doc = Map::new();
    doc.insert("hashes".into(), hashes.clone());
    doc.insert("keyId".into(), Value::String(key_id.to_string()));
    doc.insert("manifest".into(), manifest.clone());
    doc.insert("signedAt".into(), Value::String(signed_at.to_string()));
    let mut msg = SIGNING_DOMAIN.to_vec();
    msg.extend_from_slice(&canonicalize(&Value::Object(doc))?);
    Ok(msg)
}

/// Returns true when every element of `items` is distinct (JSON equality).
pub fn unique_items(items: &[Value]) -> bool {
    let mut seen = BTreeSet::new();
    items.iter().all(|v| match canonicalize(v) {
        Ok(c) => seen.insert(c),
        Err(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_vectors_match_spec_reference() {
        let cases: Vec<(Value, &[u8])> = vec![
            (json!({"b": 1, "a": [true, null, "x"]}), br#"{"a":[true,null,"x"],"b":1}"#),
            (
                json!({"\u{e9}": 1, "z": 2, "\u{1F600}": 3, "\u{FB01}": 4}),
                "{\"z\":2,\"\u{e9}\":1,\"\u{1F600}\":3,\"\u{FB01}\":4}".as_bytes(),
            ),
            (
                json!({"s": "q\"\\/\n\u{0001}\u{007f}"}),
                b"{\"s\":\"q\\\"\\\\/\\n\\u0001\x7f\"}",
            ),
            (json!({"n": [0, -7, 9007199254740991_i64]}), br#"{"n":[0,-7,9007199254740991]}"#),
        ];
        for (value, want) in cases {
            assert_eq!(canonicalize(&value).unwrap(), want, "value {value}");
        }
        assert!(canonicalize(&json!({"f": 1.5})).is_err());
        assert!(canonicalize(&json!({"big": 1_u64 << 60})).is_err());
    }

    #[test]
    fn strict_parser_rejects_spec_inputs() {
        for bad in [
            &br#"{"a":1,"a":2}"#[..],
            b"\xEF\xBB\xBF{}",
            br#"{"x":NaN}"#,
            br#"{"x":1.0}"#,
            br#"{"x":1e2}"#,
            br#"{"x":9007199254740992}"#,
            br#"{"x":-9007199254740992}"#,
            br#"{"x":"\ud800"}"#,
            b"{\"x\":\"\xff\"}",
            br#"{"x":1} trailing"#,
            br#"{"x":Infinity}"#,
        ] {
            assert!(strict_parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        let ok = strict_parse(br#"{"x":[1,-2,9007199254740991],"y":"\ud83d\ude00"}"#).unwrap();
        assert_eq!(ok["y"], "\u{1F600}");
    }
}
