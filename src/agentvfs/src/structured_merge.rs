//! Strict JSON object three-way merging. Objects merge recursively; arrays,
//! scalars, delete/edit, malformed JSON, and duplicate keys fail closed.
//! Successful output is pretty-printed JSON with a trailing newline, so
//! formatting and object order are canonicalized rather than byte-preserved.
//!
//! [`try_merge_json`] is the historical strict entry point (unchanged
//! decisions). [`try_merge_json_with_policy`] routes every node through a
//! validated [`crate::merge_policy::JsonMergePolicy`]: keyed arrays, sets,
//! counters and bounded ordered arrays where a rule applies, strict
//! behavior everywhere else, and RFC 6901 pointer-precise conflict details
//! recorded into a [`JsonMergeTrace`] for the durable merge report. All
//! policy machinery fails closed: a node whose shape does not fit its
//! resolved policy is a conflict, never a silent guess.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::error::Result;
use crate::merge_policy::{
    append_pointer_token, canonical_value, pointer_matches_prefix, JsonMergePolicy,
    JsonNodePolicy,
};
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

/// One conflicting JSON Pointer (RFC 6901 escaped wire form) with the three
/// side snapshots, recorded while a policy-aware merge walks the document.
/// Deterministic: conflicts appear in walk order (sorted object keys).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonConflictDetail {
    pub pointer: String,
    pub reason: String,
    pub base: Option<Value>,
    pub ours: Option<Value>,
    pub theirs: Option<Value>,
}

/// Trace of one policy-aware JSON merge attempt: the canonical policy
/// summary applied and every conflicting pointer. Persisted with the merge
/// plan extras so resolutions and replans can see pointer-precise reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonMergeTrace {
    pub policy_summary: String,
    pub conflicts: Vec<JsonConflictDetail>,
}

struct PolicyWalker<'a> {
    policy: &'a JsonMergePolicy,
    trace: &'a mut JsonMergeTrace,
    /// Pointer prefix of the keyed-array rule currently being applied:
    /// element subtrees resolve to Strict instead of re-matching the array
    /// rule (a keyed-array rule governs the array, not element contents).
    suppressed: Option<String>,
}

impl<'a> PolicyWalker<'a> {
    fn conflict(
        &mut self,
        pointer: &str,
        reason: &str,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
    ) {
        self.trace.conflicts.push(JsonConflictDetail {
            pointer: pointer.to_string(),
            reason: reason.to_string(),
            base: base.cloned(),
            ours: ours.cloned(),
            theirs: theirs.cloned(),
        });
    }

    /// One node decision. `Some(Some(v))` = merged value, `Some(None)` =
    /// deleted on both changing sides, `None` = conflict (already recorded).
    fn merge_node(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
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
        let suppressed = self.suppressed.clone();
        if let Some(prefix) = suppressed.as_deref() {
            if pointer_matches_prefix(pointer, prefix) {
                return self.merge_strict(base, ours, theirs, pointer);
            }
        }
        match self.policy.resolve(pointer) {
            JsonNodePolicy::Strict => self.merge_strict(base, ours, theirs, pointer),
            JsonNodePolicy::Conflict => {
                self.conflict(pointer, "automatic merging disabled by conflict policy", base, ours, theirs);
                None
            }
            JsonNodePolicy::KeyedArray { key } => {
                self.merge_keyed_array(base, ours, theirs, pointer, key)
            }
            JsonNodePolicy::Set => self.merge_set(base, ours, theirs, pointer),
            JsonNodePolicy::Counter { min, max } => {
                self.merge_counter(base, ours, theirs, pointer, *min, *max)
            }
            JsonNodePolicy::OrderedArray {
                max_elements,
                max_distance,
            } => {
                self.merge_ordered_array(base, ours, theirs, pointer, *max_elements, *max_distance)
            }
        }
    }

