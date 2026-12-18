//! Canonical JSON bytes for the eval corpus (freeze spec §3):
//! sorted keys, compact separators, UTF-8, floats refused,
//! cases sorted by `case_id`, one trailing newline on the
//! cases index. Single shared implementation for the harness
//! and seed-corpus pins (GT1 B3 dedupe; previously two copies
//! that had to stay byte-identical by hand).
#![allow(dead_code)]

use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanonError {
    Float,
    MissingCaseId,
}

pub fn write_canonical(value: &Value, out: &mut String) -> Result<(), CanonError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else {
                return Err(CanonError::Float);
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).expect("string encode")),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("key encode"));
                out.push(':');
                write_canonical(&map[*key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn canonical_bytes(value: &Value) -> Result<Vec<u8>, CanonError> {
    let mut s = String::new();
    write_canonical(value, &mut s)?;
    Ok(s.into_bytes())
}

/// Cases-index bytes: sorted by `case_id`, plus one `\n`.
pub fn canonical_cases_bytes(cases: &[Value]) -> Result<Vec<u8>, CanonError> {
    let mut sorted: Vec<Value> = cases.to_vec();
    for case in &sorted {
        if case.get("case_id").and_then(Value::as_str).is_none() {
            return Err(CanonError::MissingCaseId);
        }
    }
    sorted.sort_by(|a, b| {
        a["case_id"]
            .as_str()
            .expect("case_id checked")
            .cmp(b["case_id"].as_str().expect("case_id checked"))
    });
    let mut bytes = canonical_bytes(&Value::Array(sorted))?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
