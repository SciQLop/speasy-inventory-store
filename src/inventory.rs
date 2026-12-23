//! The whole inventory as one store made of segments.
//!
//! speasy builds provider trees lazily, one by one, refreshes them independently, and HAPI fills servers and datasets
//! on first access. Each of these is an immutable segment (a Store). The inventory mounts them:
//! - attached under the root, by key: a provider's tree;
//! - filling a childless node of another segment: a lazy node loading (HAPI's load_into replaces the node's content
//!   with metadata + children; such a node has no children before);
//! - added at a path, one by one: virtual products, scenes, plugin nodes. They come after the provider's own children,
//!   and are remembered by path: a provider's refresh drops its tree, then puts them back.
//!
//! Another inventory can be attached under the root too: its tree shows below a folder, with its own ids (segments are
//! numbered per process) and its own search indexes. It keeps changing on its own; each of its changes is logged here.
//!
//! Node ids are (segment << 32 | row). A filled node keeps its id: its content comes from the filling segment's root.
//! Readers work on snapshots (an Arc). Each change makes a new snapshot and logs which child rows appeared or
//! disappeared under which node, so a Qt model replays the changes with matching begin/end row signals.
use crate::search::{bm25_multi, display_name, node_desc, parse, Place, SearchIndex};
use crate::store::{Meta, NodeFields, Store, NONE};
use rayon::prelude::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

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
pub const LEAF_KINDS: [&str; 3] = ["ParameterIndex", "TemplatedParameterIndex", "VirtualProduct"];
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

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Attached, // a provider's tree
    Filling,  // its root stands for its host
    Added,    // its root is a child of its host
    Folder,   // like Added, but created on the way to an added node: gone when empty
    Linked,   // the folder another inventory shows in
}

pub struct Mount {
    pub seg: u32,
    pub shared: Arc<Shared>,
    pub host: NodeId, // the filled node, or the parent of the segment's root
    pub key: Box<str>, // the segment root's key under its parent
    origin: Origin,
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

/// What add() registered, until remove(): mounted, or waiting while a provider's node takes its path.
struct Added {
    path: Vec<String>,
    shared: Arc<Shared>,
}

/// Another inventory shown under a folder, at the version seen last.
struct Link {
    inventory: Arc<Inventory>,
    content: Arc<Snapshot>,
}

/// Persistent maps: a version shares every entry it didn't change with the version before it, so the change log can
/// keep thousands of versions while HAPI loads its datasets one by one (a plain map is copied whole each time).
#[derive(Clone, Default)]
pub struct Snapshot {
    pub seq: u64,
    top: Vec<u32>,
    mounts: imbl::HashMap<u32, Arc<Mount>>,
    fills: imbl::HashMap<NodeId, u32>,
    /// Segments added under a node, after its own children (those under the root are in `top`).
    adds: imbl::HashMap<NodeId, imbl::Vector<u32>>,
    added: imbl::Vector<Arc<Added>>,
    /// By the segment of their folder.
    links: imbl::HashMap<u32, Arc<Link>>,
}

impl Snapshot {
    fn holds(&self, seg: u32) -> bool {
        self.mounts.contains_key(&seg) || self.links.values().any(|l| l.content.holds(seg))
    }

    /// The linked inventory `id` belongs to, with the segment of its folder.
    fn linked(&self, id: NodeId) -> Option<(u32, &Snapshot)> {
        let seg = split(id).0;
        if id == ROOT || self.mounts.contains_key(&seg) {
            return None;
        }
        self.links.iter().find(|(_, l)| l.content.holds(seg)).map(|(&folder, l)| (folder, l.content.as_ref()))
    }

    /// Where the children of `id` come from when it is a linked inventory's node or its folder: that inventory, and
    /// the node there.
    fn linked_children(&self, id: NodeId) -> Option<(&Snapshot, NodeId)> {
        match self.links.get(&split(id).0) {
            Some(link) => Some((link.content.as_ref(), ROOT)),
            None => self.linked(id).map(|(_, content)| (content, id)),
        }
    }