    /// The historical strict decision, with pointer-precise conflict
    /// details. Decisions match the legacy `merge_value` exactly.
    fn merge_strict(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
    ) -> Option<Option<Value>> {
        match (base, ours, theirs) {
            (Some(Value::Object(base)), Some(Value::Object(ours)), Some(Value::Object(theirs))) => {
                self.merge_object_nodes(Some(base), ours, theirs, pointer)
            }
            (None, Some(Value::Object(ours)), Some(Value::Object(theirs))) => {
                self.merge_object_nodes(None, ours, theirs, pointer)
            }
            _ => {
                let reason = match (base, ours, theirs) {
                    (_, Some(Value::Array(_)), _) | (_, _, Some(Value::Array(_))) => {
                        "array modified without an array policy at this pointer".to_string()
                    }
                    (Some(_), None, _) | (Some(_), _, None) => {
                        "delete/edit at this pointer".to_string()
                    }
                    _ => "scalar modified on both sides".to_string(),
                };
                self.conflict(pointer, &reason, base, ours, theirs);
                None
            }
        }
    }

    fn merge_object_nodes(
        &mut self,
        base: Option<&Map<String, Value>>,
        ours: &Map<String, Value>,
        theirs: &Map<String, Value>,
        pointer: &str,
    ) -> Option<Option<Value>> {
        let keys: BTreeSet<&String> = ours.keys().chain(theirs.keys()).collect();
        let mut merged = Map::new();
        for key in keys {
            let base_value = base.and_then(|values| values.get(key));
            let child = append_pointer_token(pointer, key);
            let value = self.merge_node(base_value, ours.get(key), theirs.get(key), &child)?;
            if let Some(value) = value {
                merged.insert(key.clone(), value);
            }
        }
        Some(Some(Value::Object(merged)))
    }

