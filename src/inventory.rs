//! The whole inventory as one store made of segments.
//!
//! speasy builds provider trees lazily, one by one, refreshes them independently, and HAPI fills servers and datasets
//! on first access. Each of these is an immutable segment (a Store). The inventory mounts them:
//! - attached under the root, by key: a provider's tree;
//! - filling a childless node of another segment: a lazy node loading (HAPI's load_into replaces the node's content
//!   with metadata + children; such a node has no children before).
//!
//! Node ids are (segment << 32 | row). A filled node keeps its id: its content comes from the filling segment's root.
//! Readers work on snapshots (an Arc). Each change makes a new snapshot and logs which child rows appeared or
//! disappeared under which node, so a Qt model replays the changes with matching begin/end row signals.
use crate::search::{bm25_multi, display_name, node_desc, parse, Place, SearchIndex};
use crate::store::{Meta, Store};
use rayon::prelude::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// One segment: a store plus what is derived from it lazily; shared by its Python object and the inventory.
pub struct Shared {
    pub store: Store,
    pub search: OnceLock<SearchIndex>,
    pub generation: u64,
    /// The Python objects behind the store's opaque values: they live as long as the segment, not as long as the
    /// Python object that built it.
    pub opaque: Vec<pyo3::Py<pyo3::PyAny>>,
}

impl Shared {
    pub fn new(store: Store) -> Shared {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Shared { store, search: OnceLock::new(), generation: NEXT.fetch_add(1, Ordering::Relaxed), opaque: Vec::new() }
    }
}

pub type NodeId = u64;
pub const ROOT: NodeId = 0;
const LEAF_KINDS: [&str; 2] = ["ParameterIndex", "TemplatedParameterIndex"];
const LOG_SIZE: usize = 4096;

pub fn node(seg: u32, row: u32) -> NodeId {
    (seg as u64) << 32 | row as u64
}

pub fn split(id: NodeId) -> (u32, u32) {
    ((id >> 32) as u32, id as u32)
}

pub fn segment_of(shared: &Shared) -> u32 {
    shared.generation as u32 // generations start at 1: segment 0 is the root's
}

pub struct Mount {
    pub seg: u32,
    pub shared: Arc<Shared>,
    pub host: NodeId, // ROOT when attached
    pub key: Box<str>, // the attach key, or the filled node's key
    place: Place,
    search: OnceLock<SearchIndex>,
}

impl Mount {
    pub fn store(&self) -> &Store {
        &self.shared.store
    }

    fn search(&self) -> &SearchIndex {
        self.search.get_or_init(|| SearchIndex::build(self.store(), &LEAF_KINDS, self.place.clone()))
    }
}

/// Persistent maps: a version shares every entry it didn't change with the version before it, so the change log can
/// keep thousands of versions while HAPI loads its datasets one by one (a plain map is copied whole each time).
#[derive(Clone, Default)]
pub struct Snapshot {
    pub seq: u64,
    top: Vec<u32>,
    mounts: imbl::HashMap<u32, Arc<Mount>>,
    fills: imbl::HashMap<NodeId, u32>,
}

impl Snapshot {
    /// The segment and row holding `id`'s content: a filled node reads its filling segment's root.
    pub fn resolve(&self, id: NodeId) -> Option<(&Mount, u32)> {
        if id == ROOT {
            return None;
        }
        if let Some(seg) = self.fills.get(&id) {
            return self.mounts.get(seg).map(|m| (m.as_ref(), 0));
        }
        let (seg, row) = split(id);
        self.mounts.get(&seg).filter(|m| (row as usize) < m.store().len()).map(|m| (m.as_ref(), row))
    }

    pub fn at(&self, id: NodeId) -> Option<(&Store, u32)> {
        self.resolve(id).map(|(m, row)| (m.store(), row))
    }

    /// Attached segments under the root, in order: (key, segment).
    pub fn top(&self) -> Vec<(String, u32)> {
        self.top.iter().filter_map(|s| self.mounts.get(s).map(|m| (m.key.to_string(), *s))).collect()
    }

    pub fn child_count(&self, id: NodeId) -> u32 {
        if id == ROOT {
            return self.top.len() as u32;
        }
        self.at(id).map_or(0, |(st, row)| st.children(row).len() as u32)
    }

