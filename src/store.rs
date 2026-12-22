//! The inventory as columns: one row per node, metadata as (key, value) runs, children as CSR.
mod bytes;
mod edit;

use crate::interner::Interner;
use hashbrown::HashMap;

pub const NONE: u32 = u32::MAX;
/// A metadata value with this bit set indexes `others`, else it is a string id: 87% of the values are strings.
pub const OTHER: u32 = 1 << 31;
/// Exports, legacy trees and values are read by recursion, also in threads with small stacks (512 kB on macOS). Real
/// trees have about 10 levels.
pub const MAX_TREE_DEPTH: usize = 128;
pub const MAX_VALUE_DEPTH: usize = 64;

/// Every type speasy's providers put in metadata, kept apart so each comes back as it went in.
/// Strings anywhere, nested ones included, are interned ids.
pub enum Val {
    Str(u32),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    List(Vec<Val>),
    Tuple(Vec<Val>),
    Dict(Vec<(u32, Val)>),
    /// Anything else (numpy scalar, datetime, int beyond i64...): the binding keeps the object, the store its text.
    Opaque(u32),
}

pub enum Meta<'a> {
    Str(&'a str),
    Other(&'a Val),
}

#[derive(Default)]
pub struct Store {
    pub s: Interner,
    key: Vec<u32>, // the attribute the parent stores it under: a Python identifier, may differ from name
    name: Vec<u32>,
    kind: Vec<u32>,
    provider: Vec<u32>,
    uid: Vec<u32>,
    parent: Vec<u32>,
    meta_start: Vec<u32>,
    meta: Vec<(u32, u32)>, // key, value
    others: Vec<Val>,
    opaque_text: Vec<Box<str>>,
    child_start: Vec<u32>,
    child: Vec<u32>,
    place: Vec<u32>, // of a node among its siblings
    by_uid: HashMap<(u32, u32), u32>,
    edit: edit::Edit, // metadata and children until finish(), which moves them to the columns above
    finished: bool,
}

pub struct NodeFields<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub kind: &'a str,
    pub provider: &'a str,
    pub uid: &'a str,
}

impl Store {
    /// Registers an opaque value by its text (for JSON export and C readers); returns its index.
    pub fn opaque(&mut self, text: &str) -> Val {
        self.opaque_text.push(text.into());
        Val::Opaque((self.opaque_text.len() - 1) as u32)
    }

    pub fn opaque_text(&self, i: u32) -> &str {
        &self.opaque_text[i as usize]
    }

    /// Holds a tree and finish() ran: it can be mounted.
    pub fn is_ready(&self) -> bool {
        self.finished && self.len() > 0
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Whether a row holds a node: removed ones leave their row empty.
    pub fn is_live(&self, i: u32) -> bool {
        i == 0 && self.len() > 0 || self.parent.get(i as usize).is_some_and(|&p| p != NONE)
    }

    /// Number of rows, those of removed nodes included.
    pub fn len(&self) -> usize {
        self.name.len()
    }

    pub fn key(&self, i: u32) -> &str {
        self.s.str(self.key[i as usize])
    }
    pub fn name(&self, i: u32) -> &str {
        self.s.str(self.name[i as usize])
    }
    pub fn kind(&self, i: u32) -> &str {
        self.s.str(self.kind[i as usize])
    }
    pub fn provider(&self, i: u32) -> &str {
        self.s.str(self.provider[i as usize])
    }
    pub fn uid(&self, i: u32) -> &str {
        self.s.str(self.uid[i as usize])
    }
    pub fn parent(&self, i: u32) -> Option<u32> {
        Some(self.parent[i as usize]).filter(|&p| p != NONE)
    }

    pub fn children(&self, i: u32) -> &[u32] {
        let i = i as usize;
        if !self.finished {
            return &self.edit.children[i];
        }
        &self.child[self.child_start[i] as usize..self.child_start[i + 1] as usize]
    }

    /// Place of a node among its siblings, once finished.
    pub fn place(&self, i: u32) -> u32 {
        self.place[i as usize]
    }

    /// (key id, value) pairs, for callers that cache one object per string id: a value with OTHER set goes to
    /// `other`, else it is a string id.
    pub fn raw_meta(&self, i: u32) -> &[(u32, u32)] {
        let i = i as usize;
        if !self.finished {
            return &self.edit.meta[i];
        }
        &self.meta[self.meta_start[i] as usize..self.meta_start[i + 1] as usize]
    }

    fn value(&self, v: u32) -> Meta<'_> {
        if v & OTHER != 0 { Meta::Other(&self.others[(v & !OTHER) as usize]) } else { Meta::Str(self.s.str(v)) }
    }

