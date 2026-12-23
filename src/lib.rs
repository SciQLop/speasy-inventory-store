//! Python bindings. Row ids are plain ints; node 0 is the root.
mod capi_db;
mod interner;
mod inventory;
mod json;
mod search;
mod store;

use json::{NodeRef, SPZ_KEYS};
use pyo3::exceptions::{PyIndexError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBool, PyBytes, PyCapsule, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use std::sync::Arc;
use store::{MAX_VALUE_DEPTH, Meta, NodeFields, OTHER, Store, Val, NONE};

/// Python values into the store: exact types only, anything else is kept as the object itself (opaque).
struct Ingest<'a> {
    store: &'a mut Store,
    opaque: &'a mut Vec<Py<PyAny>>,
}

impl Ingest<'_> {
    fn val(&mut self, v: &Bound<PyAny>, depth: usize) -> PyResult<Val> {
        if depth > MAX_VALUE_DEPTH {
            return Err(PyValueError::new_err("a metadata value is nested too deep"));
        }
        Ok(if v.is_exact_instance_of::<PyString>() {
            Val::Str(self.store.s.intern(v.cast::<PyString>()?.to_str()?))
        } else if v.is_none() {
            Val::Null
        } else if v.is_exact_instance_of::<PyBool>() {
            Val::Bool(v.is_truthy()?)
        } else if v.is_exact_instance_of::<PyFloat>() {
            Val::Float(v.extract()?)
        } else if let Some(i) = v.is_exact_instance_of::<PyInt>().then(|| v.extract::<i64>().ok()).flatten() {
            Val::Int(i)
        } else if v.is_exact_instance_of::<PyList>() {
            Val::List(self.items(v, depth)?)
        } else if v.is_exact_instance_of::<PyTuple>() {
            Val::Tuple(self.items(v, depth)?)
        } else if let Some(d) = v.cast::<PyDict>().ok().filter(|d| is_plain_dict(d)) {
            let entries: PyResult<Vec<_>> = d
                .iter()
                .map(|(k, x)| Ok((self.store.s.intern(k.cast::<PyString>()?.to_str()?), self.val(&x, depth + 1)?)))
                .collect();
            Val::Dict(entries?)
        } else {
            let text = v.str()?.to_string(); // may fail: the object and its text are added together, or not at all
            self.opaque.push(v.clone().unbind());
            self.store.opaque(&text)
        })
    }

    fn items(&mut self, v: &Bound<PyAny>, depth: usize) -> PyResult<Vec<Val>> {
        v.try_iter()?.map(|x| self.val(&x?, depth + 1)).collect()
    }

    fn meta(&mut self, i: u32, key: &str, v: &Bound<PyAny>) -> PyResult<()> {
        let value = self.val(v, 0)?;
        self.store.push_meta(i, key, value);
        Ok(())
    }

    fn check_depth(&self, parent: u32) -> PyResult<()> {
        let fits = parent == NONE || self.store.takes_children(parent);
        if fits { Ok(()) } else { Err(PyValueError::new_err("the tree is too deep")) }
    }

    fn node(&mut self, parent: u32, key: &str, node: &Bound<PyDict>) -> PyResult<()> {
        let [name, kind, provider, uid] =
            ["__spz_name__", "__spz_type__", "__spz_provider__", "__spz_uid__"].map(|k| str_field(node, k));
        self.check_depth(parent)?;
        let fields = NodeFields { key, name: &name?, kind: &kind?, provider: &provider?, uid: &uid? };
        let id = self.store.start_node(parent, fields);
        let mut children = Vec::new();
        for (k, v) in node.iter() {
            let k = k.str()?.to_string();
            if SPZ_KEYS.contains(&k.as_str()) {
                continue;
            }
            match v.cast::<PyDict>() {
                Ok(d) if d.contains("__spz_type__")? => children.push((k, d.clone())),
                _ => self.meta(id, &k, &v)?,
            }
        }
        for (k, child) in children {
            self.node(id, &k, &child)?;
        }
        Ok(())
    }
}

/// math.nan itself: Python finds two lists holding NaN equal only if it is the same object.
fn nan(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    static NAN: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    let nan = NAN.get_or_try_init(py, || py.import("math")?.getattr("nan").map(Bound::unbind))?;
    Ok(nan.bind(py).clone())
}