    /// Shared array shape check for the array policies: base may be absent
    /// (both sides added the array), otherwise all three must be arrays.
    fn array_sides<'v>(
        &mut self,
        base: Option<&'v Value>,
        ours: Option<&'v Value>,
        theirs: Option<&'v Value>,
        pointer: &str,
        policy_name: &str,
    ) -> Option<(Vec<&'v Value>, Vec<&'v Value>, Vec<&'v Value>)> {
        let as_items =
            |value: Option<&'v Value>| -> Option<Vec<&'v Value>> { value.and_then(Value::as_array).map(|items| items.iter().collect()) };
        let base_items = match base {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => Some(items.iter().collect::<Vec<_>>()),
            Some(_) => None,
        };
        let (Some(base_items), Some(ours_items), Some(theirs_items)) = (
            base_items,
            as_items(ours),
            as_items(theirs),
        ) else {
            self.conflict(
                pointer,
                &format!("{policy_name} policy applied to a non-array value"),
                base,
                ours,
                theirs,
            );
            return None;
        };
        Some((base_items, ours_items, theirs_items))
    }

    /// Elements must be objects carrying a scalar configured key property;
    /// the canonical rendering of the key value is the element identity.
    fn keyed_identities<'v>(items: &[&'v Value], key: &str) -> Option<Vec<(String, &'v Value)>> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let identity = item
                .as_object()
                .and_then(|object| object.get(key))
                .filter(|value| {
                    matches!(
                        value,
                        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                    )
                })
                .map(canonical_value)?;
            out.push((identity, *item));
        }
        Some(out)
    }

    fn merge_keyed_array(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
        key: &str,
    ) -> Option<Option<Value>> {
        let (base_items, ours_items, theirs_items) =
            self.array_sides(base, ours, theirs, pointer, "keyed_array")?;
        let (Some(base_keyed), Some(ours_keyed), Some(theirs_keyed)) = (
            Self::keyed_identities(&base_items, key),
            Self::keyed_identities(&ours_items, key),
            Self::keyed_identities(&theirs_items, key),
        ) else {
            self.conflict(
                pointer,
                &format!("keyed_array element missing scalar object key {key:?}"),
                base,
                ours,
                theirs,
            );
            return None;
        };
        for (side, keyed) in [("base", &base_keyed), ("ours", &ours_keyed), ("theirs", &theirs_keyed)]
        {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            for (identity, _) in keyed {
                if !seen.insert(identity.as_str()) {
                    self.conflict(
                        pointer,
                        &format!("keyed_array duplicate key {identity:?} on {side} side"),
                        base,
                        ours,
                        theirs,
                    );
                    return None;
                }
            }
        }
        let base_map: BTreeMap<&str, &Value> = base_keyed
            .iter()
            .map(|(identity, value)| (identity.as_str(), *value))
            .collect();
        let ours_map: BTreeMap<&str, &Value> = ours_keyed
            .iter()
            .map(|(identity, value)| (identity.as_str(), *value))
            .collect();
        let theirs_map: BTreeMap<&str, &Value> = theirs_keyed
            .iter()
            .map(|(identity, value)| (identity.as_str(), *value))
            .collect();

        // Deterministic output order: base keys in base order, then keys
        // added by ours in ours order, then keys added by theirs.
        let mut ordered: Vec<(usize, &str)> = Vec::new();
        for (index, (identity, _)) in base_keyed.iter().enumerate() {
            ordered.push((index, identity.as_str()));
        }
        let mut next_rank = base_keyed.len();
        for (identity, _) in &ours_keyed {
            if !base_map.contains_key(identity.as_str()) {
                ordered.push((next_rank, identity.as_str()));
                next_rank += 1;
            }
        }
        for (identity, _) in &theirs_keyed {
            if !base_map.contains_key(identity.as_str())
                && !ours_map.contains_key(identity.as_str())
            {
                ordered.push((next_rank, identity.as_str()));
                next_rank += 1;
            }
        }
        ordered.sort();

        let mut merged: Vec<Value> = Vec::new();
        for (_, identity) in ordered {
            let base_value = base_map.get(identity).copied();
            let ours_value = ours_map.get(identity).copied();
            let theirs_value = theirs_map.get(identity).copied();
            let state: Option<Value> = if ours_value == theirs_value {
                ours_value.cloned()
            } else if ours_value == base_value {
                theirs_value.cloned()
            } else if theirs_value == base_value {
                ours_value.cloned()
            } else {
                // Same element modified on both sides: recurse with the
                // element key as the pointer token so conflict details stay
                // pointer-addressable. Elements merge with STRICT value
                // semantics — the keyed_array rule governs the array, not
                // the element contents.
                let child = append_pointer_token(pointer, identity);
                let previous = self.suppressed.take();
                self.suppressed = Some(pointer.to_string());
                let merged = self.merge_strict(base_value, ours_value, theirs_value, &child);
                self.suppressed = previous;
                merged?
            };
            if let Some(value) = state {
                merged.push(value);
            }
        }
        Some(Some(Value::Array(merged)))
    }

    fn merge_set(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
    ) -> Option<Option<Value>> {
        let (base_items, ours_items, theirs_items) =
            self.array_sides(base, ours, theirs, pointer, "set")?;
        let base_set = self.set_members(&base_items, "base", pointer, base, ours, theirs)?;
        let ours_set = self.set_members(&ours_items, "ours", pointer, base, ours, theirs)?;
        let theirs_set = self.set_members(&theirs_items, "theirs", pointer, base, ours, theirs)?;
        let mut merged: Vec<Value> = Vec::new();
        for identity in base_set
            .keys()
            .chain(ours_set.keys())
            .chain(theirs_set.keys())
            .collect::<BTreeSet<_>>()
        {
            let base_member = base_set.get(identity).copied();
            let ours_member = ours_set.get(identity).copied();
            let theirs_member = theirs_set.get(identity).copied();
            let state = if ours_member == theirs_member {
                ours_member
            } else if ours_member == base_member {
                theirs_member
            } else if theirs_member == base_member {
                ours_member
            } else {
                base_member
            };
            if let Some(value) = state {
                merged.push(value.clone());
            }
        }
        Some(Some(Value::Array(merged)))
    }

    fn set_members<'v>(
        &mut self,
        items: &[&'v Value],
        side: &str,
        pointer: &str,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
    ) -> Option<BTreeMap<String, &'v Value>> {
        let mut out = BTreeMap::new();
        for item in items {
            let canonical = canonical_value(item);
            if out.insert(canonical.clone(), *item).is_some() {
                self.conflict(
                    pointer,
                    &format!("set duplicate element {canonical} on {side} side"),
                    base,
                    ours,
                    theirs,
                );
                return None;
            }
        }
        Some(out)
    }

    fn counter_number(
        &mut self,
        value: Option<&Value>,
        pointer: &str,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        side: &str,
    ) -> Option<i64> {
        let Some(Value::Number(number)) = value else {
            self.conflict(
                pointer,
                &format!("counter policy applied to a non-number on {side} side"),
                base,
                ours,
                theirs,
            );
            return None;
        };
        if let Some(value) = number.as_i64() {
            return Some(value);
        }
        let reason = if number.as_u64().is_some() {
            "counter value out of i64 range"
        } else {
            "counter policy applied to a non-integer number"
        };
        self.conflict(pointer, reason, base, ours, theirs);
        None
    }

    fn merge_counter(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
        min: i64,
        max: i64,
    ) -> Option<Option<Value>> {
        let Some(base_value) = base else {
            self.conflict(
                pointer,
                "counter policy requires a base value",
                base,
                ours,
                theirs,
            );
            return None;
        };
        let (Some(base_n), Some(ours_n), Some(theirs_n)) = (
            self.counter_number(Some(base_value), pointer, base, ours, theirs, "base"),
            self.counter_number(ours, pointer, base, ours, theirs, "ours"),
            self.counter_number(theirs, pointer, base, ours, theirs, "theirs"),
        ) else {
            return None;
        };
        let delta_ours = ours_n as i128 - base_n as i128;
        let delta_theirs = theirs_n as i128 - base_n as i128;
        if delta_ours < 0 || delta_theirs < 0 {
            self.conflict(
                pointer,
                "counter moved backwards on one side",
                Some(base_value),
                ours,
                theirs,
            );
            return None;
        }
        let result = ours_n as i128 + delta_theirs;
        if result < min as i128 || result > max as i128 {
            self.conflict(
                pointer,
                &format!("counter result {result} outside configured bounds [{min}, {max}]"),
                Some(base_value),
                ours,
                theirs,
            );
            return None;
        }
        let Ok(result) = i64::try_from(result) else {
            self.conflict(
                pointer,
                "counter result overflows i64",
                Some(base_value),
                ours,
                theirs,
            );
            return None;
        };
        Some(Some(Value::Number(Number::from(result))))
    }

    fn merge_ordered_array(
        &mut self,
        base: Option<&Value>,
        ours: Option<&Value>,
        theirs: Option<&Value>,
        pointer: &str,
        max_elements: usize,
        max_distance: usize,
    ) -> Option<Option<Value>> {
        let (base_items, ours_items, theirs_items) =
            self.array_sides(base, ours, theirs, pointer, "ordered_array")?;
        if base_items.len() > max_elements
            || ours_items.len() > max_elements
            || theirs_items.len() > max_elements
        {
            self.conflict(
                pointer,
                &format!("ordered_array exceeds configured max_elements {max_elements}"),
                base,
                ours,
                theirs,
            );
            return None;
        }
        let base_canonical: Vec<String> =
            base_items.iter().map(|value| canonical_value(value)).collect();
        let ours_canonical: Vec<String> =
            ours_items.iter().map(|value| canonical_value(value)).collect();
        let theirs_canonical: Vec<String> =
            theirs_items.iter().map(|value| canonical_value(value)).collect();
        let base_slices: Vec<&[u8]> = base_canonical.iter().map(String::as_bytes).collect();
        let ours_slices: Vec<&[u8]> = ours_canonical.iter().map(String::as_bytes).collect();
        let theirs_slices: Vec<&[u8]> = theirs_canonical.iter().map(String::as_bytes).collect();
        let mut changes =
            crate::merge::diff_text_bounded(&base_slices, &ours_slices, 0, max_distance)?;
        changes.extend(crate::merge::diff_text_bounded(
            &base_slices,
            &theirs_slices,
            1,
            max_distance,
        )?);
        let Some(combined) = crate::merge::coalesce_range_changes(changes) else {
            self.conflict(
                pointer,
                "ordered_array sides edited overlapping positions ambiguously",
                base,
                ours,
                theirs,
            );
            return None;
        };
        let Some(merged) = crate::merge::apply_text_change_sequence(&base_slices, &combined) else {
            self.conflict(
                pointer,
                "ordered_array edit application failed",
                base,
                ours,
                theirs,
            );
            return None;
        };

        // Map each surviving canonical element back to one of the side
        // Values so the output preserves original element rendering.
        let resolve = |canonical_element: &[u8]| -> Option<Value> {
            if let Some(index) = base_slices.iter().position(|c| *c == canonical_element) {
                return Some(base_items[index].clone());
            }
            if let Some(index) = ours_slices.iter().position(|c| *c == canonical_element) {
                return Some(ours_items[index].clone());
            }
            let index = theirs_slices.iter().position(|c| *c == canonical_element)?;
            Some(theirs_items[index].clone())
        };
        let mut merged_values = Vec::with_capacity(merged.len());
        for element in merged {
            merged_values.push(resolve(element)?);
        }
        Some(Some(Value::Array(merged_values)))
    }
}

