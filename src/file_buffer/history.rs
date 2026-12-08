//! Undo branches and buffer-local positions. No editor or filesystem effects.
use std::collections::{BTreeMap, HashMap};

#[derive(Clone)]
struct UndoEdge {
    start: usize,
    removed: String,
    inserted: String,
}

impl UndoEdge {
    fn apply_forward(&self, text: &mut String) {
        text.replace_range(self.start..self.start + self.removed.len(), &self.inserted);
    }

    fn apply_backward(&self, text: &mut String) {
        text.replace_range(self.start..self.start + self.inserted.len(), &self.removed);
    }
}

#[derive(Clone)]
struct UndoNode {
    parent: Option<u64>,
    redo: Option<u64>,
    child_count: usize,
    edge: Option<UndoEdge>,
    before: usize,
    after: usize,
    removed_marks: HashMap<char, usize>,
}
pub(super) struct UndoTree {
    nodes: BTreeMap<u64, UndoNode>,
    current: u64,
    next: u64,
    restored_marks: HashMap<char, usize>,
}
impl UndoTree {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::from([(
                0,
                UndoNode {
                    parent: None,
                    redo: None,
                    child_count: 0,
                    edge: None,
                    before: 0,
                    after: 0,
                    removed_marks: HashMap::new(),
                },
            )]),
            current: 0,
            next: 1,
            restored_marks: HashMap::new(),
        }
    }
    pub fn current_id(&self) -> u64 {
        self.current
    }
    pub fn record(
        &mut self,
        old: &str,
        new: &str,
        (first, old_end, new_end): (usize, usize, usize),
        before: usize,
        after: usize,
        join: bool,
    ) {
        if join && self.nodes[&self.current].parent.is_some() {
            let node = self.nodes.get_mut(&self.current).unwrap();
            if let Some(edge) = node.edge.as_mut() {
                let edge_mid_end = edge.start + edge.inserted.len();
                let merged_start = edge.start.min(first);
                let merged_mid_end = edge_mid_end.max(old_end);
                let mut merged_removed = String::with_capacity(
                    (edge.start - merged_start)
                        + edge.removed.len()
                        + (merged_mid_end - edge_mid_end),
                );
                merged_removed.push_str(&old[merged_start..edge.start]);
                merged_removed.push_str(&edge.removed);
                merged_removed.push_str(&old[edge_mid_end..merged_mid_end]);
                let merged_new_end = merged_mid_end - old_end + new_end;
                edge.start = merged_start;
                edge.removed = merged_removed;
                edge.inserted = new[merged_start..merged_new_end].into();
            }
            node.after = after;
            return;
        }
        let id = self.next;
        self.next += 1;
        {
            let parent = self.nodes.get_mut(&self.current).unwrap();
            parent.redo = Some(id);
            parent.child_count += 1;
        }
        self.nodes.insert(
            id,
            UndoNode {
                parent: Some(self.current),
                redo: None,
                child_count: 0,
                edge: Some(UndoEdge {
                    start: first,
                    removed: old[first..old_end].into(),
                    inserted: new[first..new_end].into(),
                }),
                before,
                after,
                removed_marks: HashMap::new(),
            },
        );
        self.current = id;
        // Bound nodes without discarding a recent alternate branch. Old leaves
        // are removed first; a linear root can then be advanced.
        while self.nodes.len() > 1001 {
            let removable = self
                .nodes
                .iter()
                .find(|&(&id, n)| id != self.current && n.child_count == 0)
                .map(|(&id, _)| id);
            if let Some(id) = removable {
                let removed = self.nodes.remove(&id).unwrap();
                if let Some(parent_id) = removed.parent
                    && let Some(parent) = self.nodes.get_mut(&parent_id)
                {
                    parent.child_count = parent.child_count.saturating_sub(1);
                    if parent.redo == Some(id) {
                        parent.redo = None;
                    }
                }
            } else {
                let root = *self.nodes.keys().next().unwrap();
                if root == self.current || self.nodes[&root].child_count != 1 {
                    break;
                }
                let child = self
                    .nodes
                    .iter()
                    .find(|(_, n)| n.parent == Some(root))
                    .map(|(&id, _)| id);
                let Some(child) = child else {
                    break;
                };
                self.nodes.remove(&root);
                let child_node = self.nodes.get_mut(&child).unwrap();
                child_node.parent = None;
                child_node.edge = None;
            }
        }
    }
    pub fn remember_removed_marks(&mut self, removed: HashMap<char, usize>) {
        let node = self.nodes.get_mut(&self.current).unwrap();
        for (name, at) in removed {
            node.removed_marks.entry(name).or_insert(at);
        }
    }
    pub fn take_restored_marks(&mut self) -> HashMap<char, usize> {
        std::mem::take(&mut self.restored_marks)
    }
    pub fn finish_cursor(&mut self, cursor: usize) {
        if let Some(node) = self.nodes.get_mut(&self.current) {
            node.after = cursor;
        }
    }
    pub fn step(&mut self, current_text: &str, redo: bool) -> Option<(String, usize)> {
        let mut text = current_text.to_owned();
        let (id, cursor) = if redo {
            let id = self.nodes.get(&self.current)?.redo?;
            let child = self.nodes.get(&id)?;
            if let Some(edge) = &child.edge {
                edge.apply_forward(&mut text);
            }
            self.restored_marks = HashMap::new();
            (id, child.after)
        } else {
            let node = self.nodes.get(&self.current)?;
            let parent_id = node.parent?;
            if let Some(edge) = &node.edge {
                edge.apply_backward(&mut text);
            }
            let cursor = node.before;
            self.restored_marks = node.removed_marks.clone();
            self.nodes.get_mut(&parent_id)?.redo = Some(self.current);
            (parent_id, cursor)
        };
        self.current = id;
        Some((text, cursor))
    }
    pub fn time(
        &mut self,
        current_text: &str,
        newer: bool,
        count: usize,
    ) -> Option<(String, usize)> {
        let old = self.current;
        for _ in 0..count {
            let next = if newer {
                self.nodes
                    .range((
                        std::ops::Bound::Excluded(self.current),
                        std::ops::Bound::Unbounded,
                    ))
                    .next()
                    .map(|(id, _)| *id)
            } else {
                self.nodes
                    .range(..self.current)
                    .next_back()
                    .map(|(id, _)| *id)
            };
            let Some(id) = next else {
                break;
            };
            self.current = id;
        }
        if self.current == old {
            return None;
        }
        self.restored_marks.clear();
        // Collect ancestor chain of target (`self.current`), from target up to root.
        let mut ancestors = Vec::new();
        let mut ancestor = Some(self.current);
        while let Some(id) = ancestor {
            ancestors.push(id);
            ancestor = self.nodes[&id].parent;
        }
        // Walk backwards from `old` to LCA, reconstructing text and capturing
        // parent-snapshot text only for discarded nodes that actually removed marks.
        let mut text = current_text.to_owned();
        let mut mark_batches: Vec<(String, Vec<(char, usize)>)> = Vec::new();
        let mut discarded = old;
        let lca = loop {
            if let Some(pos) = ancestors.iter().position(|&id| id == discarded) {
                break pos;
            }
            let node = &self.nodes[&discarded];
            let Some(parent) = node.parent else {
                break ancestors.len().saturating_sub(1);
            };
            if let Some(edge) = &node.edge {
                edge.apply_backward(&mut text);
            }
            if !node.removed_marks.is_empty() {
                mark_batches.push((
                    text.clone(),
                    node.removed_marks.iter().map(|(&k, &v)| (k, v)).collect(),
                ));
            }
            discarded = parent;
        };
        // Walk forward from LCA down to `self.current`.
        for &step_id in ancestors[..lca].iter().rev() {
            if let Some(edge) = &self.nodes[&step_id].edge {
                edge.apply_forward(&mut text);
            }
        }
        for (parent_text, marks) in mark_batches {
            for (name, at) in marks {
                let mapped = map_position(&parent_text, &text, at);
                self.restored_marks.entry(name).or_insert(mapped);
            }
        }
        // Make u / Ctrl-r follow the branch just visited.
        let mut child = self.current;
        while let Some(parent) = self.nodes[&child].parent {
            self.nodes.get_mut(&parent).unwrap().redo = Some(child);
            child = parent;
        }
        let cursor = self.nodes[&self.current].after;
        Some((text, cursor))
    }
}