    pub fn child(&self, id: NodeId, i: u32) -> Option<NodeId> {
        if id == ROOT {
            return self.top.get(i as usize).map(|&seg| node(seg, 0));
        }
        let (m, row) = self.resolve(id)?;
        m.store().children(row).get(i as usize).map(|&c| node(m.seg, c))
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        if id == ROOT {
            return None;
        }
        let (seg, row) = split(id);
        let m = self.mounts.get(&seg)?;
        if row == 0 && m.host != ROOT {
            return self.parent(m.host); // a filling segment's root stands for its host
        }
        Some(match m.store().parent(row) {
            None => ROOT,                                   // an attached segment's root
            Some(0) if m.host != ROOT => m.host,            // a child of a filling segment's root: the filled node
            Some(p) => node(seg, p),
        })
    }

    pub fn row_in_parent(&self, id: NodeId) -> Option<u32> {
        let parent = self.parent(id)?;
        let (seg, row) = split(id);
        if parent == ROOT {
            return self.top.iter().position(|&s| s == seg).map(|i| i as u32);
        }
        let (m, prow) = self.resolve(parent)?;
        m.store().children(prow).binary_search(&row).ok().map(|i| i as u32)
    }

    pub fn find_child(&self, id: NodeId, key: &str) -> Option<NodeId> {
        if id == ROOT {
            return self.top.iter().find(|s| self.mounts.get(*s).is_some_and(|m| &*m.key == key)).map(|&s| node(s, 0));
        }
        let (m, row) = self.resolve(id)?;
        m.store().find_child(row, key).map(|c| node(m.seg, c))
    }

    /// The attribute key: a segment root's key is its mount key (its store calls it "").
    pub fn key(&self, id: NodeId) -> &str {
        match self.resolve(id) {
            Some((m, 0)) => &m.key,
            Some((m, row)) => m.store().key(row),
            None => "",
        }
    }

    pub fn display(&self, id: NodeId) -> String {
        match self.at(id) {
            Some((st, row)) => match st.get(row, "name") {
                Some(Meta::Str(n)) if n != "AMDA" => n.to_owned(),
                _ if row == 0 => self.key(id).to_owned(),
                _ => display_name(st, row),
            },
            None => String::new(),
        }
    }

    /// Display names and descriptions of `id` and its ancestors below the root, top first.
    fn place_of(&self, id: NodeId) -> Place {
        let mut chain: Vec<NodeId> = std::iter::successors(Some(id), |&n| self.parent(n)).collect();
        chain.pop(); // ROOT
        chain.reverse();
        let host = chain.pop();
        Place {
            above: chain.iter().map(|&n| self.display(n)).collect(),
            above_desc: chain.iter().filter_map(|&n| self.at(n).and_then(|(st, r)| node_desc(st, r))).collect(),
            root_name: host.map(|h| self.display(h)),
        }
    }

    fn mounts(&self) -> Vec<&Mount> {
        let mut m: Vec<&Mount> = self.mounts.values().map(Arc::as_ref).collect();
        m.sort_by_key(|m| m.seg); // stable order: results don't depend on hash order
        m
    }

    /// Builds every segment's search index now, in parallel, instead of on the first search.
    pub fn prepare_search(&self) {
        self.mounts().par_iter().for_each(|m| {
            m.search();
        });
    }

    /// SciQLop's flat filter pass over every segment: (node, fuzzy score).
    pub fn search(&self, query: &str) -> Vec<(NodeId, i32)> {
        let q = parse(query);
        self.mounts()
            .par_iter()
            .flat_map_iter(|m| {
                let index = m.search();
                index.fuzzy(m.store(), &q).into_iter().map(move |(i, s)| (node(m.seg, index.leaves[i]), s))
            })
            .collect()
    }

    /// SciQLop's BM25F signal over every segment, with corpus-wide statistics: (node, raw score).
    pub fn bm25(&self, text: &str) -> Vec<(NodeId, f64)> {
        let mounts = self.mounts();
        let indexes: Vec<&SearchIndex> = mounts.par_iter().map(|m| m.search()).collect();
        bm25_multi(&indexes, text)
            .into_iter()
            .map(|(x, leaf, s)| (node(mounts[x].seg, indexes[x].leaves[leaf]), s))
            .collect()
    }

