use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::hash::Hash;

#[derive(Clone, Debug)]
pub(crate) enum CachePrune {
    Key(Vec<u8>),
    Prefix(Vec<u8>),
}

#[derive(Debug)]
pub(crate) struct ReuseCache {
    base: Arc<BTreeMap<Vec<u8>, Hash>>,
    overlay: Arc<BTreeMap<Vec<u8>, Hash>>,
    dead: Arc<BTreeSet<Vec<u8>>>,
    dead_prefixes: Arc<BTreeSet<Vec<u8>>>,
}

fn child_prefix(dir: &[u8]) -> Vec<u8> {
    if dir == b"/" {
        b"/".to_vec()
    } else {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        prefix
    }
}

fn direct_keys<'a, V>(map: &'a BTreeMap<Vec<u8>, V>, dir: &[u8]) -> Vec<&'a Vec<u8>> {
    let prefix = child_prefix(dir);
    let mut start = prefix.clone();
    let mut out = Vec::new();
    loop {
        let mut jump = None;
        for (path, _) in map.range(start.clone()..) {
            if !path.starts_with(&prefix) {
                break;
            }
            let Some(rest) = path.get(prefix.len()..) else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            if let Some(i) = rest.iter().position(|&b| b == b'/') {
                if i == 0 {
                    continue;
                }
                let Some(child) = path.get(..prefix.len() + i) else {
                    continue;
                };
                let mut bound = child.to_vec();
                bound.push(b'0');
                jump = Some(bound);
                break;
            }
            out.push(path);
        }
        let Some(next) = jump else {
            break;
        };
        start = next;
    }
    out
}

impl ReuseCache {
    pub(crate) fn new(map: BTreeMap<Vec<u8>, Hash>) -> Self {
        Self {
            base: Arc::new(map),
            overlay: Arc::new(BTreeMap::new()),
            dead: Arc::new(BTreeSet::new()),
            dead_prefixes: Arc::new(BTreeSet::new()),
        }
    }

    fn is_dead(&self, key: &[u8]) -> bool {
        if self.dead.contains(key) || self.dead_prefixes.contains(key) {
            return true;
        }
        for (i, &b) in key.iter().enumerate().rev() {
            if b != b'/' {
                continue;
            }
            let ancestor = if i == 0 { &key[..1] } else { &key[..i] };
            if self.dead_prefixes.contains(ancestor) {
                return true;
            }
        }
        false
    }

    pub(crate) fn get(&self, key: &[u8]) -> Option<&Hash> {
        if let Some(hash) = self.overlay.get(key) {
            return Some(hash);
        }
        if self.is_dead(key) {
            return None;
        }
        self.base.get(key)
    }

    pub(crate) fn direct_child_dirs(&self, dir: &[u8]) -> Vec<&Vec<u8>> {
        let base = direct_keys(&self.base, dir);
        let overlay = direct_keys(&self.overlay, dir);
        let mut out = Vec::with_capacity(base.len() + overlay.len());
        let (mut i, mut j) = (0usize, 0usize);
        loop {
            match (base.get(i), overlay.get(j)) {
                (Some(b), Some(o)) => match b.cmp(o) {
                    std::cmp::Ordering::Less => {
                        if !self.is_dead(b) {
                            out.push(*b);
                        }
                        i += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        out.push(*o);
                        j += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        out.push(*o);
                        i += 1;
                        j += 1;
                    }
                },
                (Some(b), None) => {
                    if !self.is_dead(b) {
                        out.push(*b);
                    }
                    i += 1;
                }
                (None, Some(o)) => {
                    out.push(*o);
                    j += 1;
                }
                (None, None) => break,
            }
        }
        out
    }

    pub(crate) fn materialize(&self) -> BTreeMap<Vec<u8>, Hash> {
        let mut map = BTreeMap::new();
        for (key, hash) in self.base.iter() {
            if !self.is_dead(key) {
                map.insert(key.clone(), *hash);
            }
        }
        for (key, hash) in self.overlay.iter() {
            map.insert(key.clone(), *hash);
        }
        map
    }

    fn should_fold(&self) -> bool {
        let changes = self.overlay.len() + self.dead.len() + self.dead_prefixes.len();
        changes > 1024.max(self.base.len() / 4)
    }