#[derive(Default)]
pub(crate) struct BufferPositions {
    pub marks: HashMap<char, usize>,
    pub changes: Vec<usize>,
    pub line_undo: Option<(usize, String)>,
}
impl BufferPositions {
    pub fn remap_with_range(
        &mut self,
        old: &str,
        new: &str,
        (first, old_end, new_end): (usize, usize, usize),
    ) -> HashMap<char, usize> {
        let mut removed = HashMap::new();
        self.marks.retain(|name, at| {
            let from = line_start(old, *at);
            let to = old[from..].find('\n').map_or(old.len(), |i| from + i + 1);
            if name.is_ascii_alphabetic() && from >= first && to <= old_end && from < to {
                removed.insert(*name, *at);
                false
            } else {
                true
            }
        });
        for at in self.marks.values_mut().chain(self.changes.iter_mut()) {
            *at = map_offset(new, *at, first, old_end, new_end);
        }
        if let Some((at, _)) = &mut self.line_undo {
            *at = line_start(new, map_offset(new, *at, first, old_end, new_end));
        }
        removed
    }
    pub fn changed_with_range(
        &mut self,
        old: &str,
        new: &str,
        range: (usize, usize, usize),
        cursor: usize,
        after: usize,
        join: bool,
    ) -> HashMap<char, usize> {
        let line = line_start(old, cursor);
        if self.line_undo.as_ref().is_none_or(|(at, _)| *at != line) {
            let end = old[line..].find('\n').map_or(old.len(), |i| line + i);
            self.line_undo = Some((line, old[line..end].into()));
        }
        let removed = self.remap_with_range(old, new, range);
        let cursor = clamp(new, cursor);
        let close = self.changes.last().is_some_and(|last| {
            line_start(new, *last) == line_start(new, cursor) && last.abs_diff(cursor) < 79
        });
        if join || close {
            self.changes.pop();
        }
        self.changes.push(cursor);
        if self.changes.len() > 100 {
            self.changes.remove(0);
        }
        self.marks.insert('.', cursor);
        self.marks.insert('[', cursor);
        self.marks.insert(']', clamp(new, after));
        removed
    }
}
fn clamp(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}
fn line_start(text: &str, offset: usize) -> usize {
    text[..clamp(text, offset)].rfind('\n').map_or(0, |i| i + 1)
}
#[derive(Clone)]
pub(crate) struct TextChange {
    pub old_line_starts: std::sync::Arc<[usize]>,
    pub old_len: usize,
    pub new_line_starts: std::sync::Arc<[usize]>,
    pub new_len: usize,
    pub first: usize,
    pub old_end: usize,
    pub new_end: usize,
}

