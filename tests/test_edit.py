"""A store can be read and changed until finish(), like the Python tree speasy's providers build."""
import datetime
import json
import math
import random
import threading

import pytest
from speasy_inventory_store import Inventory, NativeStore

FOLDER, LEAF = "SpeasyIndex", "ParameterIndex"


def add(store, parent, key, kind=FOLDER, meta=None, uid=None):
    return store.add(parent, key, key.upper(), kind, "p", uid or key, meta)


def small():
    """root / f / (a, b, c), before finish()"""
    store = NativeStore()
    root = add(store, None, "")
    folder = add(store, root, "f", meta={"desc": "folder"})
    leaves = [add(store, folder, k, LEAF, {"x": 1, "y": "why", "z": None}) for k in "abc"]
    return store, folder, leaves


def as_dict(store, row=0):
    children = zip(store.child_keys(row), store.children(row))
    return {"": (store.name(row), store.kind(row), store.uid(row)), "meta": list(store.meta(row).items()),
            "children": [(k, as_dict(store, c)) for k, c in children]}


def every_form(store):
    """The tree while editing, saved, saved and reopened, then finished."""
    saved = store.to_bytes()
    yield as_dict(store)
    yield as_dict(NativeStore.from_bytes(saved))
    yield as_dict(NativeStore.from_bytes(saved, finish=False))
    store.finish()
    yield as_dict(store)
    yield as_dict(NativeStore.from_bytes(store.to_bytes()))


def test_everything_can_be_read_before_finish():
    store, folder, (a, b, c) = small()
    assert not store.finished
    assert store.children(folder) == [a, b, c] and store.child_keys(folder) == ["a", "b", "c"]
    assert store.lookup(folder, "b") == (True, b) and store.lookup(folder, "desc") == (False, "folder")
    assert store.lookup(folder, "nope") is None
    assert store.meta(a) == {"x": 1, "y": "why", "z": None} and store.get(a, "y") == "why"
    assert (store.name(a), store.kind(a), store.provider(a), store.uid(a)) == ("A", LEAF, "p", "a")
    assert store.parent_of(a) == folder and store.find_path("f/c") == c and store.filter(kind=LEAF) == [a, b, c]
    store.finish()
    assert store.finished and store.children(folder) == [a, b, c]


def test_metadata_edits_keep_the_order_of_a_dict():
    store, _, (a, *_) = small()
    store.set_meta(a, "x", [1, "two"])
    store.set_meta(a, "new", 2.5)
    assert store.remove(a, "y") and not store.remove(a, "y")
    for form in every_form(store):
        assert form["children"][0][1]["children"][0][1]["meta"] == [("x", [1, "two"]), ("z", None), ("new", 2.5)]


def test_fields_can_be_changed():
    store, _, (a, b, _) = small()
    store.set_fields(a, name="other name")
    store.set_fields(b, kind=FOLDER, provider="q", uid="new uid")
    store.finish()
    assert (store.name(a), store.kind(a), store.uid(a)) == ("other name", LEAF, "a")
    assert (store.name(b), store.kind(b)) == ("B", FOLDER)
    assert store.find_uid("q", "new uid") == b and store.find_uid("p", "b") is None


def test_a_removed_child_is_gone_with_its_subtree_and_rows_do_not_move():
    store, folder, (a, b, c) = small()
    below = add(store, b, "below", LEAF)
    assert store.remove(folder, "b")
    d = add(store, folder, "d", LEAF)
    for _ in range(2):
        assert store.children(folder) == [a, c, d] and store.uid(c) == "c"
        assert store.filter(kind=LEAF) == [a, c, d]
        for gone in (b, below):
            with pytest.raises(IndexError):
                store.name(gone)
        store.finish() if not store.finished else None
    assert store.find_uid("p", "b") is None and store.find_uid("p", "below") is None
    assert store.build_search() == 3


