//! Chain-document canonicalization for the single validation contract.
//!
//! Object keys are decoded, sorted by UTF-8 bytes and emitted exactly once.
//! Arrays retain order, strings use compact serde_json UTF-8 escaping, and
//! numbers retain their original JSON spelling (no floating-point conversion).
//! Equivalent numeric spellings may therefore conservatively have different
//! identities. Duplicate keys, including escaped aliases, are always rejected.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Canonicalize a complete JSON document without rounding scalar numbers or
/// silently overwriting duplicate keys at any nesting level.
///
/// # Errors
/// Rejects invalid JSON, duplicate object keys, trailing data, and nesting over
/// 128 containers. The caller still validates the chain-document schema.
pub fn canonicalize_chain_json(encoded: &[u8]) -> eyre::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&parse_document(encoded)?)?)
}

// Build the schema view from literal maps too. Deserializing canonical bytes
// into Value would give serde_json's private field name special meaning again.
pub(super) fn chain_json_with_value(encoded: &[u8]) -> eyre::Result<(Vec<u8>, serde_json::Value)> {
    let document = parse_document(encoded)?;
    Ok((
        serde_json::to_vec(&document)?,
        serde_json::to_value(&document)?,
    ))
}

#[derive(Serialize)]
#[serde(untagged)]
enum DocumentValue<'a> {
    Object(BTreeMap<String, Self>),
    Array(Vec<Self>),
    String(String),
    Scalar(&'a RawValue),
}

fn parse_document(encoded: &[u8]) -> eyre::Result<DocumentValue<'_>> {
    let mut input = Input(std::str::from_utf8(encoded)?);
    let value = input.value(0)?;
    input.skip_whitespace();
    eyre::ensure!(input.0.is_empty(), "trailing data after chain document");
    Ok(value)
}

struct Input<'a>(&'a str);

impl<'a> Input<'a> {
    fn skip_whitespace(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn take(&mut self, delimiter: char) -> bool {
        self.skip_whitespace();
        if let Some(rest) = self.0.strip_prefix(delimiter) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn scalar<T: Deserialize<'a>>(&mut self) -> eyre::Result<T> {
        let mut stream = serde_json::Deserializer::from_str(self.0).into_iter::<T>();
        let value = stream
            .next()
            .ok_or_else(|| eyre::eyre!("expected JSON value"))??;
        self.0 = &self.0[stream.byte_offset()..];
        Ok(value)
    }

    fn value(&mut self, depth: usize) -> eyre::Result<DocumentValue<'a>> {
        self.skip_whitespace();
        if self.0.starts_with(['{', '[']) {
            eyre::ensure!(depth < 128, "chain document nesting exceeds 128");
        }
        if self.take('{') {
            let mut entries = BTreeMap::new();
            if !self.take('}') {
                loop {
                    let key = self.scalar::<String>()?;
                    eyre::ensure!(self.take(':'), "expected colon after object key");
                    let value = self.value(depth + 1)?;
                    eyre::ensure!(
                        entries.insert(key, value).is_none(),
                        "duplicate chain-document object key"
                    );
                    if self.take('}') {
                        break;
                    }
                    eyre::ensure!(self.take(','), "expected comma between object members");
                }
            }
            Ok(DocumentValue::Object(entries))
        } else if self.take('[') {
            let mut items = Vec::new();
            if !self.take(']') {
                loop {
                    items.push(self.value(depth + 1)?);
                    if self.take(']') {
                        break;
                    }
                    eyre::ensure!(self.take(','), "expected comma between array elements");
                }
            }
            Ok(DocumentValue::Array(items))
        } else if self.0.starts_with('"') {
            Ok(DocumentValue::String(self.scalar()?))
        } else {
            // Only scalar tokens are captured raw. Object keys belong to the
            // chain document, including names used internally by serde_json.
            Ok(DocumentValue::Scalar(self.scalar()?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_canonical_json_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../eez-control-rpc/conformance/validation-identity.json"
        ))
        .unwrap();
        for vector in vectors["canonical_json"].as_array().unwrap() {
            let actual =
                canonicalize_chain_json(vector["input"].as_str().unwrap().as_bytes()).unwrap();
            let expected: alloy_primitives::Bytes = vector["canonical_utf8_hex"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(actual, expected.as_ref(), "{}", vector["name"]);
            assert_eq!(
                alloy_primitives::keccak256(&actual),
                vector["digest"]
                    .as_str()
                    .unwrap()
                    .parse::<alloy_primitives::B256>()
                    .unwrap()
            );
        }
        for invalid in vectors["invalid_json"].as_array().unwrap() {
            assert!(
                canonicalize_chain_json(invalid.as_str().unwrap().as_bytes()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn canonical_json_preserves_scalars_and_orders_only_object_keys() {
        let source = br#" { "z": [true, null, -0, 184467440737095516160, 1.234567890123456789, 1e999], "a": { "y": "\u00e9", "b": "\/\n" } } "#;
        let expected = "{\"a\":{\"b\":\"/\\n\",\"y\":\"é\"},\"z\":[true,null,-0,184467440737095516160,1.234567890123456789,1e999]}";
        let actual = canonicalize_chain_json(source).unwrap();
        assert_eq!(actual, expected.as_bytes());
        assert_eq!(canonicalize_chain_json(&actual).unwrap(), actual);
    }

    #[test]
    fn duplicate_keys_are_rejected_even_when_nested_or_escaped() {
        for input in [
            r#"{"chainId":1,"chainId":2}"#,
            r#"{"config":{"chainId":1,"chain\u0049d":1}}"#,
            r#"{"alloc":[{"x":0,"x":0}]}"#,
        ] {
            let error = canonicalize_chain_json(input.as_bytes()).unwrap_err();
            assert!(error.to_string().contains("duplicate"), "{error}");
        }
    }

    #[test]
    fn invalid_json_trailing_data_and_excessive_nesting_fail() {
        for input in [
            "",
            "{} {}",
            "{\"x\":NaN}",
            "[01]",
            "[1,]",
            "\"\\uD800\"",
            "{\"a\" 1}",
            "{\"a\":}",
            "{\"a\":0,}",
            "{false:1}",
            "{\"a\":0 \"b\":1}",
            "[1 2]",
            "[}",
            "[1\u{000b}]",
            "true false",
        ] {
            assert!(
                canonicalize_chain_json(input.as_bytes()).is_err(),
                "{input}"
            );
        }
        let nested = format!("{}{}", "[".repeat(128), "]".repeat(128));
        assert_eq!(
            canonicalize_chain_json(nested.as_bytes()).unwrap(),
            nested.as_bytes()
        );
        assert!(canonicalize_chain_json(format!("[{nested}]").as_bytes()).is_err());
    }
}