fn is_plain_dict(d: &Bound<PyDict>) -> bool {
    d.is_exact_instance_of::<PyDict>() && d.keys().iter().all(|k| k.is_exact_instance_of::<PyString>())
}

fn str_field(d: &Bound<PyDict>, key: &str) -> PyResult<String> {
    Ok(match d.get_item(key)? {
        Some(v) => v.str()?.to_string(),
        None => String::new(),
    })
}

/// Store values out to Python. With `cache`, one Python string object per distinct string, so the legacy tree and
/// its pickle share them too.
struct Out<'py, 'a> {
    py: Python<'py>,
    store: &'a Store,
    opaque: &'a [Py<PyAny>],
    strings: Vec<Option<Bound<'py, PyString>>>,
}

impl<'py, 'a> Out<'py, 'a> {
    fn new(py: Python<'py>, store: &'a Store, opaque: &'a [Py<PyAny>], cache: bool) -> Self {
        Out { py, store, opaque, strings: if cache { vec![None; store.s.len()] } else { Vec::new() } }
    }

    fn s(&mut self, id: u32) -> Bound<'py, PyString> {
        let (py, store) = (self.py, self.store);
        match self.strings.get_mut(id as usize) {
            Some(slot) => slot.get_or_insert_with(|| PyString::new(py, store.s.str(id))).clone(),
            None => PyString::new(py, store.s.str(id)),
        }
    }

    fn val(&mut self, v: &Val) -> PyResult<Bound<'py, PyAny>> {
        let py = self.py;
        Ok(match v {
            Val::Str(id) => self.s(*id).into_any(),
            Val::Int(i) => i.into_pyobject(py)?.into_any(),
            Val::Float(f) if f.is_nan() => nan(py)?,
            Val::Float(f) => f.into_pyobject(py)?.into_any(),
            Val::Bool(b) => PyBool::new(py, *b).to_owned().into_any(),
            Val::Null => py.None().into_bound(py),
            Val::List(items) => PyList::new(py, self.items(items)?)?.into_any(),
            Val::Tuple(items) => PyTuple::new(py, self.items(items)?)?.into_any(),
            Val::Dict(entries) => {
                let d = PyDict::new(py);
                for (k, x) in entries {
                    d.set_item(self.s(*k), self.val(x)?)?;
                }
                d.into_any()
            }
            Val::Opaque(i) => self.opaque[*i as usize].bind(py).clone(),
        })
    }

    fn items(&mut self, items: &[Val]) -> PyResult<Vec<Bound<'py, PyAny>>> {
        items.iter().map(|x| self.val(x)).collect()
    }

    fn meta(&mut self, m: Meta) -> PyResult<Bound<'py, PyAny>> {
        match m {
            Meta::Str(s) => Ok(PyString::new(self.py, s).into_any()),
            Meta::Other(v) => self.val(v),
        }
    }

    fn legacy(&mut self, i: u32, types: &Bound<'py, PyDict>, default: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let st = self.store;
        let [_, name, kind, provider, uid] = st.raw(i);
        let cls = types.get_item(self.s(kind))?.unwrap_or_else(|| default.clone());
        let obj = cls.call_method1("__new__", (&cls,))?;
        let dict = obj.getattr("__dict__")?.cast_into::<PyDict>()?;
        for &(k, v) in st.raw_meta(i) {
            let value = if v & OTHER != 0 { self.val(st.other(v))? } else { self.s(v).into_any() };
            dict.set_item(self.s(k), value)?;
        }
        for &c in st.children(i) {
            dict.set_item(self.s(st.raw(c)[0]), self.legacy(c, types, default)?)?;
        }
        for (k, v) in SPZ_KEYS.iter().zip([kind, name, provider, uid]) {
            dict.set_item(PyString::intern(self.py, k), self.s(v))?;
        }
        Ok(obj)
    }
}

#[pyclass(name = "NativeStore", module = "inventory_store")]
struct PyStore {
    shared: Arc<inventory::Shared>,
}

impl PyStore {
    fn of(store: Store) -> PyStore {
        PyStore { shared: Arc::new(inventory::Shared::new(store)) }
    }

    fn st(&self) -> &Store {
        &self.shared.store
    }

    fn check(&self, i: u32) -> PyResult<u32> {
        if self.st().is_live(i) { Ok(i) } else { Err(PyIndexError::new_err(format!("no node at row {i}"))) }
    }