def test_adding_on_an_existing_key_replaces_it_in_its_place():
    store, folder, (a, b, c) = small()
    new = add(store, folder, "a", LEAF, uid="new")
    assert store.children(folder) == [new, b, c] and store.lookup(folder, "a") == (True, new)
    for form in every_form(store):
        assert [(k, v[""][2]) for k, v in form["children"][0][1]["children"]] == [("a", "new"), ("b", "b"), ("c", "c")]


def test_children_and_metadata_share_their_keys():
    store, folder, (a, *_) = small()
    child = add(store, folder, "desc", LEAF)
    assert store.meta(folder) == {} and store.lookup(folder, "desc") == (True, child)
    store.set_meta(folder, "a", 1)
    assert store.lookup(folder, "a") == (False, 1) and a not in store.children(folder)


def test_an_inventory_places_replaced_children_right():
    store, folder, _ = small()
    add(store, folder, "a", LEAF, uid="new")
    gone, = (add(store, folder, "gone", LEAF),)
    store.remove(folder, "gone")
    store.finish()
    inventory = Inventory()
    segment = inventory.attach("p", store)
    parent = inventory.find_child(inventory.find_child(0, "p"), "f")
    children = inventory.children(parent)
    assert [inventory.key(n) for n in children] == ["a", "b", "c"]
    assert [inventory.row_in_parent(n) for n in children] == [0, 1, 2]
    assert inventory.resolve(segment << 32 | gone) is None and inventory.parent(segment << 32 | gone) is None


def test_a_saved_store_can_be_reopened_for_editing():
    store, _, _ = small()
    again = NativeStore.from_bytes(store.to_bytes(), finish=False)
    row = add(again, again.find_path("f"), "private", LEAF)
    again.finish()
    assert again.find_uid("p", "private") == row


def test_from_dict_can_stay_editable():
    tree = {"__spz_name__": "r", "__spz_type__": FOLDER, "__spz_provider__": "p", "__spz_uid__": "r", "a": 1}
    store = NativeStore.from_dict(tree, finish=False)
    store.set_meta(0, "a", 2)
    store.finish()
    assert store.meta(0) == {"a": 2} and NativeStore.from_dict(tree).finished


def test_a_python_object_that_was_replaced_does_not_prevent_saving():
    store, _, (a, *_) = small()
    store.set_meta(a, "x", {1, 2})
    with pytest.raises(ValueError, match="Python object"):
        store.to_bytes()
    store.set_meta(a, "x", 0)
    assert NativeStore.from_bytes(store.to_bytes()).meta(a)["x"] == 0


def test_saving_drops_what_edits_left_behind():
    store, folder, _ = small()
    before = store.to_bytes()
    for i in range(100):
        add(store, folder, "temp", LEAF, {f"key {i}": f"value {i}", "n": i})
        store.set_meta(folder, "desc", f"text {i}")
    store.remove(folder, "temp")
    store.set_meta(folder, "desc", "folder")
    assert store.to_bytes() == before


def test_a_finished_store_refuses_changes():
    store, folder, _ = small()
    store.finish()
    for change in (lambda: add(store, folder, "d"), lambda: store.set_meta(folder, "x", 1),
                   lambda: store.remove(folder, "a"), lambda: store.set_fields(folder, name="x"), store.finish):
        with pytest.raises(ValueError, match="finished"):
            change()


def test_wrong_calls_are_refused():
    store, folder, (a, *_) = small()
    for search in (lambda: store.find_uid("p", "a"), store.build_search):
        with pytest.raises(ValueError, match=r"finish\(\)"):
            search()
    with pytest.raises(ValueError, match="root"):
        add(store, None, "another root")
    store.remove(folder, "a")
    for wrong in (a, 99):
        for change in (lambda: add(store, wrong, "x"), lambda: store.set_meta(wrong, "x", 1),
                       lambda: store.remove(wrong, "x"), lambda: store.set_fields(wrong, name="x")):
            with pytest.raises(IndexError):
                change()
    with pytest.raises(IndexError):
        add(NativeStore(), 0, "no root yet")