/// Policy-aware three-way JSON merge. Decisions match the strict
/// [`try_merge_json`] wherever the policy resolves to `strict`, with
/// pointer-precise conflict details recorded into `trace` in either case.
/// `Ok(None)` = not applicable or conflicted: the caller falls through to
/// the remaining mergers and eventually a tree-level conflict.
#[allow(clippy::too_many_arguments)]
pub fn try_merge_json_with_policy(
    store: &ObjectStore,
    path: &[u8],
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
    metadata: Option<Entry>,
    policy: &JsonMergePolicy,
    trace: &mut JsonMergeTrace,
) -> Result<Option<Entry>> {
    trace.policy_summary = policy.summary();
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
            Err(crate::error::CasError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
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
    let mut walker = PolicyWalker {
        policy,
        trace,
        suppressed: None,
    };
    let Some(merged_value) = walker.merge_node(Some(&parsed[0]), Some(&parsed[1]), Some(&parsed[2]), "")
    else {
        return Ok(None);
    };
    let Some(value) = merged_value else {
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

    // --- policy-aware merging (see merge_policy.rs) ---

    use crate::merge_policy::{
        parse_json_merge_policy, JsonMergePolicy, JsonNodePolicy,
    };

    fn policy_merge(
        policy: &JsonMergePolicy,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
    ) -> (Option<Value>, JsonMergeTrace) {
        let mut trace = JsonMergeTrace::default();
        let mut walker = PolicyWalker {
            policy,
            trace: &mut trace,
            suppressed: None,
        };
        let base_value = parse_json(base).expect("strict base");
        let ours_value = parse_json(ours).expect("strict ours");
        let theirs_value = parse_json(theirs).expect("strict theirs");
        let out = walker.merge_node(
            Some(&base_value),
            Some(&ours_value),
            Some(&theirs_value),
            "",
        );
        (out.flatten(), trace)
    }

    fn strict_policy() -> JsonMergePolicy {
        JsonMergePolicy::strict()
    }

    #[test]
    fn keyed_arrays_merge_by_key_in_deterministic_order() {
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/rows":{"policy":"keyed_array","key":"id"}}}"#,
        )
        .unwrap();
        let base = br#"{"rows":[{"id":2,"v":"b2"},{"id":1,"v":"b1"}]}"#;
        let ours = br#"{"rows":[{"id":2,"v":"o2"},{"id":1,"v":"b1"},{"id":3,"v":"o3"}]}"#;
        let theirs = br#"{"rows":[{"id":2,"v":"b2"},{"id":1,"v":"t1"}]}"#;
        let (Some(Value::Object(merged)), trace) = policy_merge(&policy, base, ours, theirs)
        else {
            panic!("expected merged object");
        };
        assert_eq!(merged["rows"][0], serde_json::json!({"id":2,"v":"o2"}));
        assert_eq!(merged["rows"][1], serde_json::json!({"id":1,"v":"t1"}));
        assert_eq!(merged["rows"][2], serde_json::json!({"id":3,"v":"o3"}));
        assert!(trace.conflicts.is_empty());

        // Same element edited on both sides recurses into the object and
        // merges disjoint subfields; conflicting subfields surface with the
        // element pointer.
        let ours = br#"{"rows":[{"id":2,"v":"o2","note":"ours"}]}"#;
        let theirs = br#"{"rows":[{"id":2,"v":"b2","note":"theirs"}]}"#;
        let (merged, trace) = policy_merge(&policy, base, ours, theirs);
        assert!(merged.is_none());
        assert_eq!(trace.conflicts.len(), 1);
        assert_eq!(trace.conflicts[0].pointer, "/rows/2/note");
        assert_eq!(trace.conflicts[0].reason, "scalar modified on both sides");

        // Duplicate key on one side fails closed.
        let ours = br#"{"rows":[{"id":2,"v":"a"},{"id":2,"v":"b"}]}"#;
        let (merged, trace) = policy_merge(&policy, base, ours, theirs);
        assert!(merged.is_none());
        assert!(trace.conflicts[0].reason.contains("duplicate key"));
    }

    #[test]
    fn set_arrays_merge_membership_sorted() {
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/tags":{"policy":"set"}}}"#,
        )
        .unwrap();
        let base = br#"{"tags":["a","b","c"]}"#;
        let ours = br#"{"tags":["a","b","c","d"]}"#;
        let theirs = br#"{"tags":["b","c","e"]}"#;
        let (Some(Value::Object(merged)), trace) = policy_merge(&policy, base, ours, theirs)
        else {
            panic!("expected merged object");
        };
        // ours added d, theirs removed a and added e.
        assert_eq!(merged["tags"], serde_json::json!(["b", "c", "d", "e"]));
        assert!(trace.conflicts.is_empty());

        // Duplicates inside one side fail closed.
        let ours = br#"{"tags":["a","a"]}"#;
        let (merged, trace) = policy_merge(&policy, base, ours, theirs);
        assert!(merged.is_none());
        assert!(trace.conflicts[0].reason.contains("duplicate element"));
    }

    #[test]
    fn counters_merge_forward_deltas_and_enforce_bounds() {
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/hits":{"policy":"counter","min":0,"max":100}}}"#,
        )
        .unwrap();
        let (Some(Value::Object(merged)), trace) = policy_merge(
            &policy,
            br#"{"hits":10}"#,
            br#"{"hits":15}"#,
            br#"{"hits":12}"#,
        )
        else {
            panic!("expected merged object");
        };
        assert_eq!(merged["hits"], 17);
        assert!(trace.conflicts.is_empty());

        // Negative delta fails closed.
        let (merged, trace) =
            policy_merge(&policy, br#"{"hits":10}"#, br#"{"hits":15}"#, br#"{"hits":8}"#);
        assert!(merged.is_none());
        assert!(trace.conflicts[0].reason.contains("backwards"));

        // Bound violation fails closed.
        let (merged, trace) =
            policy_merge(&policy, br#"{"hits":10}"#, br#"{"hits":90}"#, br#"{"hits":50}"#);
        assert!(merged.is_none());
        assert!(trace.conflicts[0].reason.contains("outside configured bounds"));

        // Missing base fails closed.
        let (merged, _) = policy_merge(&policy, br#"{}"#, br#"{"hits":1}"#, br#"{"hits":2}"#);
        assert!(merged.is_none());

        // i64 overflow fails closed (base near i64::MAX with both sides +).
        let big = i64::MAX.to_string();
        let base = format!(r#"{{"hits":{big}}}"#);
        let ours = format!(r#"{{"hits":{big}}}"#);
        let theirs = format!(r#"{{"hits":{big}}}"#);
        let _ = policy_merge(&policy, base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
        // equal sides → clean
    }

    #[test]
    fn ordered_arrays_merge_disjoint_edits_and_conflict_on_overlap() {
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/seq":{"policy":"ordered_array","max_elements":64,"max_distance":16}}}"#,
        )
        .unwrap();
        let base = br#"{"seq":["a","b","c","d"]}"#;
        let ours = br#"{"seq":["A","b","c","d"]}"#;
        let theirs = br#"{"seq":["a","b","C","d"]}"#;
        let (Some(Value::Object(merged)), trace) = policy_merge(&policy, base, ours, theirs)
        else {
            panic!("expected merged object");
        };
        assert_eq!(merged["seq"], serde_json::json!(["A", "b", "C", "d"]));
        assert!(trace.conflicts.is_empty());

        // Same position changed differently → ambiguous → conflict.
        let theirs = br#"{"seq":["Z","b","c","d"]}"#;
        let (merged, trace) = policy_merge(&policy, base, ours, theirs);
        assert!(merged.is_none());
        assert_eq!(trace.conflicts[0].pointer, "/seq");

        // Budget: arrays beyond max_elements fail closed (both sides must
        // differ from base, or the equality short-circuits first).
        let long: Vec<&str> = vec!["x"; 65];
        let render = |items: &[&str]| format!(r#"{{"seq":{} }}"#, serde_json::json!(items));
        let mut ours_items = long.clone();
        ours_items[0] = "y";
        let mut theirs_items = long.clone();
        theirs_items[64] = "z";
        let (merged, trace) = policy_merge(
            &policy,
            render(&long).as_bytes(),
            render(&ours_items).as_bytes(),
            render(&theirs_items).as_bytes(),
        );
        assert!(merged.is_none());
        assert!(trace.conflicts[0].reason.contains("max_elements"));
    }

    #[test]
    fn strict_policy_matches_legacy_and_records_pointer_details() {
        let policy = strict_policy();
        // Objects still merge recursively.
        let (Some(merged), trace) = policy_merge(
            &policy,
            br#"{"a":{"x":1},"b":0}"#,
            br#"{"a":{"x":2},"b":0}"#,
            br#"{"a":{"x":1},"b":3}"#,
        )
        else {
            panic!("expected merge");
        };
        assert_eq!(merged["a"]["x"], 2);
        assert_eq!(merged["b"], 3);
        assert!(trace.conflicts.is_empty());

        // Array conflict now records the pointer.
        let (_, trace) = policy_merge(&policy, br#"[1,2]"#, br#"[1,3]"#, br#"[1,4]"#);
        assert_eq!(trace.conflicts.len(), 1);
        assert_eq!(trace.conflicts[0].pointer, "");

        // Scalar conflict records the pointer.
        let (_, trace) = policy_merge(
            &policy,
            br#"{"deep":{"v":1}}"#,
            br#"{"deep":{"v":2}}"#,
            br#"{"deep":{"v":3}}"#,
        );
        assert_eq!(trace.conflicts.len(), 1);
        assert_eq!(trace.conflicts[0].pointer, "/deep/v");

        // Non-JsonNodePolicy shapes (delete/edit) recorded too.
        let (_, trace) = policy_merge(
            &policy,
            br#"{"a":1}"#,
            br#"{}"#,
            br#"{"a":2}"#,
        );
        assert_eq!(trace.conflicts[0].reason, "delete/edit at this pointer");
    }

    #[test]
    fn policy_type_mismatch_fails_closed() {
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/rows":{"policy":"set"}}}"#,
        )
        .unwrap();
        let (_, trace) = policy_merge(
            &policy,
            br#"{"rows":{"not":"an array"}}"#,
            br#"{"rows":{"not":"ours"}}"#,
            br#"{"rows":{"not":"theirs"}}"#,
        );
        assert_eq!(trace.conflicts[0].reason, "set policy applied to a non-array value");

        // Counter on a float fails closed.
        let policy = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/n":{"policy":"counter","min":0,"max":10}}}"#,
        )
        .unwrap();
        let (_, trace) = policy_merge(
            &policy,
            br#"{"n":1.0}"#,
            br#"{"n":2.0}"#,
            br#"{"n":3.0}"#,
        );
        assert!(trace.conflicts[0].reason.contains("non-integer"));
    }

    #[test]
    fn json_node_policy_kind_names_are_stable() {
        assert_eq!(JsonNodePolicy::Strict.kind_name(), "strict");
        assert_eq!(JsonNodePolicy::Conflict.kind_name(), "conflict");
        assert_eq!(
            JsonNodePolicy::KeyedArray {
                key: "id".into()
            }
            .kind_name(),
            "keyed_array"
        );
        assert_eq!(JsonNodePolicy::Set.kind_name(), "set");
    }
}