    fn index(&self) -> PyResult<&search::SearchIndex> {
        self.shared.search.get().ok_or_else(|| PyValueError::new_err("call build_search() first"))
    }

    fn finished(&self) -> PyResult<&Store> {
        Some(self.st()).filter(|st| st.is_finished()).ok_or_else(|| PyValueError::new_err("call finish() first"))
    }

    /// To change the store, before finish(): only finished ones are shared.
    fn ingest(&mut self) -> PyResult<Ingest<'_>> {
        let shared = Arc::get_mut(&mut self.shared)
            .filter(|shared| !shared.store.is_finished())
            .ok_or_else(|| PyValueError::new_err("this store is finished: it can't change anymore"))?;
        Ok(Ingest { store: &mut shared.store, opaque: &mut shared.opaque })
    }
}

#[pymethods]
impl PyStore {
    #[new]
    fn new() -> Self {
        PyStore::of(Store::default())
    }

    #[staticmethod]
    fn from_json(text: &str) -> PyResult<Self> {
        json::from_json(text)
            .map(PyStore::of)
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }

    /// With finish=False, the store can still change.
    #[staticmethod]
    #[pyo3(signature = (root, finish=true))]
    fn from_dict(root: &Bound<PyDict>, finish: bool) -> PyResult<Self> {
        let mut store = PyStore::new();
        let mut ingest = store.ingest()?;
        ingest.node(NONE, "", root)?;
        if finish {
            ingest.store.finish();
        }
        Ok(store)
    }

    /// The store to_bytes() saved; with finish=False, it can still change. ValueError if the data is damaged or in
    /// another version of the format: build the store again then.
    #[staticmethod]
    #[pyo3(signature = (data, finish=true))]
    fn from_bytes(py: Python, data: &[u8], finish: bool) -> PyResult<Self> {
        py.detach(|| Store::from_bytes(data, finish)).map(PyStore::of).map_err(PyValueError::new_err)
    }