class Unprintable:
    def __str__(self):
        raise RuntimeError("no text")


def test_a_failed_call_changes_nothing():
    store, folder, (a, *_) = small()
    before = as_dict(store)
    for change in (lambda: add(store, folder, "a", LEAF, {"ok": 1, "bad": Unprintable()}),
                   lambda: add(store, folder, "new", LEAF, {"bad": Unprintable()}),
                   lambda: store.set_meta(a, "x", [Unprintable()])):
        with pytest.raises(RuntimeError, match="no text"):
            change()
        assert as_dict(store) == before


def test_python_objects_are_not_mixed_up_after_a_failure():
    store, _, (a, *_) = small()
    with pytest.raises(RuntimeError):
        store.set_meta(a, "bad", Unprintable())
    when = datetime.datetime(2026, 1, 1)
    store.set_meta(a, "when", when)
    assert store.get(a, "when") is when


def test_nan_is_always_the_same_object():
    """Python finds [nan] equal to [nan] only if both hold the same object: CDAWeb has thousands of FILLVAL = [nan]."""
    store, _, (a, *_) = small()
    store.set_meta(a, "x", float("nan"))
    store.set_meta(a, "y", [float("nan"), (float("nan"),), {"k": float("nan")}])
    for form in (store, NativeStore.from_bytes(store.to_bytes())):
        assert form.get(a, "x") is form.meta(a)["x"] is form.lookup(a, "x")[1] is math.nan
        assert form.get(a, "y") == form.meta(a)["y"] == [math.nan, (math.nan,), {"k": math.nan}]


def test_metadata_keys_that_read_the_same_are_one_key():
    store, folder, _ = small()
    row = add(store, folder, "d", LEAF, {1: "a", "1": "b"})
    assert store.get(row, "1") == "b" and store.meta(row) == {"1": "b"}


def test_too_deep_a_value_is_refused():
    store, _, (a, *_) = small()
    endless = []
    endless.append(endless)
    with pytest.raises(ValueError, match="nested"):
        store.set_meta(a, "x", endless)
    value = 1
    for _ in range(64):
        value = [value]
    store.set_meta(a, "x", value)
    assert NativeStore.from_bytes(store.to_bytes()).meta(a)["x"] == value
    with pytest.raises(ValueError, match="nested"):
        store.set_meta(a, "x", [value])


def test_json_has_the_same_limit_for_values():
    value = 1
    for _ in range(64):
        value = [value]
    tree = {"__spz_type__": FOLDER, "x": value}
    assert NativeStore.from_bytes(NativeStore.from_json(json.dumps(tree)).to_bytes()).get(0, "x") == value
    tree["x"] = {"k": value}
    with pytest.raises(ValueError, match="nested"):
        NativeStore.from_json(json.dumps(tree))


def deepest():
    store, row, levels = NativeStore(), None, 0
    with pytest.raises(ValueError, match="too deep"):
        while levels < 100_000:
            row = add(store, row, "k", LEAF)
            levels += 1
    return store, levels


def test_the_depth_of_a_tree_is_limited():
    assert 50 < deepest()[1] < 1000
    tree = {"__spz_type__": FOLDER}
    for _ in range(20_000):
        tree = {"__spz_type__": FOLDER, "k": tree}
    with pytest.raises(ValueError, match="too deep"):
        NativeStore.from_dict(tree)


def test_the_deepest_tree_is_read_with_a_small_stack():
    """macOS gives 512 kB to threads."""
    class Index:
        pass
    done = []

    def read():
        store, _ = deepest()
        store.finish()
        store.build_search()
        store.to_legacy({}, Index)
        again = NativeStore.from_bytes(store.to_bytes())
        done.append(NativeStore.from_dict(json.loads(again.to_json())).to_json() == store.to_json())
    old = threading.stack_size(512 * 1024)
    try:
        thread = threading.Thread(target=read)
        thread.start()
        thread.join()
    finally:
        threading.stack_size(old)
    assert done == [True]