    /// The segment and row holding `id`'s content: a filled node reads its filling segment's root.
    pub fn resolve(&self, id: NodeId) -> Option<(&Mount, u32)> {
        if id == ROOT {
            return None;
        }
        if let Some(seg) = self.fills.get(&id) {
            return self.mounts.get(seg).map(|m| (m.as_ref(), 0));
        }
        let (seg, row) = split(id);
        match self.mounts.get(&seg) {
            Some(m) => m.store().is_live(row).then_some((m.as_ref(), row)),
            None => self.linked(id)?.1.resolve(id),
        }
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
        self.own_count(id) + self.adds.get(&id).map_or(0, |a| a.len() as u32)
    }

    /// Children `id` has in its own segment or linked inventory, without the added ones.
    fn own_count(&self, id: NodeId) -> u32 {
        if let Some((content, there)) = self.linked_children(id) {
            return content.child_count(there);
        }
        self.at(id).map_or(0, |(st, row)| st.children(row).len() as u32)
    }

    pub fn child(&self, id: NodeId, i: u32) -> Option<NodeId> {
        if id == ROOT {
            return self.top.get(i as usize).map(|&seg| node(seg, 0));
        }
        let own = self.own_count(id);
        if i >= own {
            return self.adds.get(&id)?.get((i - own) as usize).map(|&seg| node(seg, 0));
        }
        if let Some((content, there)) = self.linked_children(id) {
            return content.child(there, i);
        }
        let (m, row) = self.resolve(id)?;
        m.store().children(row).get(i as usize).map(|&c| node(m.seg, c))
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        if id == ROOT {
            return None;
        }
        if let Some((folder, content)) = self.linked(id) {
            return content.parent(id).map(|p| if p == ROOT { node(folder, 0) } else { p });
        }
        let (seg, row) = split(id);
        let m = self.mounts.get(&seg).filter(|m| m.store().is_live(row))?;
        let filling = m.origin == Origin::Filling;
        match m.store().parent(row) {
            None if filling => self.parent(m.host),
            None => Some(m.host),
            Some(0) if filling => Some(m.host), // a child of a filling segment's root: the filled node
            Some(p) => Some(node(seg, p)),
        }
    }

    pub fn row_in_parent(&self, id: NodeId) -> Option<u32> {
        if let Some((_, content)) = self.linked(id) {
            return content.row_in_parent(id);
        }
        let parent = self.parent(id)?;
        let (seg, row) = split(id);
        if parent == ROOT {
            return self.top.iter().position(|&s| s == seg).map(|i| i as u32);
        }
        if self.added_mount(id).is_some() {
            let position = self.adds.get(&parent)?.iter().position(|&s| s == seg)?;
            return Some(self.own_count(parent) + position as u32);
        }
        self.mounts.get(&seg).filter(|_| row != 0).map(|m| m.store().place(row))
    }

    pub fn find_child(&self, id: NodeId, key: &str) -> Option<NodeId> {
        if id == ROOT {
            return self.top.iter().find(|s| self.mounts.get(*s).is_some_and(|m| &*m.key == key)).map(|&s| node(s, 0));
        }
        let own = match self.linked_children(id) {
            Some((content, there)) => content.find_child(there, key),
            None => self.resolve(id).and_then(|(m, row)| Some(node(m.seg, m.store().find_child(row, key)?))),
        };
        if own.is_some() {
            return own;
        }
        self.adds.get(&id)?.iter().find(|s| self.mounts.get(*s).is_some_and(|m| &*m.key == key)).map(|&s| node(s, 0))
    }

    fn find(&self, path: &[String]) -> Option<NodeId> {
        path.iter().try_fold(ROOT, |id, key| self.find_child(id, key))
    }

