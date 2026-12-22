//! A finished store as bytes, for speasy's cache. Little-endian: magic, version, the string table, the columns, then
//! the non-string values. The children and uid indexes are rebuilt when loading.
//! Readers index the columns without checks, the C ones included: `from_bytes` checks every id, or refuses.
use super::{NONE, OTHER, Store, Val};

const MAGIC: &[u8; 8] = b"SPZSTORE";
/// To increase with any change of the format: older data is then refused, and the caller rebuilds the store.
const VERSION: u32 = 1;
const MAX_DEPTH: usize = 64;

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

fn put_items(out: &mut Vec<u8>, tag: u8, items: &[Val], depth: usize) -> Res<()> {
    out.push(tag);
    put_u32(out, items.len());
    items.iter().try_for_each(|x| put_val(out, x, depth + 1))
}

fn put_val(out: &mut Vec<u8>, v: &Val, depth: usize) -> Res<()> {
    if depth > MAX_DEPTH {
        return Err("a metadata value is nested too deep to be saved");
    }
    match v {
        Val::Str(id) => {
            out.push(STR);
            put_u32(out, *id as usize);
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
        Val::List(items) => put_items(out, LIST, items, depth)?,
        Val::Tuple(items) => put_items(out, TUPLE, items, depth)?,
        Val::Dict(entries) => {
            out.push(DICT);
            put_u32(out, entries.len());
            for (k, x) in entries {
                put_u32(out, *k as usize);
                put_val(out, x, depth + 1)?;
            }
        }
        Val::Opaque(_) => return Err("a metadata value is a Python object: this store can't be saved"),
    }
    Ok(())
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
        if depth > MAX_DEPTH {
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
    pub fn to_bytes(&self) -> Res<Vec<u8>> {
        if !self.is_ready() {
            return Err("the store is empty or unfinished: build it and call finish() first");
        }
        let mut out = Vec::from(MAGIC);
        put_u32(&mut out, VERSION as usize);
        let strings = || (0..self.s.len() as u32).map(|id| self.s.str(id));
        put_column(&mut out, &strings().map(|s| s.len() as u32).collect::<Vec<_>>());
        strings().for_each(|s| out.extend_from_slice(s.as_bytes()));
        for column in [&self.name, &self.key, &self.kind, &self.provider, &self.uid, &self.parent, &self.meta_key,
            &self.meta_val, &self.meta_start]
        {
            put_column(&mut out, column);
        }
        put_u32(&mut out, self.others.len());
        self.others.iter().try_for_each(|v| put_val(&mut out, v, 0))?;
        Ok(out)
    }

    pub fn from_bytes(data: &[u8]) -> Res<Store> {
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

        store.name = r.column()?;
        let n = store.name.len();
        if n == 0 || store.name.iter().any(|&id| id as usize >= r.strings) {
            return Err(DAMAGED);
        }
        for column in [&mut store.key, &mut store.kind, &mut store.provider, &mut store.uid] {
            *column = r.string_ids(n)?;
        }
        store.parent = r.column()?;
        // parents come before their children, so there can't be a cycle
        if store.parent.len() != n || store.parent.iter().enumerate().any(|(i, &p)| p != NONE && p as usize >= i) {
            return Err(DAMAGED);
        }
        store.meta_key = r.column()?;
        store.meta_val = r.column()?;
        store.meta_start = r.column()?;
        let m = store.meta_key.len();
        if store.meta_val.len() != m
            || store.meta_key.iter().any(|&id| id as usize >= r.strings)
            || store.meta_start.len() != n + 1
            || store.meta_start[0] != 0
            || store.meta_start[n] as usize != m
            || !store.meta_start.is_sorted()
        {
            return Err(DAMAGED);
        }
        store.others = (0..r.count()?).map(|_| r.val(0)).collect::<Res<_>>()?;
        let known = |&v: &u32| {
            if v & OTHER != 0 { ((v & !OTHER) as usize) < store.others.len() } else { (v as usize) < r.strings }
        };
        if !store.meta_val.iter().all(known) || !r.left.is_empty() {
            return Err(DAMAGED);
        }
        store.meta_start.pop(); // finish() adds it back
        store.finish();
        Ok(store)
    }
}
