//! Building a store: until finish(), each node has its own lists, that can be read and changed. Rows never move: those
//! of removed nodes stay as holes, and values that were replaced stay in memory. Saving drops both.
use super::{MAX_TREE_DEPTH, NONE, NodeFields, OTHER, Store, Val};
use hashbrown::HashMap;

#[derive(Default)]
pub(super) struct Edit {
    pub meta: Vec<Vec<(u32, u32)>>,
    pub children: Vec<Vec<u32>>,
    pub by_key: HashMap<(u32, u32), u32>, // (parent, key) -> child
}

impl Store {
    /// Adds a node; the first one is the root and has no parent (NONE). Like a key of a Python dict, a child replaces
    /// the one stored under the same key, in its place, or the metadata of that name.
    pub fn start_node(&mut self, parent: u32, f: NodeFields) -> u32 {
        let id = self.len() as u32;
        debug_assert!(!self.finished && (parent == NONE) == (id == 0));
        let [key, name, kind, provider, uid] =
            [f.key, f.name, f.kind, f.provider, f.uid].map(|s| self.s.intern(s));
        self.key.push(key);
        self.name.push(name);
        self.kind.push(kind);
        self.provider.push(provider);
        self.uid.push(uid);
        self.parent.push(parent);
        self.edit.meta.push(Vec::new());
        self.edit.children.push(Vec::new());
        if parent != NONE {
            self.drop_meta(parent, key);
            let replaced = self.edit.by_key.insert((parent, key), id);
            let siblings = &mut self.edit.children[parent as usize];
            match replaced.and_then(|old| siblings.iter().position(|&c| c == old)) {
                Some(place) => {
                    let old = std::mem::replace(&mut siblings[place], id);
                    self.drop_nodes(old);
                }
                None => siblings.push(id),
            }
        }
        id
    }

    fn encode(&mut self, value: Val) -> u32 {
        match value {
            Val::Str(id) => id,
            other => {
                self.others.push(other);
                OTHER | (self.others.len() - 1) as u32
            }
        }
    }

    /// Whether a node may have children.
    pub fn takes_children(&self, i: u32) -> bool {
        std::iter::successors(Some(i), |&p| self.parent(p)).take(MAX_TREE_DEPTH).count() < MAX_TREE_DEPTH
    }

    pub fn set_meta(&mut self, i: u32, key: &str, value: Val) {
        let k = self.s.intern(key);
        self.drop_child(i, k);
        self.push_meta(i, key, value);
    }

    /// set_meta() for a node without children.
    pub fn push_meta(&mut self, i: u32, key: &str, value: Val) {
        let (k, v) = (self.s.intern(key), self.encode(value));
        let meta = &mut self.edit.meta[i as usize];
        match meta.iter_mut().find(|(kk, _)| *kk == k) {
            Some(entry) => entry.1 = v,
            None => meta.push((k, v)),
        }
    }

    /// Removes what a node has under `key`, metadata or child. False if there is nothing.
    pub fn remove(&mut self, i: u32, key: &str) -> bool {
        self.s.get(key).is_some_and(|k| self.drop_meta(i, k) || self.drop_child(i, k))
    }

    /// Changes name, kind, provider and uid, where given.
    pub fn set_fields(&mut self, i: u32, fields: [Option<&str>; 4]) {
        let columns = [&mut self.name, &mut self.kind, &mut self.provider, &mut self.uid];
        for (column, text) in columns.into_iter().zip(fields) {
            if let Some(text) = text {
                column[i as usize] = self.s.intern(text);
            }
        }
    }

    fn drop_meta(&mut self, i: u32, key: u32) -> bool {
        let meta = &mut self.edit.meta[i as usize];
        meta.iter().position(|(k, _)| *k == key).map(|place| meta.remove(place)).is_some()
    }

    fn drop_child(&mut self, i: u32, key: u32) -> bool {
        let Some(child) = self.edit.by_key.remove(&(i, key)) else { return false };
        self.edit.children[i as usize].retain(|&c| c != child);
        self.drop_nodes(child);
        true
    }

    /// Makes holes of a node and everything below: a row without a parent, other than the root, is not a node.
    fn drop_nodes(&mut self, top: u32) {
        let mut left = vec![top];
        while let Some(i) = left.pop() {
            self.parent[i as usize] = NONE;
            self.edit.meta[i as usize] = Vec::new();
            for c in std::mem::take(&mut self.edit.children[i as usize]) {
                self.edit.by_key.remove(&(i, self.key[c as usize]));
                left.push(c);
            }
        }
    }

    /// Packs the lists into columns and builds the indexes: the store can't change anymore.
    pub fn finish(&mut self) {
        let edit = std::mem::take(&mut self.edit);
        self.meta_start = starts(edit.meta.iter().map(Vec::len));
        self.meta = Vec::with_capacity(self.meta_start[self.len()] as usize);
        self.meta.extend(edit.meta.into_iter().flatten());
        self.child_start = starts(edit.children.iter().map(Vec::len));
        self.child = Vec::with_capacity(self.child_start[self.len()] as usize);
        self.child.extend(edit.children.into_iter().flatten());
        self.index();
    }

    /// finish() for loaded columns: rows are in the order of the children.
    pub(super) fn pack_children(&mut self) {
        let mut start = vec![0u32; self.len() + 1];
        self.parent[1..].iter().for_each(|&p| start[p as usize + 1] += 1);
        (0..self.len()).for_each(|i| start[i + 1] += start[i]);
        let mut next = start.clone();
        self.child = vec![0; self.len() - 1];
        for (id, &p) in self.parent.iter().enumerate().skip(1) {
            self.child[next[p as usize] as usize] = id as u32;
            next[p as usize] += 1;
        }
        self.child_start = start;
        self.index();
    }

    /// Loaded columns back to one list per node.
    pub(super) fn reopen(&mut self) {
        let meta = std::mem::take(&mut self.meta);
        self.edit.meta =
            self.meta_start.windows(2).map(|span| meta[span[0] as usize..span[1] as usize].to_vec()).collect();
        self.meta_start = Vec::new();
        self.edit.children = vec![Vec::new(); self.len()];
        for (id, &p) in self.parent.iter().enumerate().skip(1) {
            self.edit.children[p as usize].push(id as u32);
            self.edit.by_key.insert((p, self.key[id]), id as u32);
        }
    }

    /// What finish() and loading have in common, once the columns are there.
    pub(super) fn index(&mut self) {
        self.place = vec![0; self.len()];
        for span in self.child_start.windows(2) {
            for (place, &c) in self.child[span[0] as usize..span[1] as usize].iter().enumerate() {
                self.place[c as usize] = place as u32;
            }
        }
        self.by_uid = (0..self.len() as u32)
            .rev()
            .filter(|&i| self.is_live(i))
            .map(|i| ((self.provider[i as usize], self.uid[i as usize]), i))
            .collect();
        self.finished = true;
    }
}

/// Where each run starts, and the end of the last one.
fn starts(lengths: impl Iterator<Item = usize>) -> Vec<u32> {
    let mut end = 0;
    std::iter::once(0).chain(lengths.map(|n| { end += n as u32; end })).collect()
}