    /// The mount whose root `id` is, if it was added (or is a folder created for one).
    fn added_mount(&self, id: NodeId) -> Option<&Mount> {
        let (seg, row) = split(id);
        let m = self.mounts.get(&seg).filter(|_| row == 0)?;
        matches!(m.origin, Origin::Added | Origin::Folder).then_some(m)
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

    /// The place of a segment whose root becomes a child of `host`.
    fn place_under(&self, host: NodeId, root_name: String) -> Place {
        let mut place = if host == ROOT { Place::default() } else { self.place_of(host) };
        place.above.extend(place.root_name.replace(root_name));
        place.above_desc.extend(self.at(host).and_then(|(st, row)| node_desc(st, row)));
        place
    }

    /// Every segment, those of linked inventories included, with the version it belongs to.
    fn mounts(&self) -> Vec<(&Snapshot, &Mount)> {
        let mut m: Vec<(&Snapshot, &Mount)> = self.mounts.values().map(|m| (self, m.as_ref())).collect();
        m.extend(self.links.values().flat_map(|l| l.content.mounts()));
        m.sort_by_key(|(_, m)| m.seg); // stable order: results don't depend on hash order
        m
    }

    /// Builds every segment's search index now, in parallel, instead of on the first search.
    pub fn prepare_search(&self) {
        self.mounts().par_iter().for_each(|(_, m)| {
            m.search();
        });
    }

    /// The node a search result stands for. A filled node is found by its content, the root of the filling segment, and
    /// no longer by what its own row says.
    fn found(&self, m: &Mount, row: u32) -> Option<NodeId> {
        let id = node(m.seg, row);
        match row {
            _ if self.fills.contains_key(&id) => None,
            0 if m.origin == Origin::Filling => Some(m.host),
            _ => Some(id),
        }
    }

    /// SciQLop's flat filter pass over every segment: (node, fuzzy score).
    pub fn search(&self, query: &str) -> Vec<(NodeId, i32)> {
        let q = parse(query);
        self.mounts()
            .par_iter()
            .flat_map_iter(|&(owner, m)| {
                let index = m.search();
                index.fuzzy(m.store(), &q).into_iter().filter_map(move |(i, s)| Some((owner.found(m, index.leaves[i])?, s)))
            })
            .collect()
    }

    /// SciQLop's BM25F signal over every segment, with corpus-wide statistics: (node, raw score).
    pub fn bm25(&self, text: &str) -> Vec<(NodeId, f64)> {
        let mounts = self.mounts();
        let indexes: Vec<&SearchIndex> = mounts.par_iter().map(|(_, m)| m.search()).collect();
        bm25_multi(&indexes, text)
            .into_iter()
            .filter_map(|(x, leaf, s)| {
                let (owner, m) = mounts[x];
                Some((owner.found(m, indexes[x].leaves[leaf])?, s))
            })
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
        self.adds.retain(|host, _| split(*host).0 != seg);
        self.mounts.remove(&seg);
        if self.links.remove(&seg).is_some() {
            self.drop_orphans();
        }
    }

    /// Drops what was added inside a linked inventory's nodes that are gone.
    fn drop_orphans(&mut self) {
        let orphans: Vec<u32> = self.adds.iter().filter(|(host, _)| self.at(**host).is_none())
            .flat_map(|(_, segments)| segments.iter().copied()).collect();
        for seg in orphans {
            self.drop_segment(seg);
        }
        let gone: Vec<NodeId> = self.adds.keys().copied().filter(|&host| self.at(host).is_none()).collect();
        for host in gone {
            self.adds.remove(&host);
        }
    }

    /// Takes out what was added under `host`, for place_missing() to put back.
    fn take_out_added(&mut self, log: Log, host: NodeId) {
        for seg in self.adds.get(&host).cloned().unwrap_or_default() {
            self.take_out(log, node(seg, 0));
        }
    }

    /// Shows version `content` of the inventory linked at `folder`, one logged step after the version before.
    fn follow(&mut self, log: Log, folder: u32, inventory: &Arc<Inventory>, change: Change, content: Arc<Snapshot>) {
        let host = if change.host == ROOT { node(folder, 0) } else { change.host };
        if change.kind == CHANGE_INSERTED {
            self.take_out_added(log, host); // a new node may take the path of an added one
        }
        self.links.insert(folder, Arc::new(Link { inventory: inventory.clone(), content }));
        self.drop_orphans();
        log(self, change.kind, host, change.position, change.count);
    }

    /// Like follow(), when the steps in between are not known: everything goes, then comes back.
    fn follow_from_scratch(&mut self, log: Log, folder: u32, inventory: &Arc<Inventory>, content: Arc<Snapshot>) {
        let host = node(folder, 0);
        self.take_out_added(log, host);
        let before = self.own_count(host);
        for (kind, count, content) in [(CHANGE_REMOVED, before, Arc::default()),
                                       (CHANGE_INSERTED, content.child_count(ROOT), content)] {
            self.links.insert(folder, Arc::new(Link { inventory: inventory.clone(), content }));
            self.drop_orphans();
            if count > 0 {
                log(self, kind, host, 0, count);
            }
        }
    }

    /// Inserts `shared`'s root under `host`, at row `position` (the end if None).
    fn insert(&mut self, log: Log, shared: Arc<Shared>, host: NodeId, key: &str, origin: Origin, position: Option<u32>) {
        let seg = segment_of(&shared);
        let position = position.unwrap_or_else(|| self.child_count(host));
        let place = self.place_under(host, root_name(&shared.store, key));
        self.mounts.insert(seg, mount(seg, shared, host, key, origin, place));
        if host == ROOT {
            self.top.insert(position as usize, seg);
        } else {
            let own = self.own_count(host);
            self.adds.entry(host).or_default().insert((position - own) as usize, seg);
        }
        log(self, CHANGE_INSERTED, host, position, 1);
    }

    /// Takes out the attached or added segment whose root is `id`, with all that is in it; returns the row it had.
    fn take_out(&mut self, log: Log, id: NodeId) -> Option<u32> {
        let (host, position) = (self.parent(id)?, self.row_in_parent(id)?);
        if host == ROOT {
            self.top.remove(position as usize);
        } else {
            let own = self.own_count(host);
            let siblings = self.adds.get_mut(&host)?;
            siblings.remove((position - own) as usize);
            if siblings.is_empty() {
                self.adds.remove(&host);
            }
        }
        self.drop_segment(split(id).0);
        log(self, CHANGE_REMOVED, host, position, 1);
        Some(position)
    }

    /// Mounts an added node at its path, creating the missing folders.
    fn place(&mut self, log: Log, added: &Added, position: Option<u32>) {
        let Some((key, folders)) = added.path.split_last() else { return };
        let mut host = ROOT;
        for folder in folders {
            host = self.find_child(host, folder).unwrap_or_else(|| {
                let shared = folder_segment(folder);
                let id = node(segment_of(&shared), 0);
                self.insert(log, shared, host, folder, Origin::Folder, None);
                id
            });
        }
        self.insert(log, added.shared.clone(), host, key, Origin::Added, position);
    }

    /// Mounts what is registered but was dropped with the tree it sat in, unless a provider's node now has its path.
    /// Shortest paths first: a registered folder must come before one is created in its place.
    fn place_missing(&mut self, log: Log) {
        let mut missing: Vec<Arc<Added>> =
            self.added.iter().filter(|a| !self.mounts.contains_key(&segment_of(&a.shared))).cloned().collect();
        missing.sort_by_key(|a| a.path.len());
        for a in missing {
            if self.find(&a.path).is_none() {
                self.place(log, &a, None);
            }
        }
    }

    /// Takes out `id` and its parents as long as they are created folders with nothing left in them.
    fn prune_folders(&mut self, log: Log, mut id: NodeId) {
        while self.added_mount(id).is_some_and(|m| m.origin == Origin::Folder) && self.child_count(id) == 0 {
            let parent = self.parent(id).unwrap_or(ROOT);
            self.take_out(log, id);
            id = parent;
        }
    }
}

/// Logs one step of a change: (snapshot after it, kind, host, position, count).
type Log<'a> = &'a mut dyn FnMut(&mut Snapshot, u32, NodeId, u32, u32);

/// A segment root's display name: the "name" metadata (SciQLop's rule), else its key.
fn root_name(store: &Store, key: &str) -> String {
    match store.get(0, "name") {
        Some(Meta::Str(n)) if n != "AMDA" => n.to_owned(),
        _ => key.to_owned(),
    }
}

fn folder_segment(name: &str) -> Arc<Shared> {
    let mut store = Store::default();
    store.start_node(NONE, NodeFields { key: "", name, kind: "SpeasyIndex", provider: "", uid: "" });
    store.finish();
    Arc::new(Shared::new(store))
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
    notify: Box<dyn Fn() + Send + Sync>,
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
    /// The linked inventories this one listens to: by folder segment, with the subscription.
    listening: Mutex<Vec<(u32, Arc<Inventory>, u64)>>,
}

impl Drop for Inventory {
    fn drop(&mut self) {
        for (_, inventory, token) in self.listening.get_mut().unwrap_or_else(|e| e.into_inner()).drain(..) {
            inventory.forget(token);
        }
    }
}

#[derive(Debug)]
pub enum MountError {
    NotAHost,
    NotChildless,
    AlreadyFilled,
    NotFinished,
    BadPath,
    PathTaken,
    AlreadyMounted,
    InsideItself,
}

impl Inventory {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Attaches a provider's tree under the root as `key`, replacing the one there (removed, then inserted in place).
    pub fn attach(&self, key: &str, shared: Arc<Shared>) -> Result<u32, MountError> {
        if !shared.store.is_ready() {
            return Err(MountError::NotFinished);
        }
        let seg = segment_of(&shared);
        self.change(|snap, log| {
            let position = snap.find_child(ROOT, key).and_then(|old| snap.take_out(log, old));
            snap.insert(log, shared, ROOT, key, Origin::Attached, position);
            snap.place_missing(log);
        });
        self.stop_listening_to_detached();
        Ok(seg)
    }