    /// Drops `seg` and every segment filling one of its nodes, recursively.
    fn drop_segment(&mut self, seg: u32) {
        let filling: Vec<u32> = self.mounts.values().filter(|m| split(m.host).0 == seg && m.host != ROOT)
            .map(|m| m.seg).collect();
        for s in filling {
            self.drop_segment(s);
        }
        self.fills.retain(|_, s| *s != seg);
        self.mounts.remove(&seg);
    }
}

pub const CHANGE_INSERTED: u32 = 1;
pub const CHANGE_REMOVED: u32 = 2;
pub const CHANGE_DATA: u32 = 3;

/// Child rows [position, position + count) of `host` appeared (INSERTED) or disappeared (REMOVED), or `host`'s own
/// data changed (DATA). `seq` is the snapshot's after the change.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Change {
    pub seq: u64,
    pub kind: u32,
    pub position: u32,
    pub count: u32,
    pub host: NodeId,
}

pub type Notify = extern "C" fn(ctx: *mut c_void);

struct Subscriber {
    token: u64,
    notify: Notify,
    ctx: usize,
    active: AtomicBool,
    calling: Mutex<()>, // held during a call: unsubscribe() waits on it
}

thread_local! {
    /// Subscribers this thread is notifying right now: a callback may write or unsubscribe without deadlocking.
    static NOTIFYING: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn notifying(token: u64) -> bool {
    NOTIFYING.with(|n| n.borrow().contains(&token))
}

#[derive(Default)]
pub struct Inventory {
    current: Mutex<Arc<Snapshot>>,
    log: Mutex<VecDeque<(Change, Arc<Snapshot>)>>,
    subscribers: Mutex<Vec<Arc<Subscriber>>>,
    next_token: AtomicU64,
}

#[derive(Debug)]
pub enum MountError {
    NotAHost,
    NotChildless,
    AlreadyFilled,
    NotFinished,
}

impl Inventory {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Attaches a provider's tree under the root as `key`, replacing the one there (removed, then inserted in place).
    pub fn attach(&self, key: &str, shared: Arc<Shared>) -> u32 {
        let seg = segment_of(&shared);
        self.change(|snap, log| {
            let position = match snap.top.iter().position(|s| snap.mounts.get(s).is_some_and(|m| &*m.key == key)) {
                Some(p) => {
                    let old = snap.top.remove(p);
                    snap.drop_segment(old);
                    log(snap, CHANGE_REMOVED, ROOT, p as u32, 1);
                    p
                }
                None => snap.top.len(),
            };
            let root_name = match shared.store.get(0, "name") {
                Some(Meta::Str(n)) if n != "AMDA" => n.to_owned(),
                _ => key.to_owned(),
            };
            let place = Place { root_name: Some(root_name), ..Place::default() };
            snap.mounts.insert(seg, mount(seg, shared, ROOT, key, place));
            snap.top.insert(position, seg);
            log(snap, CHANGE_INSERTED, ROOT, position as u32, 1);
        });
        seg
    }

    pub fn detach(&self, key: &str) -> bool {
        let mut found = false;
        self.change(|snap, log| {
            if let Some(p) = snap.top.iter().position(|s| snap.mounts.get(s).is_some_and(|m| &*m.key == key)) {
                let old = snap.top.remove(p);
                snap.drop_segment(old);
                log(snap, CHANGE_REMOVED, ROOT, p as u32, 1);
                found = true;
            }
        });
        found
    }

    /// Fills `host`, a childless node, with `shared`'s root: its metadata and children.
    pub fn fill(&self, host: NodeId, shared: Arc<Shared>) -> Result<u32, MountError> {
        let seg = segment_of(&shared);
        if shared.store.len() == 0 {
            return Err(MountError::NotFinished);
        }
        let mut result = Ok(seg);
        self.change(|snap, log| {
            result = check_fillable(snap, host);
            if result.is_err() {
                return;
            }
            let (key, place) = (snap.key(host).to_owned(), snap.place_of(host));
            let children = shared.store.children(0).len() as u32;
            snap.mounts.insert(seg, mount(seg, shared.clone(), host, &key, place));
            snap.fills.insert(host, seg);
            if children > 0 {
                log(snap, CHANGE_INSERTED, host, 0, children);
            }
            log(snap, CHANGE_DATA, host, 0, 0);
        });
        result.map(|_| seg)
    }

    /// The snapshot of version `seq`: the current one, or one still in the change log.
    pub fn snapshot_at(&self, seq: u64) -> Option<Arc<Snapshot>> {
        let current = self.snapshot();
        if current.seq == seq {
            return Some(current);
        }
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.iter().find(|(c, _)| c.seq == seq).map(|(_, s)| s.clone())
    }

    /// Changes after `after_seq`, each with the snapshot it leads to. Err when the log no longer reaches back there:
    /// the consumer resets from snapshot().
    pub fn changes_since(&self, after_seq: u64) -> Result<Vec<(Change, Arc<Snapshot>)>, ()> {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        match log.front() {
            Some((first, _)) if first.seq > after_seq + 1 => Err(()),
            _ => Ok(log.iter().filter(|(c, _)| c.seq > after_seq).cloned().collect()),
        }
    }

    pub fn subscribe(&self, notify: Notify, ctx: *mut c_void) -> u64 {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed) + 1;
        let subscriber = Subscriber { token, notify, ctx: ctx as usize, active: AtomicBool::new(true),
                                      calling: Mutex::new(()) };
        self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(subscriber));
        token
    }

    /// Once it returns, `token`'s callback is not running and won't run again (from inside that callback, it
    /// returns at once: the call in progress is the caller's own).
    pub fn unsubscribe(&self, token: u64) {
        let removed = {
            let mut subscribers = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            subscribers.iter().position(|s| s.token == token).map(|i| subscribers.remove(i))
        };
        if let Some(s) = removed {
            s.active.store(false, Ordering::Release);
            if !notifying(token) {
                drop(s.calling.lock().unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    /// Called with no inventory lock held, so a callback may call back in. A write from inside a callback doesn't
    /// notify that same callback again: it reads every change with changes() once it returns.
    /// simplify: two writer threads whose callbacks each unsubscribe the other's can deadlock; post an event instead.
    fn notify_all(&self) {
        let subscribers: Vec<Arc<Subscriber>> = self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for s in subscribers.iter().filter(|s| !notifying(s.token)) {
            let _calling = s.calling.lock().unwrap_or_else(|e| e.into_inner());
            if !s.active.load(Ordering::Acquire) {
                continue;
            }
            NOTIFYING.with(|n| n.borrow_mut().push(s.token));
            (s.notify)(s.ctx as *mut c_void);
            NOTIFYING.with(|n| n.borrow_mut().pop());
        }
    }

    /// Writers are serialized by `current`'s lock. Each logged step publishes its own snapshot, so a consumer replays
    /// the exact intermediate states (e.g. a replaced provider: removed, then inserted). Subscribers are notified
    /// once the snapshot and log locks are released.
    fn change(&self, f: impl FnOnce(&mut Snapshot, &mut dyn FnMut(&mut Snapshot, u32, NodeId, u32, u32))) {
        {
            let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let mut snap: Snapshot = (**current).clone();
            let mut steps: Vec<(Change, Arc<Snapshot>)> = Vec::new();
            f(&mut snap, &mut |s: &mut Snapshot, kind, host, position, count| {
                s.seq += 1;
                steps.push((Change { seq: s.seq, kind, position, count, host }, Arc::new(s.clone())));
            });
            if steps.is_empty() {
                return;
            }
            let Some((_, last)) = steps.last() else { return };
            *current = last.clone();
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            log.extend(steps);
            while log.len() > LOG_SIZE {
                log.pop_front();
            }
        }
        self.notify_all();
    }
}

fn mount(seg: u32, shared: Arc<Shared>, host: NodeId, key: &str, place: Place) -> Arc<Mount> {
    Arc::new(Mount { seg, shared, host, key: key.into(), place, search: OnceLock::new() })
}

fn check_fillable(snap: &Snapshot, host: NodeId) -> Result<u32, MountError> {
    if host == ROOT || snap.resolve(host).is_none() {
        return Err(MountError::NotAHost);
    }
    if snap.fills.contains_key(&host) {
        return Err(MountError::AlreadyFilled);
    }
    if snap.child_count(host) > 0 {
        return Err(MountError::NotChildless);
    }
    Ok(0)
}
