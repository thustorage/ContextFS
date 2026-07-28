//! Spec Test 6: serialize -> deserialize -> serialize is a fixpoint;
//! hash equality iff tree equality.
use std::collections::BTreeMap;

use agentvfs::hash::Hash;
use agentvfs::tree_serialize::{
    deserialize_tree_entries, serialize_tree_v1, serialize_tree_v2,
};
use agentvfs::working_tree::{Entry, EntryKind};
use proptest::prelude::*;

fn arb_name() -> impl Strategy<Value = Vec<u8>> {
    // names are raw bytes; '/' would change path semantics
    proptest::collection::vec(
        proptest::num::u8::ANY.prop_filter("no slash", |b| *b != b'/'),
        1..=16,
    )
}

fn arb_hash_nonzero() -> impl Strategy<Value = Hash> {
    proptest::array::uniform32(proptest::num::u8::ANY)
        .prop_map(Hash)
        .prop_filter("nonzero", |h| !h.is_zero())
}

fn arb_kind() -> impl Strategy<Value = EntryKind> {
    prop_oneof![
        Just(EntryKind::Blob),
        Just(EntryKind::Tree),
        Just(EntryKind::Symlink),
        Just(EntryKind::Deleted),
    ]
}

fn arb_entry() -> impl Strategy<Value = Entry> {
    (arb_kind(), arb_hash_nonzero(), any::<u32>(), any::<u32>(), any::<u32>())
        .prop_map(|(kind, hash, mode, uid, gid)| Entry {
            kind,
            hash,
            mode,
            uid,
            gid,
            attrs: None, // attrs blocks are content-addressed; None keeps this store-free
        })
}

fn arb_children() -> impl Strategy<Value = Vec<(Vec<u8>, Entry)>> {
    proptest::collection::btree_map(arb_name(), arb_entry(), 0..=64)
        .prop_map(|m: BTreeMap<Vec<u8>, Entry>| m.into_iter().collect())
}

/// v1 drops uid/gid/attrs; project entries to the v1-representable subset.
fn v1_projection(kids: &[(Vec<u8>, Entry)]) -> Vec<(Vec<u8>, Entry)> {
    kids.iter()
        .map(|(n, e)| {
            (
                n.clone(),
                Entry { uid: 0, gid: 0, attrs: None, ..*e },
            )
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn v1_roundtrip_is_fixpoint(kids in arb_children()) {
        let body = serialize_tree_v1(&kids);
        let back = deserialize_tree_entries(&body).expect("deserialize");
        prop_assert_eq!(&back, &v1_projection(&kids));
        let body2 = serialize_tree_v1(&back);
        prop_assert_eq!(body2, body);
    }

    #[test]
    fn v2_roundtrip_is_fixpoint(kids in arb_children()) {
        let body = serialize_tree_v2(&kids);
        let back = deserialize_tree_entries(&body).expect("deserialize");
        prop_assert_eq!(&back, &kids);
        let body2 = serialize_tree_v2(&back);
        prop_assert_eq!(body2, body);
    }

    #[test]
    fn hash_equality_iff_tree_equality(
        a in arb_children(),
        b in arb_children(),
    ) {
        let ha = serialize_tree_v2(&a);
        let hb = serialize_tree_v2(&b);
        // same bytes <=> same trees (canonical encoding: sorted, no padding)
        prop_assert_eq!(ha == hb, a == b);
    }
}
