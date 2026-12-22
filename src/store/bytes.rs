//! A store as bytes, for speasy's cache. Little-endian: magic, version, the string table, the columns, then the
//! non-string values. Nodes are written depth first, so the order of the rows gives the order of the children; removed
//! nodes and replaced values are left out. Loading rebuilds the children and uid indexes.
//! Readers index the columns without checks, the C ones included: `from_bytes` checks every id, or refuses.
use super::{MAX_TREE_DEPTH, MAX_VALUE_DEPTH, NONE, OTHER, Store, Val};

const MAGIC: &[u8; 8] = b"SPZSTORE";
/// To increase with any change of the format: older data is then refused, and the caller rebuilds the store.
const VERSION: u32 = 1;

const STR: u8 = 0;
const INT: u8 = 1;
const FLOAT: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;
const NULL: u8 = 5;
const LIST: u8 = 6;
const TUPLE: u8 = 7;
const DICT: u8 = 8;

type Res<T> = Result<T, &'static str>;

const DAMAGED: &str = "damaged store data";

fn put_u32(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&(v as u32).to_le_bytes());
}

fn put_column(out: &mut Vec<u8>, column: &[u32]) {
    put_u32(out, column.len());
    out.extend(column.iter().flat_map(|v| v.to_le_bytes()));
}

/// Numbers the strings in the order they are met, so that unused ones are not saved.
struct Strings {
    new: Vec<u32>,
    used: Vec<u32>,
}

impl Strings {
    fn id(&mut self, old: u32) -> u32 {
        let new = &mut self.new[old as usize];
        if *new == NONE {
            *new = self.used.len() as u32;
            self.used.push(old);
        }
        *new
    }

    fn put_items(&mut self, out: &mut Vec<u8>, tag: u8, items: &[Val], depth: usize) -> Res<()> {
        out.push(tag);
        put_u32(out, items.len());
        items.iter().try_for_each(|x| self.put_val(out, x, depth + 1))
    }

    fn put_val(&mut self, out: &mut Vec<u8>, v: &Val, depth: usize) -> Res<()> {
        if depth > MAX_VALUE_DEPTH {
            return Err("a metadata value is nested too deep to be saved");
        }
        match v {
            Val::Str(id) => {
                out.push(STR);
                put_u32(out, self.id(*id) as usize);
            }
            Val::Int(i) => {
                out.push(INT);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Val::Float(f) => {
                out.push(FLOAT);
                out.extend_from_slice(&f.to_le_bytes());
            }
            Val::Bool(b) => out.push(if *b { TRUE } else { FALSE }),
            Val::Null => out.push(NULL),
            Val::List(items) => self.put_items(out, LIST, items, depth)?,
            Val::Tuple(items) => self.put_items(out, TUPLE, items, depth)?,
            Val::Dict(entries) => {
                out.push(DICT);
                put_u32(out, entries.len());
                for (k, x) in entries {
                    put_u32(out, self.id(*k) as usize);
                    self.put_val(out, x, depth + 1)?;
                }
            }
            Val::Opaque(_) => return Err("a metadata value is a Python object: this store can't be saved"),
        }
        Ok(())
    }
}

struct Reader<'a> {
    left: &'a [u8],
    strings: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let (head, tail) = self.left.split_at_checked(n).ok_or(DAMAGED)?;
        self.left = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Res<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| DAMAGED)
    }

    fn u32(&mut self) -> Res<u32> {
        self.array().map(u32::from_le_bytes)
    }

    /// A number of items still to read: each takes one byte at least, so a wrong one can't ask for a huge allocation.
    fn count(&mut self) -> Res<usize> {
        Some(self.u32()? as usize).filter(|&n| n <= self.left.len()).ok_or(DAMAGED)
    }

    fn column(&mut self) -> Res<Vec<u32>> {
        let n = self.count()?;
        let bytes = self.take(n.checked_mul(4).ok_or(DAMAGED)?)?;
        Ok(bytes.as_chunks().0.iter().map(|b| u32::from_le_bytes(*b)).collect())
    }

    fn string_id(&mut self) -> Res<u32> {
        Some(self.u32()?).filter(|&id| (id as usize) < self.strings).ok_or(DAMAGED)
    }

    /// `n` string ids, one per node.
    fn string_ids(&mut self, n: usize) -> Res<Vec<u32>> {
        let strings = self.strings;
        let ids = self.column()?;
        if ids.len() == n && ids.iter().all(|&id| (id as usize) < strings) { Ok(ids) } else { Err(DAMAGED) }
    }

    fn items(&mut self, depth: usize) -> Res<Vec<Val>> {
        (0..self.count()?).map(|_| self.val(depth + 1)).collect()
    }

    fn val(&mut self, depth: usize) -> Res<Val> {
        if depth > MAX_VALUE_DEPTH {
            return Err(DAMAGED);
        }
        Ok(match self.take(1)?[0] {
            STR => Val::Str(self.string_id()?),
            INT => Val::Int(i64::from_le_bytes(self.array()?)),
            FLOAT => Val::Float(f64::from_le_bytes(self.array()?)),
            FALSE => Val::Bool(false),
            TRUE => Val::Bool(true),
            NULL => Val::Null,
            LIST => Val::List(self.items(depth)?),
            TUPLE => Val::Tuple(self.items(depth)?),
            DICT => {
                let n = self.count()?;
                Val::Dict((0..n).map(|_| Ok((self.string_id()?, self.val(depth + 1)?))).collect::<Res<_>>()?)
            }
            _ => return Err(DAMAGED),
        })
    }
}

