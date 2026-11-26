//! Strict JSON object three-way merging. Objects merge recursively; arrays,
//! scalars, delete/edit, malformed JSON, and duplicate keys fail closed.
//! Successful output is pretty-printed JSON with a trailing newline, so
//! formatting and object order are canonicalized rather than byte-preserved.

use std::collections::BTreeSet;

use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::error::Result;
use crate::object_store::ObjectStore;
use crate::working_tree::{Entry, EntryKind};

const MAX_STRUCTURED_BLOB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STRUCTURED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
struct StrictJson;

struct StrictJsonVisitor;

impl<'de> Visitor<'de> for StrictJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("JSON without duplicate object keys")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Value::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(StrictJson)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut input: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::new();
        let mut keys = BTreeSet::new();
        while let Some(key) = input.next_key::<String>()? {
            if !keys.insert(key.clone()) {
                return Err(A::Error::custom(format!("duplicate JSON key {key:?}")));
            }
            values.insert(key, input.next_value_seed(StrictJson)?);
        }
        Ok(Value::Object(values))
    }
}

impl<'de> DeserializeSeed<'de> for StrictJson {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictJsonVisitor)
    }
}

pub fn parse_json(data: &[u8]) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(data);
    let value = StrictJson.deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}

fn merge_value(
    base: Option<&Value>,
    ours: Option<&Value>,
    theirs: Option<&Value>,
) -> Option<Option<Value>> {
    if ours == theirs {
        return Some(ours.cloned());
    }
    if ours == base {
        return Some(theirs.cloned());
    }
    if theirs == base {
        return Some(ours.cloned());
    }
    match (base, ours, theirs) {
        (Some(Value::Object(base)), Some(Value::Object(ours)), Some(Value::Object(theirs))) => {
            merge_objects(Some(base), ours, theirs).map(Some)
        }
        (None, Some(Value::Object(ours)), Some(Value::Object(theirs))) => {
            merge_objects(None, ours, theirs).map(Some)
        }
        _ => None,
    }
}

fn merge_objects(
    base: Option<&Map<String, Value>>,
    ours: &Map<String, Value>,
    theirs: &Map<String, Value>,
) -> Option<Value> {
    let keys: BTreeSet<&String> = ours.keys().chain(theirs.keys()).collect();
    let mut merged = Map::new();
    for key in keys {
        let base_value = base.and_then(|values| values.get(key));
        let value = merge_value(base_value, ours.get(key), theirs.get(key))?;
        if let Some(value) = value {
            merged.insert(key.clone(), value);
        }
    }
    Some(Value::Object(merged))
}

pub fn try_merge_json(
    store: &ObjectStore,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
    metadata: Option<Entry>,
) -> Result<Option<Entry>> {
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(None);
    };
    if !path.ends_with(b".json")
        || base.kind != EntryKind::Blob
        || ours.kind != EntryKind::Blob
        || theirs.kind != EntryKind::Blob
    {
        return Ok(None);
    }
    let Some(mut merged) = metadata else {
        return Ok(None);
    };
    let mut parsed = Vec::new();
    for entry in [base, ours, theirs] {
        let view = match store.open_blob(&entry.hash) {
            Ok(view) => view,
            Err(crate::error::CasError::Missing(_)) => return Ok(None),
            Err(crate::error::CasError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if view.payload_size > MAX_STRUCTURED_BLOB_BYTES {
            return Ok(None);
        }
        let Some(value) = parse_json(&store.read_blob(&entry.hash)?) else {
            return Ok(None);
        };
        parsed.push(value);
    }
    let [Value::Object(base), Value::Object(ours), Value::Object(theirs)] = &parsed[..] else {
        return Ok(None);
    };
    let Some(value) = merge_objects(Some(base), ours, theirs) else {
        return Ok(None);
    };
    let mut content = serde_json::to_vec_pretty(&value)
        .map_err(|error| crate::error::CasError::InvalidInput(error.to_string()))?;
    content.push(b'\n');
    if content.len() > MAX_STRUCTURED_OUTPUT_BYTES {
        return Ok(None);
    }
    merged.hash = store.write_blob(&content)?;
    Ok(Some(merged))
}

pub fn merge_json_for_test(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let base = parse_json(base)?;
    let ours = parse_json(ours)?;
    let theirs = parse_json(theirs)?;
    let value = merge_value(Some(&base), Some(&ours), Some(&theirs))??;
    let mut content = serde_json::to_vec_pretty(&value).ok()?;
    content.push(b'\n');
    Some(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_merges_nested_object_changes_and_rejects_duplicate_keys() {
        let base = br#"{"a":{"x":1,"y":2},"b":0}"#;
        let ours = br#"{"a":{"x":3,"y":2},"b":0}"#;
        let theirs = br#"{"a":{"x":1,"y":4},"b":0}"#;
        let merged = merge_json_for_test(base, ours, theirs).unwrap();
        let value = parse_json(&merged).unwrap();
        assert_eq!(value["a"]["x"], 3);
        assert_eq!(value["a"]["y"], 4);
        assert!(parse_json(br#"{"a":1,"a":2}"#).is_none());
        assert!(merge_json_for_test(base, ours, br#"{"a":9,"b":0}"#).is_none());
    }

    #[test]
    fn json_arrays_and_delete_edit_fail_closed() {
        assert!(merge_json_for_test(br#"[1,2]"#, br#"[1,3]"#, br#"[1,4]"#).is_none());
        assert!(merge_json_for_test(
            br#"{"a":1,"b":2}"#,
            br#"{"a":2,"b":2}"#,
            br#"{"b":2}"#,
        )
        .is_none());
    }
}