    /// Shows `other` under the root as `key`, replacing what was there. What changes in it later shows here too.
    pub fn link(self: &Arc<Self>, key: &str, other: Arc<Inventory>) -> Result<u32, MountError> {
        static LINKING: Mutex<()> = Mutex::new(()); // two links made at once could close a loop neither sees
        let _linking = LINKING.lock().unwrap_or_else(|e| e.into_inner());
        if other.contains(self) {
            return Err(MountError::InsideItself);
        }
        let folder = folder_segment(key);
        let seg = segment_of(&folder);
        let token = other.listen({
            let me: Weak<Inventory> = Arc::downgrade(self);
            Box::new(move || {
                // Again after what this inventory's own subscribers wrote to `other`: nobody else tells about it.
                while me.upgrade().is_some_and(|me| me.catch_up(seg)) {}
            })
        });
        self.listening.lock().unwrap_or_else(|e| e.into_inner()).push((seg, other.clone(), token));
        let mut result = Ok(seg);
        self.change(|snap, log| {
            let content = other.snapshot();
            let old = snap.find_child(ROOT, key);
            let replaced = old.map_or(0, |id| split(id).0);
            if snap.links.iter().any(|(&folder, l)| folder != replaced && l.inventory.shares_with(&other)) {
                result = Err(MountError::AlreadyMounted);
                return;
            }
            let position = old.and_then(|old| snap.take_out(log, old));
            snap.links.insert(seg, Arc::new(Link { inventory: other.clone(), content }));
            snap.insert(log, folder, ROOT, key, Origin::Linked, position);
            snap.place_missing(log);
        });
        self.stop_listening_to_detached();
        while self.catch_up(seg) {}
        result
    }