    /// The whole store, finished or not, for a cache: from_bytes() loads it faster than building it again. Rows are
    /// numbered again: don't keep them across. ValueError if a metadata value is a Python object the store only refers
    /// to (datetime, numpy scalar...).
    fn to_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let data = py.detach(|| self.st().to_bytes()).map_err(PyValueError::new_err)?;
        Ok(PyBytes::new(py, &data))
    }

    /// Builder API: one call per node, parents before children; call finish() at the end. The first node is the root,
    /// with no parent. Until finish(), the store can be read and changed like nested dicts: adding on an existing key
    /// replaces what was there, in its place. Rows never change, those of removed nodes are not used again.
    #[pyo3(signature = (parent, key, name, kind, provider, uid, meta=None))]
    fn add(
        &mut self, parent: Option<u32>, key: &str, name: &str, kind: &str, provider: &str, uid: &str,
        meta: Option<&Bound<PyDict>>,
    ) -> PyResult<u32> {
        match parent {
            Some(p) => { self.check(p)?; }
            None if self.st().len() > 0 => return Err(PyValueError::new_err("this store already has a root")),
            None => {}
        }
        let mut ingest = self.ingest()?;
        let parent = parent.unwrap_or(NONE);
        ingest.check_depth(parent)?;
        // all that can fail comes first: a failed call must not have replaced a child
        let meta: Vec<(String, Val)> = meta.into_iter().flat_map(|m| m.iter())
            .map(|(k, v)| Ok((k.str()?.to_string(), ingest.val(&v, 0)?)))
            .collect::<PyResult<_>>()?;
        let id = ingest.store.start_node(parent, NodeFields { key, name, kind, provider, uid });
        for (k, v) in meta {
            ingest.store.push_meta(id, &k, v);
        }
        Ok(id)
    }

    /// Adds or overwrites one metadata value; a child of that name is removed.
    fn set_meta(&mut self, i: u32, key: &str, value: &Bound<PyAny>) -> PyResult<()> {
        let i = self.check(i)?;
        let mut ingest = self.ingest()?;
        let value = ingest.val(value, 0)?;
        ingest.store.set_meta(i, key, value);
        Ok(())
    }

    /// Removes what the node has under `key`: a metadata value, or a child and everything below it. False if nothing.
    fn remove(&mut self, i: u32, key: &str) -> PyResult<bool> {
        let i = self.check(i)?;
        Ok(self.ingest()?.store.remove(i, key))
    }

    #[pyo3(signature = (i, *, name=None, kind=None, provider=None, uid=None))]
    fn set_fields(
        &mut self, i: u32, name: Option<&str>, kind: Option<&str>, provider: Option<&str>, uid: Option<&str>,
    ) -> PyResult<()> {
        let i = self.check(i)?;
        self.ingest()?.store.set_fields(i, [name, kind, provider, uid]);
        Ok(())
    }

    fn finish(&mut self) -> PyResult<()> {
        self.ingest()?.store.finish();
        Ok(())
    }

    #[getter(finished)]
    fn is_finished(&self) -> bool {
        self.st().is_finished()
    }

    /// Number of rows, those of removed nodes included.
    fn __len__(&self) -> usize {
        self.st().len()
    }

    fn key(&self, i: u32) -> PyResult<&str> {
        Ok(self.st().key(self.check(i)?))
    }
    fn name(&self, i: u32) -> PyResult<&str> {
        Ok(self.st().name(self.check(i)?))
    }
    fn kind(&self, i: u32) -> PyResult<&str> {
        Ok(self.st().kind(self.check(i)?))
    }
    fn provider(&self, i: u32) -> PyResult<&str> {
        Ok(self.st().provider(self.check(i)?))
    }
    fn uid(&self, i: u32) -> PyResult<&str> {
        Ok(self.st().uid(self.check(i)?))
    }
    fn parent_of(&self, i: u32) -> PyResult<Option<u32>> {
        Ok(self.st().parent(self.check(i)?))
    }
    fn children(&self, i: u32) -> PyResult<Vec<u32>> {
        Ok(self.st().children(self.check(i)?).to_vec())
    }

    fn meta<'py>(&self, py: Python<'py>, i: u32) -> PyResult<Bound<'py, PyDict>> {
        let mut out = Out::new(py, self.st(), &self.shared.opaque, false);
        let d = PyDict::new(py);
        for (k, v) in self.st().meta(self.check(i)?) {
            d.set_item(k, out.meta(v)?)?;
        }
        Ok(d)
    }

    fn get<'py>(&self, py: Python<'py>, i: u32, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
        let mut out = Out::new(py, self.st(), &self.shared.opaque, false);
        self.st().get(self.check(i)?, key).map(|m| out.meta(m)).transpose()
    }

    fn find_uid(&self, provider: &str, uid: &str) -> PyResult<Option<u32>> {
        Ok(self.finished()?.find_uid(provider, uid))
    }

    /// One attribute of a node, for the views: (True, child row) or (False, metadata value); None if absent.
    fn lookup<'py>(&self, py: Python<'py>, i: u32, key: &str) -> PyResult<Option<(bool, Bound<'py, PyAny>)>> {
        let i = self.check(i)?;
        if let Some(c) = self.st().find_child(i, key) {
            return Ok(Some((true, c.into_pyobject(py)?.into_any())));
        }
        let mut out = Out::new(py, self.st(), &self.shared.opaque, false);
        self.st().get(i, key).map(|m| Ok((false, out.meta(m)?))).transpose()
    }

    /// Children keys of a node, in order.
    fn child_keys(&self, i: u32) -> PyResult<Vec<&str>> {
        Ok(self.st().children(self.check(i)?).iter().map(|&c| self.st().key(c)).collect())
    }

    fn find_path(&self, path: &str) -> Option<u32> {
        self.st().find_path(path)
    }

    #[pyo3(signature = (provider=None, kind=None, contains=None))]
    fn filter(&self, provider: Option<&str>, kind: Option<&str>, contains: Option<(String, String)>) -> Vec<u32> {
        self.st().filter(provider, kind, contains.as_ref().map(|(k, t)| (k.as_str(), t.as_str())))
    }

    fn to_json(&self) -> PyResult<String> {
        if self.st().len() == 0 {
            return Err(PyValueError::new_err("the store is empty"));
        }
        serde_json::to_string(&NodeRef { store: self.st(), id: 0 })
            .map(json::unquote_nonfinite)
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }

    /// Rebuilds a tree of the old index classes ({type name: class}) from `row` down, for the legacy pickle.
    #[pyo3(signature = (types, default, row=0))]
    fn to_legacy<'py>(&self, py: Python<'py>, types: &Bound<'py, PyDict>, default: &Bound<'py, PyAny>, row: u32)
        -> PyResult<Bound<'py, PyAny>> {
        let row = self.check(row)?;
        Out::new(py, self.st(), &self.shared.opaque, true).legacy(row, types, default)
    }

    fn heap_bytes(&self) -> usize {
        self.st().heap_bytes()
    }

    /// Builds SciQLop's search corpus (one path and one meta text per leaf) and its BM25F index.
    #[pyo3(signature = (leaf_kinds=inventory::LEAF_KINDS.map(str::to_owned).to_vec()))]
    fn build_search(&self, py: Python, leaf_kinds: Vec<String>) -> PyResult<usize> {
        self.finished()?;
        let kinds: Vec<&str> = leaf_kinds.iter().map(String::as_str).collect();
        let shared = &self.shared;
        Ok(py.detach(|| {
            shared.search.get_or_init(|| search::SearchIndex::build(&shared.store, &kinds, search::Place::default()))
                .leaves.len()
        }))
    }

    fn search_heap_bytes(&self) -> usize {
        self.shared.search.get().map_or(0, search::SearchIndex::heap_bytes)
    }

    /// (path text, meta text) of every leaf, by row: SciQLop's corpus_snapshot.
    fn corpus(&self) -> PyResult<Vec<(u32, String, String)>> {
        let (inner, index) = (self.st(), self.index()?);
        Ok(index.leaves.iter().map(|&r| { let (p, m) = search::leaf_texts(inner, r, &index.place); (r, p, m) }).collect())
    }

    /// The flat filter model's pass: query syntax, filters, fuzzy score. [(row, score)] for non-zero scores.
    fn search(&self, py: Python, query: &str) -> PyResult<Vec<(u32, i32)>> {
        let (index, inner) = (self.index()?, self.st());
        let q = search::parse(query);
        let hits = py.detach(|| index.fuzzy(inner, &q));
        Ok(hits.into_iter().map(|(i, s)| (index.leaves[i], s)).collect())
    }

    /// SciQLop's BM25F signal: [(row, raw score)] for leaves matching at least one term.
    fn bm25(&self, py: Python, text: &str) -> PyResult<Vec<(u32, f64)>> {
        let index = self.index()?;
        let hits = py.detach(|| index.bm25(text));
        Ok(hits.into_iter().map(|(i, s)| (index.leaves[i], s)).collect())
    }

    /// Identifies this store: two stores never share it.
    #[getter]
    fn generation(&self) -> u64 {
        self.shared.generation
    }

    /// This store's segment number once mounted in an Inventory: node ids are (segment << 32 | row).
    #[getter]
    fn segment(&self) -> u32 {
        inventory::segment_of(&self.shared)
    }
}