def test_an_empty_store_has_no_json():
    for store in (NativeStore(), NativeStore()):
        with pytest.raises(ValueError, match="empty"):
            store.to_json()


def test_only_finished_stores_can_be_attached():
    inventory = Inventory()
    for store in (small()[0], NativeStore()):
        with pytest.raises(ValueError, match=r"finish\(\)"):
            inventory.attach("p", store)
    assert inventory.children(0) == [] and inventory.seq == Inventory().seq


def test_a_refused_store_leaves_the_tree_in_place():
    inventory, good = Inventory(), small()[0]
    good.finish()
    inventory.attach("p", good)
    before = inventory.children(0), inventory.seq
    with pytest.raises(ValueError):
        inventory.attach("p", small()[0])
    with pytest.raises(ValueError):
        inventory.fill(inventory.children(0)[0], small()[0])
    assert (inventory.children(0), inventory.seq) == before


def test_a_filled_product_is_found_at_its_place():
    """The root of a filling store is no node of its own: it stands for the node it fills."""
    host, folder, _ = small()
    lazy = add(host, folder, "lazy", LEAF)
    host.finish()
    filling = NativeStore()
    add(filling, None, "lazy", LEAF, {"description": "magnetic field"})
    filling.finish()
    inventory = Inventory()
    node = (inventory.attach("p", host) << 32) | lazy
    inventory.fill(node, filling)
    for query in ("lazy", "magnetic"):
        assert [n for n, _ in inventory.search(query)] == [node]
        assert [n for n, _ in inventory.bm25(query)] == [node]


class Node:
    """What speasy's providers build today: one dict for the metadata and the children."""

    def __init__(self, key, kind):
        self.fields, self.content = [key.upper(), kind, key], {}

    def as_dict(self):
        items = self.content.items()
        return {"": tuple(self.fields), "meta": [(k, v) for k, v in items if not isinstance(v, Node)],
                "children": [(k, v.as_dict()) for k, v in items if isinstance(v, Node)]}

    def nodes(self):
        yield self
        for v in self.content.values():
            if isinstance(v, Node):
                yield from v.nodes()


@pytest.mark.parametrize("seed", range(30))
def test_random_edits_match_a_python_tree(seed):
    rng = random.Random(seed)
    root, store = Node("", FOLDER), NativeStore()
    rows = {id(root): add(store, None, "")}
    keep = []  # the removed nodes too: an id must not be used again
    for step in range(400):
        node = rng.choice(list(root.nodes()))
        row, key, action = rows[id(node)], rng.choice("abcdef"), rng.random()
        old = node.content.get(key)
        if action < 0.45:
            kind = rng.choice((FOLDER, LEAF))
            new = Node(key, kind)
            keep.append(new)
            if not isinstance(old, Node):
                node.content.pop(key, None)  # a child replacing metadata goes last
            node.content[key] = new
            rows[id(new)] = add(store, row, key, kind)
        elif action < 0.7:
            if isinstance(old, Node):
                node.content.pop(key)
            node.content[key] = value = rng.choice((step, str(step), [step], None))
            store.set_meta(row, key, value)
        elif action < 0.9:
            assert store.remove(row, key) == (key in node.content)
            node.content.pop(key, None)
        else:
            node.fields[0] = f"name {step}"
            store.set_fields(row, name=node.fields[0])
        if step % 100 == 50:
            store = NativeStore.from_bytes(store.to_bytes(), finish=False)
            rows = {}

            def number(n, r):
                rows[id(n)] = r
                for k, v in n.content.items():
                    if isinstance(v, Node):
                        number(v, store.lookup(r, k)[1])
            number(root, 0)
    for form in every_form(store):
        assert form == root.as_dict()
    assert all(store.name(rows[id(n)]) == n.fields[0] for n in root.nodes())
