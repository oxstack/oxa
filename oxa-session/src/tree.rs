//! A4: the session tree.
use std::collections::HashMap;

use oxa_proto::{Entry, EntryBody};

/// All entries of a session file as a tree (`id` / `parent`). The leaf is the tip of the active
/// branch: the last entry in file order unless moved with [`Tree::set_leaf`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tree {
    entries: Vec<Entry>,
    leaf: String,
    indices: HashMap<String, usize>,
}

impl Tree {
    /// Entries in file order. An entry whose parent is unknown is treated as a root.
    pub fn new(e: Vec<Entry>) -> Tree {
        let leaf = e.last().map(|x| x.id.clone()).unwrap_or_default();
        let mut indices = HashMap::with_capacity(e.len());
        for (index, entry) in e.iter().enumerate() {
            indices.entry(entry.id.clone()).or_insert(index);
        }
        Tree {
            entries: e,
            leaf,
            indices,
        }
    }
    /// Id of the active leaf (`""` for an empty tree).
    pub fn leaf(&self) -> &str {
        &self.leaf
    }
    /// Move the active leaf. Returns false (and changes nothing) when `id` is unknown.
    pub fn set_leaf(&mut self, id: &str) -> bool {
        if self.indices.contains_key(id) {
            self.leaf = id.to_string();
            true
        } else {
            false
        }
    }
    /// Add an appended entry; it becomes the leaf when its parent is the current leaf. The
    /// first entry of an empty tree always becomes the leaf.
    pub fn push(&mut self, e: Entry) {
        let becomes_leaf = self.leaf.is_empty() || e.parent.as_deref() == Some(self.leaf.as_str());
        let id = e.id.clone();
        self.indices.entry(id.clone()).or_insert(self.entries.len());
        self.entries.push(e);
        if becomes_leaf {
            self.leaf = id;
        }
    }
    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.indices.get(id).map(|&index| &self.entries[index])
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    /// The path from the root to `leaf`, root first. Empty when `leaf` is unknown.
    pub fn branch(&self, leaf: &str) -> Vec<&Entry> {
        let mut out: Vec<_> = self.branch_from(leaf).collect();
        out.reverse();
        out
    }
    /// Walk from `leaf` towards the root. A malformed parent cycle is bounded by file length.
    pub fn branch_from(&self, leaf: &str) -> impl Iterator<Item = &Entry> {
        std::iter::successors(self.get(leaf), |entry| {
            entry.parent.as_deref().and_then(|parent| self.get(parent))
        })
        .take(self.entries.len().saturating_add(1))
    }
    /// Direct children in file order.
    pub fn children(&self, id: &str) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.parent.as_deref() == Some(id))
            .collect()
    }
    /// Root entries in file order.
    pub fn roots(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| match e.parent.as_deref() {
                None => true,
                Some(p) => !self.indices.contains_key(p),
            })
            .collect()
    }
    /// Deepest entry that is an ancestor of (or equal to) both.
    pub fn common_ancestor(&self, a: &str, b: &str) -> Option<&str> {
        let pa = self.branch(a);
        let pb = self.branch(b);
        let mut best = None;
        for (x, y) in pa.iter().zip(pb.iter()) {
            if x.id != y.id {
                break;
            }
            best = Some(x.id.as_str());
        }
        best
    }
    /// The current label of `id` (last `Label` entry targeting it wins; `None` when cleared).
    pub fn label(&self, id: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find_map(|e| match &e.body {
                EntryBody::Label { target, label } if target == id => Some(label.as_deref()),
                _ => None,
            })
            .flatten()
    }
    /// All active labels in a single O(N) pass (last `Label` entry per target wins).
    pub fn labels(&self) -> HashMap<&str, &str> {
        let mut out = HashMap::new();
        for e in &self.entries {
            if let EntryBody::Label { target, label } = &e.body {
                match label.as_deref() {
                    Some(l) => {
                        out.insert(target.as_str(), l);
                    }
                    None => {
                        out.remove(target.as_str());
                    }
                }
            }
        }
        out
    }
}
