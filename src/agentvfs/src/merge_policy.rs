//! Versioned structured-merge policies (P-rename/policy task, part C).
//!
//! A [`JsonMergePolicy`] is an explicit, operator-authored configuration that
//! upgrades per-node JSON merging beyond the strict default in
//! [`crate::structured_merge`]. The core never reads a policy from the
//! workspace or any implicit location: callers pass a parsed, validated
//! policy value (typically produced by [`parse_json_merge_policy`] from
//! operator-supplied bytes). Everything here fails closed:
//!
//! * an unknown or unsupported `version` is rejected at parse time;
//! * an unknown `policy` kind name is rejected at deserialization;
//! * a malformed RFC 6901 pointer prefix is rejected at validation;
//! * out-of-range bounds (counter min/max, ordered-array limits) are
//!   rejected at validation;
//! * at merge time a node whose shape does not fit its resolved policy
//!   (e.g. an object under a keyed-array rule) is reported as a conflict,
//!   never silently merged.
//!
//! The strict default (no policy configured) is byte-for-byte the previous
//! behavior of `structured_merge`; policies only extend it where a rule
//! explicitly applies.
//!
//! # RFC 6901 pointers
//!
//! Rule keys and internal node pointers use the escaped wire form of
//! RFC 6901: tokens separated by `/`, `~` escaped as `~0`, `/` as `~1`.
//! [`pointer_matches_prefix`] implements the longest-prefix rule with
//! token-boundary semantics: the rule `/row` does not match the pointer
//! `/rows/0`, while `/rows` matches `/rows/0/key`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{CasError, Result};
use crate::structured_merge::parse_json;

/// The only supported [`JsonMergePolicy`] wire version. A stored or
/// transmitted policy claiming any other version fails closed at parse.
pub const JSON_MERGE_POLICY_VERSION: u32 = 1;

/// Hard ceiling on configured rules; keeps policy resolution bounded.
const MAX_POLICY_RULES: usize = 1024;

/// Per-node structured merge policy. The canonical wire form is internally
/// tagged with a `policy` field so unknown kind names fail deserialization;
/// the parameterless kinds (`strict`, `conflict`, `set`) may also be written as bare
/// kind-name strings for operator convenience. Deserialization is manual
/// and fail-closed: unknown kind names, unknown or missing parameter
/// fields, and non-object/non-string shapes are all rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum JsonNodePolicy {
    /// Recursive object merging; arrays, scalars, delete/edit fail closed.
    /// This is the historical default behavior.
    Strict,
    /// Reject an otherwise automatic three-way merge at this subtree.
    Conflict,
    /// Array of unique-keyed objects merged per key. `key` names the object
    /// property acting as the unique identity (rendered canonically for
    /// numbers/bools). Duplicate keys inside one side's array fail closed.
    /// Output order: base keys in base order, then keys added by ours in
    /// ours order, then keys added by theirs in theirs order.
    KeyedArray { key: String },
    /// Array treated as a set of canonically-rendered elements. Membership
    /// is merged three-way per element; output is sorted by the canonical
    /// rendering. Duplicate elements within one side fail closed.
    Set,
    /// Integer counter. Both sides must move the value forward from base
    /// (negative deltas fail closed); the result is ours plus theirs'
    /// delta, checked against `min`/`max` and the i64 range.
    Counter { min: i64, max: i64 },
    /// Positionally-ordered array merged with a bounded element-level edit
    /// script (Myers over canonical element renderings). Disjoint edits
    /// merge; ambiguous overlaps conflict. Arrays longer than `max_elements`
    /// and edit distances beyond `max_distance` fail closed.
    OrderedArray {
        max_elements: usize,
        max_distance: usize,
    },
}