    /// Whether `other` is this inventory, or shows somewhere in it.
    fn contains(self: &Arc<Self>, other: &Arc<Inventory>) -> bool {
        Arc::ptr_eq(self, other) || self.snapshot().links.values().any(|l| l.inventory.contains(other))
    }

    /// Whether an inventory shows somewhere in both.
    fn shares_with(self: &Arc<Self>, other: &Arc<Inventory>) -> bool {
        other.contains(self) || self.snapshot().links.values().any(|l| l.inventory.shares_with(other))
    }

    /// Shows what changed in the inventory linked at `folder`. False when nothing did.
    fn catch_up(&self, folder: u32) -> bool {
        let mut changed = false;
        self.change(|snap, log| {
            let Some(link) = snap.links.get(&folder).cloned() else { return };
            match link.inventory.changes_since(link.content.seq) {
                Ok(steps) => {
                    changed = !steps.is_empty();
                    for (step, content) in steps {
                        snap.follow(log, folder, &link.inventory, step, content);
                    }
                }
                Err(()) => {
                    changed = true;
                    snap.follow_from_scratch(log, folder, &link.inventory, link.inventory.snapshot());
                }
            }
            if changed {
                snap.place_missing(log);
            }
        });
        changed
    }

    fn stop_listening_to_detached(&self) {
        let snap = self.snapshot();
        let detached: Vec<_> = {
            let mut listening = self.listening.lock().unwrap_or_else(|e| e.into_inner());
            let (kept, detached) = listening.drain(..).partition(|(folder, _, _)| snap.links.contains_key(folder));
            *listening = kept;
            detached
        };
        for (_, inventory, token) in detached {
            inventory.forget(token);
        }
    }