/// The whole inventory, made of segments (NativeStores) mounted as speasy loads them: attached under the root by
/// key (a provider's tree), or filling a childless node (a lazy node loading). Node ids are (segment << 32 | row);
/// the root is 0. Mounting shares the store: it can't change afterwards.
#[pyclass(name = "Inventory", module = "inventory_store", frozen)]
struct PyInventory {
    inner: Arc<inventory::Inventory>,
}

#[derive(FromPyObject)]
enum Attachable<'py> {
    Store(PyRef<'py, PyStore>),
    Inventory(PyRef<'py, PyInventory>),
}

#[pymethods]
impl PyInventory {
    #[new]
    fn new() -> Self {
        PyInventory { inner: Arc::new(inventory::Inventory::default()) }
    }

    /// Attaches `content`, a NativeStore or another Inventory, under the root as `key`, replacing what was there.
    /// Returns its segment. An inventory keeps its node ids and goes on changing: what changes in it shows here too.
    /// Searches cover both, scored as a single inventory.
    fn attach(&self, key: &str, content: Attachable<'_>) -> PyResult<u32> {
        match content {
            Attachable::Store(store) => self.inner.attach(key, store.shared.clone()),
            Attachable::Inventory(inventory) => self.inner.link(key, inventory.inner.clone()),
        }
        .map_err(|e| mount_error(e, key))
    }

    fn detach(&self, key: &str) -> bool {
        self.inner.detach(key)
    }

    /// Puts `store`'s root at `path` (attribute keys from the root) and returns its node. For what is registered one
    /// by one next to the providers' trees: virtual products, scenes, plugin nodes. Missing folders are created;
    /// adding at the same path again replaces it in place. It stays until remove(path), whatever happens to the
    /// provider's tree it sits in. A provider's own node can't be replaced; one that appears later at that path hides
    /// the added one until it goes.
    fn add(&self, path: Vec<String>, store: PyRef<'_, PyStore>) -> PyResult<u64> {
        self.inner.add(&path, store.shared.clone()).map_err(|e| mount_error(e, &path.join("//")))
    }

    /// Takes out what add() put at `path`, with the folders created for it that end up empty. False if nothing was.
    fn remove(&self, path: Vec<String>) -> bool {
        self.inner.remove(&path)
    }

    /// Fills the childless node `host` with `store`'s root (its metadata and children). Returns its segment.
    fn fill(&self, host: u64, store: PyRef<'_, PyStore>) -> PyResult<u32> {
        self.inner.fill(host, store.shared.clone()).map_err(|e| mount_error(e, &format!("node {host:#x}")))
    }

    #[getter]
    fn seq(&self) -> u64 {
        self.inner.snapshot().seq
    }

    fn top(&self) -> Vec<(String, u32)> {
        self.inner.snapshot().top()
    }

    fn children(&self, node: u64) -> Vec<u64> {
        let snap = self.inner.snapshot();
        (0..snap.child_count(node)).filter_map(|i| snap.child(node, i)).collect()
    }

    fn parent(&self, node: u64) -> Option<u64> {
        self.inner.snapshot().parent(node)
    }

    fn row_in_parent(&self, node: u64) -> Option<u32> {
        self.inner.snapshot().row_in_parent(node)
    }

    fn find_child(&self, node: u64, key: &str) -> Option<u64> {
        self.inner.snapshot().find_child(node, key)
    }

    fn key(&self, node: u64) -> String {
        self.inner.snapshot().key(node).to_owned()
    }

    fn display(&self, node: u64) -> String {
        self.inner.snapshot().display(node)
    }

    /// (segment, row) holding `node`'s content: a filled node's content is its filling segment's root.
    fn resolve(&self, node: u64) -> Option<(u32, u32)> {
        self.inner.snapshot().resolve(node).map(|(m, row)| (m.seg, row))
    }

    /// SciQLop's flat filter pass over every segment: [(node, fuzzy score)].
    fn search(&self, py: Python, query: &str) -> Vec<(u64, i32)> {
        let snap = self.inner.snapshot();
        py.detach(|| snap.search(query))
    }

    /// SciQLop's BM25F over every segment, with corpus-wide statistics: [(node, raw score)].
    fn bm25(&self, py: Python, text: &str) -> Vec<(u64, f64)> {
        let snap = self.inner.snapshot();
        py.detach(|| snap.bm25(text))
    }

    /// The database-like C interface (inventory_db.h), in a PyCapsule named "speasy.inventory_db.v1":
    /// call its connect() while holding the capsule; after that, C holds only integers.
    fn __inventory_db_c_api__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyCapsule>> {
        PyCapsule::new_with_value(py, capi_db::DbCapsule(capi_db::api(&self.inner)), capi_db::DB_CAPSULE_NAME)
    }
}

fn mount_error(error: inventory::MountError, target: &str) -> PyErr {
    use inventory::MountError::*;
    PyValueError::new_err(match error {
        NotAHost => format!("{target} is not in this inventory"),
        NotChildless => format!("{target} has children: only a childless (lazy) node can be filled"),
        AlreadyFilled => format!("{target} is already filled"),
        NotFinished => "the store is empty or unfinished: build it and call finish() first".to_owned(),
        BadPath => format!("bad path {target:?}: it needs at least one key, and no empty one"),
        PathTaken => format!("{target} is a provider's own node: it can't be replaced"),
        AlreadyMounted => format!("{target}: what you add is already in this inventory, it can't show twice"),
        InsideItself => format!("{target}: an inventory can't contain itself"),
    })
}

#[pyfunction]
fn subsequence_score(query: &str, candidate: &str) -> i32 {
    let q: Vec<char> = query.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
    search::subsequence_score(&q, candidate)
}

/// (free text tokens, [(field, value)]), as SciQLopPlots' QueryParser gives them.
#[pyfunction]
fn parse_query(text: &str) -> (Vec<String>, Vec<(String, String)>) {
    let q = search::parse(text);
    (q.free_text, q.filters.into_iter().map(|f| (f.field, f.value)).collect())
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyStore>()?;
    m.add_class::<PyInventory>()?;
    m.add_function(wrap_pyfunction!(subsequence_score, m)?)?;
    m.add_function(wrap_pyfunction!(parse_query, m)?)
}