    pub(crate) fn apply(&self, delta: BTreeMap<Vec<u8>, Hash>, prune: Vec<CachePrune>) -> Self {
        let mut overlay = (*self.overlay).clone();
        let mut dead = (*self.dead).clone();
        let mut dead_prefixes = (*self.dead_prefixes).clone();
        for (key, hash) in delta {
            overlay.insert(key.clone(), hash);
            dead.remove(&key);
        }
        for item in prune {
            match item {
                CachePrune::Key(key) => {
                    overlay.remove(&key);
                    dead.insert(key);
                }
                CachePrune::Prefix(prefix) => {
                    overlay.remove(&prefix);
                    let mut child_prefix = prefix.clone();
                    child_prefix.push(b'/');
                    let remove: Vec<Vec<u8>> = overlay
                        .range(child_prefix.clone()..)
                        .take_while(|(key, _)| key.starts_with(&child_prefix))
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in remove {
                        overlay.remove(&key);
                    }
                    dead_prefixes.insert(prefix);
                }
            }
        }
        let next = Self {
            base: Arc::clone(&self.base),
            overlay: Arc::new(overlay),
            dead: Arc::new(dead),
            dead_prefixes: Arc::new(dead_prefixes),
        };
        if next.should_fold() {
            Self::new(next.materialize())
        } else {
            next
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::object_hash;

    fn h(tag: &str) -> Hash {
        object_hash(b"tree", tag.as_bytes())
    }

    #[test]
    fn overlay_prune_and_rebirth_match_materialized_truth() {
        let base = [
            (b"/".to_vec(), h("root")),
            (b"/a".to_vec(), h("a0")),
            (b"/a/b".to_vec(), h("b0")),
            (b"/z".to_vec(), h("z")),
        ]
        .into_iter()
        .collect();
        let cache = ReuseCache::new(base);
        let next = cache.apply(
            [(b"/a".to_vec(), h("a1"))].into_iter().collect(),
            vec![CachePrune::Prefix(b"/a/b".to_vec())],
        );
        assert_eq!(next.get(b"/a".as_slice()).copied(), Some(h("a1")));
        assert_eq!(next.get(b"/a/b".as_slice()), None);
        let reborn = next.apply(
            [(b"/a/b".to_vec(), h("b1"))].into_iter().collect(),
            Vec::new(),
        );
        assert_eq!(reborn.get(b"/a/b".as_slice()).copied(), Some(h("b1")));
        assert_eq!(reborn.materialize().len(), 4);
    }

    #[test]
    fn direct_children_skip_descendants_and_keep_malformed_rules() {
        let map = [
            (b"/a".to_vec(), h("a")),
            (b"/a/b".to_vec(), h("ab")),
            (b"/a/b/c".to_vec(), h("abc")),
            (b"/a0".to_vec(), h("a0")),
            (b"/a0/d".to_vec(), h("a0d")),
            (b"/z".to_vec(), h("z")),
            (b"//malformed".to_vec(), h("malformed")),
        ]
        .into_iter()
        .collect();
        let cache = ReuseCache::new(map);
        let children = cache.direct_child_dirs(b"/");
        let has = |path: &[u8]| children.iter().any(|key| key.as_slice() == path);
        assert!(has(b"/a"));
        assert!(has(b"/a0"));
        assert!(has(b"/z"));
        assert!(!has(b"/a/b"));
        assert!(!has(b"/a/b/c"));
        assert!(!has(b"//malformed"));
        let nested = cache.direct_child_dirs(b"/a");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].as_slice(), b"/a/b");
    }

    #[test]
    fn threshold_fold_materializes_a_fresh_base() {
        let cache = ReuseCache::new(BTreeMap::new());
        let delta: BTreeMap<Vec<u8>, Hash> = (0..1025)
            .map(|i| (format!("/d{i}").into_bytes(), h("v")))
            .collect();
        let folded = cache.apply(delta, Vec::new());
        assert!(folded.overlay.is_empty());
        assert_eq!(folded.base.len(), 1025);
        assert_eq!(folded.materialize().len(), 1025);
    }
}