    pub fn detach(&self, key: &str) -> bool {
        let mut found = false;
        self.change(|snap, log| {
            if let Some(old) = snap.find_child(ROOT, key).filter(|&id| snap.added_mount(id).is_none()) {
                snap.take_out(log, old);
                snap.place_missing(log);
                found = true;
            }
        });
        self.stop_listening_to_detached();
        found
    }

    /// Mounts `shared`'s root at `path`, replacing in place what was added there before.
    pub fn add(&self, path: &[String], shared: Arc<Shared>) -> Result<NodeId, MountError> {
        if path.is_empty() || path.iter().any(String::is_empty) {
            return Err(MountError::BadPath);
        }
        if !shared.store.is_ready() {
            return Err(MountError::NotFinished);
        }
        let seg = segment_of(&shared);
        let mut result = Ok(node(seg, 0));
        self.change(|snap, log| {
            if snap.holds(seg) || snap.added.iter().any(|a| segment_of(&a.shared) == seg) {
                result = Err(MountError::AlreadyMounted);
                return;
            }
            let existing = snap.find(path);
            if existing.is_some_and(|id| snap.added_mount(id).is_none()) {
                result = Err(MountError::PathTaken);
                return;
            }
            let added = Arc::new(Added { path: path.to_vec(), shared });
            match snap.added.iter().position(|a| a.path == path) {
                Some(i) => drop(snap.added.set(i, added.clone())),
                None => snap.added.push_back(added.clone()),
            }
            let position = existing.and_then(|id| snap.take_out(log, id));
            snap.place(log, &added, position);
            snap.place_missing(log); // what was added inside the replaced node
        });
        result
    }

    pub fn remove(&self, path: &[String]) -> bool {
        let mut found = false;
        self.change(|snap, log| {
            let Some(i) = snap.added.iter().position(|a| a.path == path) else { return };
            found = true;
            let id = node(segment_of(&snap.added.remove(i).shared), 0);
            if let Some(host) = snap.parent(id) {
                snap.take_out(log, id);
                snap.place_missing(log); // what was added inside it stays
                snap.prune_folders(log, host);
            }
        });
        found
    }