impl Store {
    /// Every node with the new row of its parent, depth first.
    fn depth_first(&self) -> Vec<(u32, u32)> {
        let mut order = Vec::with_capacity(self.len());
        let mut left = vec![(0, NONE)];
        while let Some((i, parent)) = left.pop() {
            let row = order.len() as u32;
            order.push((i, parent));
            left.extend(self.children(i).iter().rev().map(|&c| (c, row)));
        }
        order
    }

    pub fn to_bytes(&self) -> Res<Vec<u8>> {
        if self.len() == 0 {
            return Err("the store is empty");
        }
        let mut strings = Strings { new: vec![NONE; self.s.len()], used: Vec::new() };
        let order = self.depth_first();
        let mut columns: [Vec<u32>; 5] = std::array::from_fn(|_| Vec::with_capacity(order.len()));
        let (mut meta_start, mut meta, mut others, mut others_count) = (vec![0], Vec::new(), Vec::new(), 0u32);
        for &(i, _) in &order {
            for (column, id) in columns.iter_mut().zip(self.raw(i)) {
                column.push(strings.id(id));
            }
            for &(k, v) in self.raw_meta(i) {
                meta.push(strings.id(k));
                meta.push(if v & OTHER == 0 {
                    strings.id(v)
                } else {
                    strings.put_val(&mut others, self.other(v), 0)?;
                    others_count += 1;
                    OTHER | (others_count - 1)
                });
            }
            meta_start.push((meta.len() / 2) as u32);
        }

        let used = || strings.used.iter().map(|&id| self.s.str(id));
        let mut out = Vec::from(MAGIC);
        put_u32(&mut out, VERSION as usize);
        put_column(&mut out, &used().map(|s| s.len() as u32).collect::<Vec<_>>());
        used().for_each(|s| out.extend_from_slice(s.as_bytes()));
        put_column(&mut out, &order.iter().map(|&(_, parent)| parent).collect::<Vec<_>>());
        columns.iter().chain([&meta_start, &meta]).for_each(|column| put_column(&mut out, column));
        put_u32(&mut out, others_count as usize);
        out.extend(others);
        Ok(out)
    }

    /// Reads what to_bytes() wrote, as a finished store or one that can still change.
    pub fn from_bytes(data: &[u8], finish: bool) -> Res<Store> {
        let mut r = Reader { left: data, strings: 0 };
        if r.take(MAGIC.len()).ok() != Some(MAGIC.as_slice()) {
            return Err("not a saved inventory store");
        }
        if r.u32()? != VERSION {
            return Err("saved by another version of the store format");
        }
        let mut store = Store::default();
        let lengths = r.column()?;
        let total = lengths.iter().map(|&n| n as usize).sum();
        let mut text = std::str::from_utf8(r.take(total)?).map_err(|_| DAMAGED)?;
        for (id, &n) in lengths.iter().enumerate() {
            let (s, rest) = text.split_at_checked(n as usize).ok_or(DAMAGED)?;
            if store.s.intern(s) as usize != id {
                return Err(DAMAGED); // the same string twice: ids would no longer identify strings
            }
            text = rest;
        }
        r.strings = lengths.len();

        store.parent = r.column()?;
        let n = store.parent.len();
        // one root, and parents before their children: there can't be a cycle
        if store.parent.first() != Some(&NONE) || (1..n).any(|i| store.parent[i] as usize >= i) {
            return Err(DAMAGED);
        }
        for column in [&mut store.key, &mut store.name, &mut store.kind, &mut store.provider, &mut store.uid] {
            *column = r.string_ids(n)?;
        }
        store.meta_start = r.column()?;
        let entries = r.column()?;
        let (entries, half) = entries.as_chunks();
        store.meta = entries.iter().map(|&[k, v]| (k, v)).collect();
        if !half.is_empty()
            || store.meta_start.len() != n + 1
            || store.meta_start[0] != 0
            || store.meta_start[n] as usize != store.meta.len()
            || !store.meta_start.is_sorted()
        {
            return Err(DAMAGED);
        }
        store.others = (0..r.count()?).map(|_| r.val(0)).collect::<Res<_>>()?;
        let known = |v: u32| {
            if v & OTHER != 0 { ((v & !OTHER) as usize) < store.others.len() } else { (v as usize) < r.strings }
        };
        if !store.meta.iter().all(|&(k, v)| (k as usize) < r.strings && known(v)) || !r.left.is_empty() {
            return Err(DAMAGED);
        }
        if finish { store.pack_children() } else { store.reopen() }
        if store.is_too_deep() || !store.has_unique_keys() { Err(DAMAGED) } else { Ok(store) }
    }

    fn is_too_deep(&self) -> bool {
        let mut depth = vec![1; self.len()];
        (1..self.len()).for_each(|i| depth[i] = depth[self.parent[i] as usize] + 1);
        depth.into_iter().any(|d| d > MAX_TREE_DEPTH)
    }

    /// Metadata and children of a node share their keys: each names one thing.
    fn has_unique_keys(&self) -> bool {
        let mut seen_in = vec![NONE; self.s.len()];
        (0..self.len() as u32).all(|i| {
            let metadata = self.raw_meta(i).iter().map(|&(k, _)| k);
            let children = self.children(i).iter().map(|&c| self.key[c as usize]);
            metadata.chain(children).all(|k| std::mem::replace(&mut seen_in[k as usize], i) != i)
        })
    }
}