pub(crate) fn map_position(old: &str, new: &str, offset: usize) -> usize {
    let (first, old_end, new_end) = changed_range(old, new);
    map_offset(new, offset, first, old_end, new_end)
}

pub(crate) fn map_offset(
    new: &str,
    offset: usize,
    first: usize,
    old_end: usize,
    new_end: usize,
) -> usize {
    clamp(
        new,
        if offset < first {
            offset
        } else if offset >= old_end {
            new_end.saturating_add(offset - old_end)
        } else {
            first
        },
    )
}

pub(crate) fn changed_range(old: &str, new: &str) -> (usize, usize, usize) {
    let ob = old.as_bytes();
    let nb = new.as_bytes();
    let min_len = ob.len().min(nb.len());
    let mut first = 0;
    while first < min_len && ob[first] == nb[first] {
        first += 1;
    }
    while first > 0 && (!old.is_char_boundary(first) || !new.is_char_boundary(first)) {
        first -= 1;
    }
    let max_suffix = (ob.len() - first).min(nb.len() - first);
    let mut suffix = 0;
    while suffix < max_suffix && ob[ob.len() - 1 - suffix] == nb[nb.len() - 1 - suffix] {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(ob.len() - suffix) || !new.is_char_boundary(nb.len() - suffix))
    {
        suffix -= 1;
    }
    (first, ob.len() - suffix, nb.len() - suffix)
}