    /// Fills `host`, a childless node, with `shared`'s root: its metadata and children.
    pub fn fill(&self, host: NodeId, shared: Arc<Shared>) -> Result<u32, MountError> {
        let seg = segment_of(&shared);
        if !shared.store.is_ready() {
            return Err(MountError::NotFinished);
        }
        let mut result = Ok(seg);
        self.change(|snap, log| {
            result = check_fillable(snap, host);
            if result.is_err() {
                return;
            }
            // Added nodes make way, then come back: the content may take their path, and changes the text they inherit.
            snap.take_out_added(log, host);
            let (key, place) = (snap.key(host).to_owned(), snap.place_of(host));
            let children = shared.store.children(0).len() as u32;
            snap.mounts.insert(seg, mount(seg, shared.clone(), host, &key, Origin::Filling, place));
            snap.fills.insert(host, seg);
            if children > 0 {
                log(snap, CHANGE_INSERTED, host, 0, children);
            }
            log(snap, CHANGE_DATA, host, 0, 0);
            snap.place_missing(log);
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
        let ctx = ctx as usize;
        self.listen(Box::new(move || notify(ctx as *mut c_void)))
    }

    fn listen(&self, notify: Box<dyn Fn() + Send + Sync>) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1); // for all inventories: NOTIFYING mixes theirs
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        let subscriber = Subscriber { token, notify, active: AtomicBool::new(true), calling: Mutex::new(()) };
        self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(subscriber));
        token
    }

    /// Once it returns, `token`'s callback is not running and won't run again (from inside that callback, it
    /// returns at once: the call in progress is the caller's own).
    pub fn unsubscribe(&self, token: u64) {
        if let Some(s) = self.forget(token) {
            if !notifying(token) {
                drop(s.calling.lock().unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    /// Like unsubscribe(), but a call in progress may still end later.
    fn forget(&self, token: u64) -> Option<Arc<Subscriber>> {
        let mut subscribers = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        let subscriber = subscribers.iter().position(|s| s.token == token).map(|i| subscribers.remove(i))?;
        subscriber.active.store(false, Ordering::Release);
        Some(subscriber)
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
            (s.notify)();
            NOTIFYING.with(|n| n.borrow_mut().pop());
        }
    }

    /// Writers are serialized by `current`'s lock. Each logged step publishes its own snapshot, so a consumer replays
    /// the exact intermediate states (e.g. a replaced provider: removed, then inserted). Subscribers are notified
    /// once the snapshot and log locks are released.
    fn change(&self, f: impl FnOnce(&mut Snapshot, Log)) {
        {
            let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let mut snap: Snapshot = (**current).clone();
            let mut steps: Vec<(Change, Arc<Snapshot>)> = Vec::new();
            f(&mut snap, &mut |s: &mut Snapshot, kind, host, position, count| {
                s.seq += 1;
                steps.push((Change { seq: s.seq, kind, position, count, host }, Arc::new(s.clone())));
            });
            *current = Arc::new(snap); // even with no step: removing a hidden node changes no visible row
            if steps.is_empty() {
                return;
            }
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            log.extend(steps);
            while log.len() > LOG_SIZE {
                log.pop_front();
            }
        }
        self.notify_all();
    }
}

fn mount(seg: u32, shared: Arc<Shared>, host: NodeId, key: &str, origin: Origin, place: Place) -> Arc<Mount> {
    Arc::new(Mount { seg, shared, host, key: key.into(), origin, place, search: OnceLock::new() })
}

fn check_fillable(snap: &Snapshot, host: NodeId) -> Result<u32, MountError> {
    let not_filled_here = snap.linked_children(host).is_some(); // a linked inventory's node is filled over there
    if host == ROOT || not_filled_here || snap.resolve(host).is_none() {
        return Err(MountError::NotAHost);
    }
    if snap.fills.contains_key(&host) {
        return Err(MountError::AlreadyFilled);
    }
    let created_folder = snap.added_mount(host).is_some_and(|m| m.origin == Origin::Folder);
    if snap.own_count(host) > 0 || created_folder {
        return Err(MountError::NotChildless);
    }
    Ok(0)
}