/// Fail-closed wire deserialization: bare kind-name strings for the
/// parameterless kinds, or the fully tagged object with exact parameter
/// fields (unknown kind names, unknown fields, missing parameters all
/// rejected).
impl<'de> Deserialize<'de> for JsonNodePolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let error = |message: String| serde::de::Error::custom(message);
        match value {
            serde_json::Value::String(name) => match name.as_str() {
                "strict" => Ok(JsonNodePolicy::Strict),
                "conflict" => Ok(JsonNodePolicy::Conflict),
                "set" => Ok(JsonNodePolicy::Set),
                other => Err(error(format!(
                    "policy kind {other:?} requires its parameter object"
                ))),
            },
            serde_json::Value::Object(ref fields) => {
                let kind = fields
                    .get("policy")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| error("policy object requires a \"policy\" kind".to_string()))?;
                let has_unknown = |allowed: &[&str]| {
                    fields.keys().any(|field| {
                        field != "policy" && !allowed.contains(&field.as_str())
                    })
                };
                let missing = |name: &str| {
                    error(format!("policy kind {kind:?} requires a {name:?} field"))
                };
                match kind {
                    "strict" if !has_unknown(&[]) => Ok(JsonNodePolicy::Strict),
                    "conflict" if !has_unknown(&[]) => Ok(JsonNodePolicy::Conflict),
                    "set" if !has_unknown(&[]) => Ok(JsonNodePolicy::Set),
                    "keyed_array" => {
                        if has_unknown(&["key"]) {
                            return Err(error("keyed_array allows only a \"key\" field".into()));
                        }
                        let key = fields
                            .get("key")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| missing("key"))?;
                        Ok(JsonNodePolicy::KeyedArray {
                            key: key.to_string(),
                        })
                    }
                    "counter" => {
                        if has_unknown(&["min", "max"]) {
                            return Err(
                                error("counter allows only \"min\" and \"max\" fields".into())
                            );
                        }
                        let min = fields
                            .get("min")
                            .and_then(serde_json::Value::as_i64)
                            .ok_or_else(|| missing("min"))?;
                        let max = fields
                            .get("max")
                            .and_then(serde_json::Value::as_i64)
                            .ok_or_else(|| missing("max"))?;
                        Ok(JsonNodePolicy::Counter { min, max })
                    }
                    "ordered_array" => {
                        if has_unknown(&["max_elements", "max_distance"]) {
                            return Err(error(
                                "ordered_array allows only \"max_elements\" and \
                                 \"max_distance\" fields"
                                    .into(),
                            ));
                        }
                        let max_elements = fields
                            .get("max_elements")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(|| missing("max_elements"))?;
                        let max_distance = fields
                            .get("max_distance")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(|| missing("max_distance"))?;
                        Ok(JsonNodePolicy::OrderedArray {
                            max_elements: usize::try_from(max_elements)
                                .map_err(|_| error("max_elements exceeds usize".into()))?,
                            max_distance: usize::try_from(max_distance)
                                .map_err(|_| error("max_distance exceeds usize".into()))?,
                        })
                    }
                    other => Err(error(format!("unknown policy kind {other:?}"))),
                }
            }
            _ => Err(error(
                "policy must be a kind string or a {\"policy\": ...} object".to_string()
            )),
        }
    }
}