    pub fn meta(&self, i: u32) -> impl Iterator<Item = (&str, Meta<'_>)> {
        self.raw_meta(i).iter().map(|&(k, v)| (self.s.str(k), self.value(v)))
    }

    pub fn other(&self, v: u32) -> &Val {
        &self.others[(v & !OTHER) as usize]
    }

    /// key, name, kind, provider, uid string ids.
    pub fn raw(&self, i: u32) -> [u32; 5] {
        let i = i as usize;
        [self.key[i], self.name[i], self.kind[i], self.provider[i], self.uid[i]]
    }

    pub fn get(&self, i: u32, key: &str) -> Option<Meta<'_>> {
        let k = self.s.get(key)?;
        self.raw_meta(i).iter().find(|(kk, _)| *kk == k).map(|&(_, v)| self.value(v))
    }

    pub fn find_child(&self, i: u32, key: &str) -> Option<u32> {
        let k = self.s.get(key)?;
        if !self.finished {
            return self.edit.by_key.get(&(i, k)).copied();
        }
        self.children(i).iter().copied().find(|&c| self.key[c as usize] == k)
    }

    pub fn find_uid(&self, provider: &str, uid: &str) -> Option<u32> {
        self.by_uid.get(&(self.s.get(provider)?, self.s.get(uid)?)).copied()
    }

    /// Walks attribute keys from the root, like `tree.cda.MMS.MMS1`.
    pub fn find_path(&self, path: &str) -> Option<u32> {
        if self.len() == 0 {
            return None;
        }
        path.split('/').try_fold(0u32, |node, key| self.find_child(node, key))
    }

    /// Nodes matching every given predicate; `contains` is a substring test on one metadata value.
    pub fn filter(&self, provider: Option<&str>, kind: Option<&str>, contains: Option<(&str, &str)>) -> Vec<u32> {
        let id = |s: Option<&str>| s.map(|s| self.s.get(s).unwrap_or(NONE));
        let (provider, kind) = (id(provider), id(kind));
        (0..self.len() as u32)
            .filter(|&i| self.is_live(i))
            .filter(|&i| provider.is_none_or(|p| self.provider[i as usize] == p))
            .filter(|&i| kind.is_none_or(|k| self.kind[i as usize] == k))
            .filter(|&i| {
                contains.is_none_or(|(key, text)| matches!(self.get(i, key), Some(Meta::Str(v)) if v.contains(text)))
            })
            .collect()
    }

    pub fn heap_bytes(&self) -> usize {
        fn val_heap(v: &Val) -> usize {
            match v {
                Val::List(x) | Val::Tuple(x) => x.capacity() * size_of::<Val>() + x.iter().map(val_heap).sum::<usize>(),
                Val::Dict(x) => {
                    x.capacity() * size_of::<(u32, Val)>() + x.iter().map(|(_, v)| val_heap(v)).sum::<usize>()
                }
                _ => 0,
            }
        }
        let u32s = [&self.key, &self.name, &self.kind, &self.provider, &self.uid, &self.parent, &self.meta_start,
            &self.child_start, &self.child, &self.place]
            .iter()
            .map(|v| v.capacity() * 4)
            .sum::<usize>();
        u32s + self.s.heap_bytes()
            + self.meta.capacity() * size_of::<(u32, u32)>()
            + self.by_uid.capacity() * 13
            + self.others.capacity() * size_of::<Val>()
            + self.others.iter().map(val_heap).sum::<usize>()
            + self.opaque_text.iter().map(|t| t.len() + 16).sum::<usize>()
    }
}
