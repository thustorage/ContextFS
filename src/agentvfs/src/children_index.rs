use std::collections::BTreeMap;
use std::sync::Arc;

use crate::working_tree::Entry;

#[derive(Clone, Debug)]
pub(crate) struct ChildRecord {
    pub(crate) raw: Vec<u8>,
    pub(crate) name: Vec<u8>,
    pub(crate) entry: Entry,
    pub(crate) malformed: bool,
}

type DirChildren = BTreeMap<Vec<u8>, Vec<ChildRecord>>;

#[derive(Clone, Debug, Default)]
pub(crate) struct ChildrenIndex {
    children: Arc<BTreeMap<Vec<u8>, DirChildren>>,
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

fn join_child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut raw = child_prefix(dir);
    raw.extend_from_slice(name);
    raw
}

fn split(raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (parent, name): (&[u8], &[u8]) = match raw.iter().rposition(|&b| b == b'/') {
        None => (b"/", raw),
        Some(0) => (b"/", raw.get(1..)?),
        Some(i) => (raw.get(..i)?, raw.get(i + 1..)?),
    };
    if name.is_empty() {
        return None;
    }
    Some((parent.to_vec(), name.to_vec()))
}

impl ChildrenIndex {
    #[cfg(test)]
    pub(crate) fn from_entries(entries: &BTreeMap<Vec<u8>, Entry>) -> Self {
        let mut index = Self::default();
        for (raw, entry) in entries {
            index.insert(raw, *entry);
        }
        index
    }

    pub(crate) fn insert(&mut self, raw: &[u8], entry: Entry) {
        self.remove(raw);
        let Some((parent, name)) = split(raw) else {
            return;
        };
        if !raw.starts_with(&child_prefix(&parent)) {
            return;
        }
        let join = join_child(&parent, &name);
        let record = ChildRecord {
            raw: raw.to_vec(),
            name,
            entry,
            malformed: raw != join,
        };
        Arc::make_mut(&mut self.children)
            .entry(parent)
            .or_default()
            .entry(record.name.clone())
            .or_default()
            .push(record);
    }

    pub(crate) fn remove(&mut self, raw: &[u8]) {
        let Some((parent, name)) = split(raw) else {
            return;
        };
        if !self.children.contains_key(&parent) {
            return;
        }
        let names = Arc::make_mut(&mut self.children)
            .get_mut(&parent)
            .expect("checked parent");
        if let Some(records) = names.get_mut(&name) {
            records.retain(|record| record.raw != raw);
            if records.is_empty() {
                names.remove(&name);
            }
        }
        if names.is_empty() {
            Arc::make_mut(&mut self.children).remove(&parent);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.children = Arc::new(BTreeMap::new());
    }

    pub(crate) fn contains(&self, dir: &[u8]) -> bool {
        self.children.contains_key(dir)
    }

    pub(crate) fn ensure_dir(&mut self, dir: &[u8]) {
        Arc::make_mut(&mut self.children)
            .entry(dir.to_vec())
            .or_default();
    }

    // Callers install only missing directories, so this cannot replace a
    // populated bucket; lazy builds accumulate across queries.
    pub(crate) fn extend(&mut self, other: Self) {
        for (dir, children) in other.children.iter() {
            Arc::make_mut(&mut self.children).insert(dir.clone(), children.clone());
        }
    }

    pub(crate) fn get(&self, dir: &[u8]) -> Option<&BTreeMap<Vec<u8>, Vec<ChildRecord>>> {
        self.children.get(dir)
    }

    pub(crate) fn merged<'a>(&'a self, dir: &[u8], delta: &'a Self) -> Vec<&'a ChildRecord> {
        let mut records = BTreeMap::new();
        if let Some(children) = self.get(dir) {
            for group in children.values() {
                for record in group {
                    records.insert(record.raw.as_slice(), record);
                }
            }
        }
        if let Some(children) = delta.get(dir) {
            for group in children.values() {
                for record in group {
                    records.insert(record.raw.as_slice(), record);
                }
            }
        }
        records.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::object_hash;
    use crate::working_tree::EntryKind;

    fn entry() -> Entry {
        Entry {
            kind: EntryKind::Tree,
            hash: object_hash(b"tree", b"x"),
            mode: 0o040755,
            uid: 0,
            gid: 0,
            attrs: None,
        }
    }

    #[test]
    fn merged_is_delta_wins_by_raw_path_not_by_name() {
        let base = ChildrenIndex::from_entries(
            &[
                (b"/a".to_vec(), entry()),
                (b"//a".to_vec(), entry()),
                (b"/a/b".to_vec(), entry()),
            ]
            .into_iter()
            .collect(),
        );
        let mut delta = ChildrenIndex::default();
        let mut changed = entry();
        changed.mode = 0o040700;
        delta.insert(b"//a", changed);
        let merged = base.merged(b"/", &delta);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|record| record.raw == b"/a"));
        assert!(merged
            .iter()
            .any(|record| record.raw == b"//a" && record.entry.mode == 0o040700));
        assert!(merged.iter().any(|record| record.malformed));
    }

    #[test]
    fn extend_and_clone_keep_independent_snapshots() {
        let mut index =
            ChildrenIndex::from_entries(&[(b"/a/x".to_vec(), entry())].into_iter().collect());
        index.extend(ChildrenIndex::from_entries(
            &[(b"/b/y".to_vec(), entry())].into_iter().collect(),
        ));
        let snapshot = index.clone();
        index.insert(b"/b/z", entry());
        index.remove(b"/a/x");
        assert_eq!(snapshot.get(b"/a".as_slice()).unwrap().len(), 1);
        assert_eq!(snapshot.get(b"/b".as_slice()).unwrap().len(), 1);
        assert!(index.get(b"/a".as_slice()).is_none());
        assert_eq!(index.get(b"/b".as_slice()).unwrap().len(), 2);
    }
}