impl JsonNodePolicy {
    /// Canonical name used in decision reports and policy summaries.
    pub fn kind_name(&self) -> &'static str {
        match self {
            JsonNodePolicy::Strict => "strict",
            JsonNodePolicy::Conflict => "conflict",
            JsonNodePolicy::KeyedArray { .. } => "keyed_array",
            JsonNodePolicy::Set => "set",
            JsonNodePolicy::Counter { .. } => "counter",
            JsonNodePolicy::OrderedArray { .. } => "ordered_array",
        }
    }

    fn validate(&self) -> Result<()> {        match self {
            JsonNodePolicy::Strict | JsonNodePolicy::Conflict => Ok(()),
            JsonNodePolicy::KeyedArray { key } => {
                if key.is_empty() {
                    return Err(CasError::InvalidInput(
                        "json merge policy keyed_array requires a non-empty key".into(),
                    ));
                }
                if key.len() > 256 {
                    return Err(CasError::InvalidInput(
                        "json merge policy keyed_array key exceeds 256 bytes".into(),
                    ));
                }
                Ok(())
            }
            JsonNodePolicy::Set => Ok(()),
            JsonNodePolicy::Counter { min, max } => {
                if min > max {
                    return Err(CasError::InvalidInput(
                        "json merge policy counter requires min <= max".into(),
                    ));
                }
                Ok(())
            }
            JsonNodePolicy::OrderedArray {
                max_elements,
                max_distance,
            } => {
                if *max_elements == 0 || *max_elements > 65536 {
                    return Err(CasError::InvalidInput(
                        "json merge policy ordered_array max_elements must be in 1..=65536".into(),
                    ));
                }
                if *max_distance == 0 || *max_distance > 4096 {
                    return Err(CasError::InvalidInput(
                        "json merge policy ordered_array max_distance must be in 1..=4096".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Versioned JSON merge policy: a default node policy plus per-pointer
/// rules resolved by the RFC 6901 longest-prefix rule. Rules map ESCAPED
/// pointer prefixes to policies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonMergePolicy {
    pub version: u32,
    /// Applied at every node whose pointer matches no rule.
    pub default: JsonNodePolicy,
    /// Escaped pointer prefix (e.g. `/rows`, `/a~1b`, `""` for the root)
    /// to node policy. Longer matching prefixes win; a longer prefix never
    /// loses to a shorter one regardless of insertion order.
    #[serde(default)]
    pub rules: BTreeMap<String, JsonNodePolicy>,
}

impl JsonMergePolicy {
    /// The all-strict policy: decisions identical to the legacy strict
    /// merger, but routed through the policy machinery (and therefore
    /// producing pointer-precise conflict details).
    pub fn strict() -> Self {
        JsonMergePolicy {
            version: JSON_MERGE_POLICY_VERSION,
            default: JsonNodePolicy::Strict,
            rules: BTreeMap::new(),
        }
    }

    /// Fail-closed validation: version, rule-pointer syntax, bounds.
    pub fn validate(&self) -> Result<()> {
        if self.version != JSON_MERGE_POLICY_VERSION {
            return Err(CasError::InvalidInput(format!(
                "json merge policy version {} unsupported (expected {JSON_MERGE_POLICY_VERSION})",
                self.version
            )));
        }
        if self.rules.len() > MAX_POLICY_RULES {
            return Err(CasError::InvalidInput(format!(
                "json merge policy has {} rules, exceeding {MAX_POLICY_RULES}",
                self.rules.len()
            )));
        }
        for pointer in self.rules.keys() {
            validate_pointer(pointer)?;
        }
        self.default.validate()?;
        for policy in self.rules.values() {
            policy.validate()?;
        }
        Ok(())
    }

    /// Resolve the policy for a node at `pointer` (escaped wire form) with
    /// the RFC 6901 longest-prefix rule. A rule matches when it equals the
    /// pointer or the pointer continues the rule at a `/` token boundary.
    /// Longer prefixes win; equal-length matches are impossible because
    /// rule keys are unique map keys.
    pub fn resolve(&self, pointer: &str) -> &JsonNodePolicy {
        let mut best: Option<&JsonNodePolicy> = None;
        let mut best_len: Option<usize> = None;
        for (prefix, policy) in &self.rules {
            if pointer_matches_prefix(pointer, prefix)
                && best_len.is_none_or(|len| prefix.len() > len)
            {
                best = Some(policy);
                best_len = Some(prefix.len());
            }
        }
        best.unwrap_or(&self.default)
    }

    /// Canonical one-line summary for decision reports: `default=<kind>`
    /// followed by ` <pointer>=<kind>` per rule in sorted pointer order.
    pub fn summary(&self) -> String {
        let mut out = format!("default={}", self.default.kind_name());
        for (pointer, policy) in &self.rules {
            out.push_str(&format!(" {pointer}={}", policy.kind_name()));
        }
        out
    }
}

/// Parse and validate a policy from strict JSON bytes. Duplicate object
/// keys are rejected (the strict parser), unknown policy kinds and
/// versions fail closed, and bounds are checked.
pub fn parse_json_merge_policy(bytes: &[u8]) -> Result<JsonMergePolicy> {
    let value = parse_json(bytes).ok_or_else(|| {
        CasError::InvalidInput("json merge policy is not strict JSON".to_string())
    })?;
    let policy: JsonMergePolicy = serde_json::from_value(value)
        .map_err(|error| CasError::InvalidInput(format!("json merge policy: {error}")))?;
    policy.validate()?;
    Ok(policy)
}

/// Validate an escaped RFC 6901 pointer. Empty is valid (whole document).
/// Every non-empty pointer starts with `/`; `~` only appears as `~0`/`~1`.
pub fn validate_pointer(pointer: &str) -> Result<()> {
    if pointer.is_empty() {
        return Ok(());
    }
    let bytes = pointer.as_bytes();
    if bytes[0] != b'/' {
        return Err(CasError::InvalidInput(format!(
            "json merge policy rule {pointer:?} is not an RFC 6901 pointer (must start with '/')"
        )));
    }
    let mut index = 1;
    while index < bytes.len() {
        if bytes[index] == b'~' {
            match bytes.get(index + 1) {
                Some(b'0') | Some(b'1') => index += 2,
                _ => {
                    return Err(CasError::InvalidInput(format!(
                        "json merge policy rule {pointer:?} has an invalid ~ escape"
                    )));
                }
            }
        } else {
            index += 1;
        }
    }
    Ok(())
}

/// Escape one reference token for the wire form (`~`→`~0`, `/`→`~1`).
pub fn escape_pointer_token(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    for ch in token.chars() {
        match ch {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            other => out.push(other),
        }
    }
    out
}

/// Append an escaped token to an escaped pointer: `""` + `a` → `/a`,
/// `/a` + `b` → `/a/b`.
pub fn append_pointer_token(pointer: &str, token: &str) -> String {
    let mut out = String::with_capacity(pointer.len() + token.len() + 2);
    out.push_str(pointer);
    out.push('/');
    out.push_str(&escape_pointer_token(token));
    out
}

/// Longest-prefix matcher with token boundaries: `prefix` matches
/// `pointer` when equal, or when `pointer` extends it exactly at a `/`
/// (so `/row` does not match `/rows`). The empty prefix matches everything.
pub fn pointer_matches_prefix(pointer: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if !pointer.is_startswith_bytes(prefix) {
        return false;
    }
    pointer.len() == prefix.len() || pointer.as_bytes()[prefix.len()] == b'/'
}

trait StartsWithBytes {
    fn is_startswith_bytes(&self, prefix: &str) -> bool;
}

impl StartsWithBytes for str {
    fn is_startswith_bytes(&self, prefix: &str) -> bool {
        self.as_bytes().starts_with(prefix.as_bytes())
    }
}

/// Canonical rendering of a JSON value used as set element identity and
/// keyed-array key material: compact `serde_json` form, which is
/// deterministic for a given value (object keys are BTree-ordered by the
/// strict parser's Map).
pub fn canonical_value(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unrenderable>".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_prefix_matching_respects_token_boundaries() {
        assert!(pointer_matches_prefix("/rows/0/id", "/rows"));
        assert!(pointer_matches_prefix("/rows", "/rows"));
        assert!(!pointer_matches_prefix("/rowsX", "/rows"));
        assert!(pointer_matches_prefix("/anything", ""));
        assert!(pointer_matches_prefix("/a~1b/c", "/a~1b"));
        assert!(!pointer_matches_prefix("/a", "/a~1b"));
        assert!(!pointer_matches_prefix("/rows/0", "/rows/"));
        assert!(pointer_matches_prefix("/rows//0", "/rows/"));
        assert!(!pointer_matches_prefix("/anything", "/"));
        assert!(pointer_matches_prefix("/", "/"));
        assert!(pointer_matches_prefix("//child", "/"));
    }

    #[test]
    fn longest_prefix_rule_wins_regardless_of_map_order() {
        let policy = JsonMergePolicy {
            version: 1,
            default: JsonNodePolicy::Strict,
            rules: BTreeMap::from([
                (
                    "/rows".to_string(),
                    JsonNodePolicy::KeyedArray {
                        key: "id".to_string(),
                    },
                ),
                (
                    "/rows/0".to_string(),
                    JsonNodePolicy::Set,
                ),
            ]),
        };
        assert_eq!(policy.resolve("/rows/3").kind_name(), "keyed_array");
        assert_eq!(policy.resolve("/rows/0").kind_name(), "set");
        assert_eq!(policy.resolve("/rows/0/x").kind_name(), "set");
        assert_eq!(policy.resolve("/other").kind_name(), "strict");
    }

    #[test]
    fn parse_rejects_unknown_version_and_policy_kinds() {
        assert!(parse_json_merge_policy(br#"{"version":2,"default":"strict"}"#).is_err());
        assert!(parse_json_merge_policy(
            br#"{"version":1,"default":{"policy":"mystery"}}"#
        )
        .is_err());
        assert!(parse_json_merge_policy(br#"{"version":1,"default":"strict","rules":{"/x":{"policy":"counter","min":5,"max":1}}}"#).is_err());
        assert!(parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/x":{"policy":"keyed_array","key":""}}}"#
        )
        .is_err());
        assert!(parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/x":{"policy":"ordered_array","max_elements":0,"max_distance":8}}}"#
        )
        .is_err());
        // Malformed pointer prefix.
        assert!(parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"rows":{"policy":"set"}}}"#
        )
        .is_err());
        assert!(parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/bad~escape":{"policy":"set"}}}"#
        )
        .is_err());
        // Duplicate keys never survive the strict parser.
        assert!(parse_json_merge_policy(br#"{"version":1,"default":"strict","default":"set"}"#)
            .is_err());
        let ok = parse_json_merge_policy(
            br#"{"version":1,"default":"strict","rules":{"/rows":{"policy":"keyed_array","key":"id"},"/tags":{"policy":"set"}}}"#,
        )
        .unwrap();
        assert_eq!(ok.summary(), "default=strict /rows=keyed_array /tags=set");
    }

    #[test]
    fn pointer_token_roundtrip() {
        assert_eq!(escape_pointer_token("a/b~c"), "a~1b~0c");
        assert_eq!(escape_pointer_token("计数/✓"), "计数~1✓");
        assert_eq!(append_pointer_token("", "x"), "/x");
        assert_eq!(append_pointer_token("/x", "y/z"), "/x/y~1z");
        validate_pointer("/x/y~1z").unwrap();
        validate_pointer("").unwrap();
        assert!(validate_pointer("x").is_err());
        assert!(validate_pointer("/x~").is_err());
    }
}
