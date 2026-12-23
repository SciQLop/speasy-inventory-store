"""Products added one by one at a path (virtual products, scenes, plugin nodes), next to the providers' trees. Each
add or remove must be one small logged change: a view following the log keeps its expansion and selection."""
import ctypes as C
import os
import random
import time

import pytest

from speasy_inventory_store import Inventory, NativeStore
from test_capi_db import CHANGE, OK, U64, connect
from test_inventory import ROOT, _rss_mb, loaded_dataset, loaded_server, server_segment, walk_inventory

INSERTED, REMOVED, DATA = 1, 2, 3


def product(name="vp", kind="ParameterIndex", **meta):
    s = NativeStore()
    s.add(None, "", name, kind, "virtual", name, meta)
    s.finish()
    return s


def paths(inv):
    return ["//".join(p) for p, _ in walk_inventory(inv)]


def find(inv, path):
    node = ROOT
    for key in path.split("//"):
        node = inv.find_child(node, key)
        if node is None:
            return None
    return node


def add(inv, path, store=None):
    return inv.add(path.split("//"), store or product(path.split("//")[-1]))


def remove(inv, path):
    return inv.remove(path.split("//"))


class Changes:
    """The logged changes since the last call, as a C consumer reads them."""

    def __init__(self, inv):
        self.api, self.conn = connect(inv)
        self.seq = inv.seq

    def __call__(self):
        out = []
        sink = CHANGE(lambda ctx, c: out.append((c.contents.version, c.contents.kind, c.contents.host,
                                                 c.contents.position, c.contents.count)))
        assert self.api.changes(self.conn, self.seq, sink, None) == OK
        self.seq = out[-1][0] if out else self.seq
        return [c[1:] for c in out]

    def close(self):
        self.api.disconnect(self.conn)


@pytest.fixture
def inv():
    i = Inventory()
    i.attach("hapi", server_segment())
    return i


@pytest.fixture
def changes(inv):
    c = Changes(inv)
    yield c
    c.close()


def test_add_puts_a_product_at_its_path_and_creates_the_folders(inv):
    node = add(inv, "My products//mag//b")
    assert paths(inv) == ["hapi", "hapi//srv", "hapi//other", "My products", "My products//mag",
                          "My products//mag//b"]
    assert find(inv, "My products//mag//b") == node
    folder = find(inv, "My products//mag")
    assert inv.parent(node) == folder and inv.row_in_parent(node) == 0
    assert inv.parent(find(inv, "My products")) == ROOT


def test_a_second_product_in_a_folder_is_one_inserted_row(inv, changes):
    add(inv, "vps//a")
    changes()
    add(inv, "vps//b")
    assert changes() == [(INSERTED, find(inv, "vps"), 1, 1)]


def test_adding_under_a_provider_goes_after_its_own_children(inv, changes):
    node = add(inv, "hapi//mine")
    hapi = find(inv, "hapi")
    assert [inv.key(c) for c in inv.children(hapi)] == ["srv", "other", "mine"]
    assert inv.row_in_parent(node) == 2 and inv.parent(node) == hapi
    assert changes() == [(INSERTED, hapi, 2, 1)]


def test_a_product_may_be_a_tree(inv):
    s = NativeStore()
    s.add(None, "", "scene", "SpeasyIndex", "sciqlop", "scene")
    s.add(0, "x", "x", "ParameterIndex", "sciqlop", "scene/x")
    s.finish()
    scene = add(inv, "Scenes//scene", s)
    x = find(inv, "Scenes//scene//x")
    assert inv.parent(x) == scene and inv.row_in_parent(x) == 0 and inv.children(scene) == [x]


def test_adding_again_replaces_in_place(inv, changes):
    for name in "abc":
        add(inv, f"vps//{name}")
    changes()
    new = add(inv, "vps//b", product("b", units="nT"))
    vps = find(inv, "vps")
    assert [inv.key(c) for c in inv.children(vps)] == ["a", "b", "c"]
    assert find(inv, "vps//b") == new
    assert changes() == [(REMOVED, vps, 1, 1), (INSERTED, vps, 1, 1)]


def test_remove_takes_only_that_product(inv, changes):
    add(inv, "vps//a")
    add(inv, "vps//b")
    changes()
    assert remove(inv, "vps//a")
    assert changes() == [(REMOVED, find(inv, "vps"), 0, 1)]
    assert find(inv, "vps//a") is None and find(inv, "vps//b") is not None
    assert not remove(inv, "vps//a")
    assert changes() == []


def test_the_last_product_takes_its_folders_with_it(inv):
    before = paths(inv)
    add(inv, "vps//mag//a")
    assert remove(inv, "vps//mag//a")
    assert paths(inv) == before


def test_a_folder_added_on_purpose_stays_when_empty(inv):
    add(inv, "vps", product("vps", kind="SpeasyIndex", description="Mine"))
    add(inv, "vps//a")
    remove(inv, "vps//a")
    assert find(inv, "vps") is not None


@pytest.mark.parametrize("folder_first", [True, False])
def test_a_folder_and_its_product_are_independent(inv, folder_first):
    order = ["vps", "vps//a"] if folder_first else ["vps//a", "vps"]
    for p in order:
        add(inv, p)
    assert paths(inv)[-2:] == ["vps", "vps//a"]
    remove(inv, "vps")
    assert find(inv, "vps//a") is not None  # still registered: it lives until it's removed itself
    remove(inv, "vps//a")
    assert find(inv, "vps") is None


def test_a_providers_own_node_cant_be_replaced_or_removed(inv, changes):
    for path in ("hapi", "hapi//srv"):
        with pytest.raises(ValueError, match="provider"):
            add(inv, path)
        assert not remove(inv, path)
    assert changes() == []


def test_bad_arguments(inv):
    for path in ([], [""], ["a", "", "b"]):
        with pytest.raises(ValueError, match="path"):
            inv.add(path, product())
    with pytest.raises(ValueError, match="empty"):
        inv.add(["a"], NativeStore())
    s = product()
    inv.add(["a"], s)
    with pytest.raises(ValueError, match="already"):
        inv.add(["b"], s)


def test_added_products_survive_a_provider_refresh(inv):
    node = add(inv, "hapi//mine")
    deep = add(inv, "hapi//srv//mag//b")
    inv.attach("hapi", server_segment())
    assert find(inv, "hapi//mine") == node and find(inv, "hapi//srv//mag//b") == deep
    assert inv.row_in_parent(node) == 2


def test_a_product_added_before_its_provider_starts_joins_it(inv):
    node = add(inv, "amda//mine")
    inv.attach("amda", server_segment())
    assert [k for k, _ in inv.top()] == ["hapi", "amda"]
    assert [inv.key(c) for c in inv.children(find(inv, "amda"))] == ["srv", "other", "mine"]
    assert find(inv, "amda//mine") == node


def test_detaching_a_provider_keeps_what_was_added_in_it(inv):
    add(inv, "hapi//mine")
    inv.detach("hapi")
    assert paths(inv) == ["hapi", "hapi//mine"]
    assert not inv.detach("hapi")  # what is left isn't a provider
    remove(inv, "hapi//mine")
    assert paths(inv) == []


def test_a_provider_node_hides_an_added_one_and_gives_the_place_back(inv):
    mine = add(inv, "amda//srv")
    inv.attach("amda", server_segment())
    assert find(inv, "amda//srv") != mine
    assert len([p for p in paths(inv) if p == "amda//srv"]) == 1
    inv.detach("amda")
    assert find(inv, "amda//srv") == mine


def test_a_hidden_product_can_be_removed(inv):
    add(inv, "amda//srv")
    inv.attach("amda", server_segment())
    assert remove(inv, "amda//srv")
    inv.detach("amda")
    assert find(inv, "amda") is None


def test_a_lazy_node_still_fills_when_a_product_was_added_in_it(inv):
    mine = add(inv, "hapi//srv//mine")
    hidden = add(inv, "hapi//srv//ds//Bx")
    under = add(inv, "hapi//srv//ds//own")
    srv = find(inv, "hapi//srv")
    inv.fill(srv, loaded_server()[0])
    assert [inv.key(c) for c in inv.children(srv)] == ["ds", "ds2", "mine"]
    assert inv.parent(mine) == srv and inv.row_in_parent(mine) == 2
    ds = find(inv, "hapi//srv//ds")
    assert inv.parent(under) == ds
    inv.fill(ds, loaded_dataset())
    assert [inv.key(c) for c in inv.children(ds)] == ["Bx", "own"]
    assert find(inv, "hapi//srv//ds//Bx") != hidden


def test_an_added_node_can_be_lazy_too(inv):
    node = add(inv, "mine//srv", product("srv", kind="HapiServerIndex"))
    inv.fill(node, loaded_server()[0])
    assert [inv.key(c) for c in inv.children(node)] == ["ds", "ds2"]
    assert all(inv.parent(c) == node for c in inv.children(node))
    remove(inv, "mine//srv")
    assert find(inv, "mine") is None


def test_a_created_folder_is_not_a_lazy_node(inv):
    add(inv, "vps//a")
    with pytest.raises(ValueError, match="has children"):
        inv.fill(find(inv, "vps"), loaded_server()[0])


@pytest.mark.parametrize("kind", ["ParameterIndex", "VirtualProduct"])
def test_search_finds_added_products_with_their_place(inv, kind):
    add(inv, "Mine", product("Mine", kind="SpeasyIndex", description="cassini things"))
    node = add(inv, "Mine//plasma//beta", product("beta", kind=kind, units="nT"))
    for query in ("beta", "Mine plasma", "cassini"):
        assert node in dict(inv.search(query)), query
    assert node in dict(inv.bm25("plasma beta"))
    remove(inv, "Mine//plasma//beta")
    assert inv.search("beta") == []


def test_text_follows_the_lazy_node_it_was_added_in(inv):
    mine = add(inv, "hapi//srv//mine")
    inv.fill(find(inv, "hapi//srv"), loaded_server()[0])
    assert mine in dict(inv.search("A server"))


@pytest.mark.skipif(not os.path.exists("/proc/self/statm"), reason="reads Linux's resident memory")
def test_thousands_of_adds_stay_quick_and_small(inv):
    before, start = _rss_mb(), time.perf_counter()
    for i in range(4000):
        add(inv, f"vps//p{i}")
    assert time.perf_counter() - start < 5
    assert _rss_mb() - before < 60


class Mirror:
    """A view following the log: it applies each change to its own rows, then compares with that version."""

    def __init__(self, inv):
        self.api, self.conn = connect(inv)
        self.rows, self.seq = {}, inv.seq
        self.api.pin(self.conn, self.seq)
        self.read(self.seq, ROOT, self.rows)

    def children(self, version, node):
        n = C.c_uint32()
        self.api.children(self.conn, version, node, None, 0, C.byref(n))
        buffer = (U64 * max(n.value, 1))()
        assert self.api.children(self.conn, version, node, buffer, n.value, C.byref(n)) == OK
        return list(buffer[:n.value])

    def read(self, version, node, rows):
        rows[node] = self.children(version, node)
        for c in rows[node]:
            self.read(version, c, rows)

    def forget(self, node):
        for c in self.rows.pop(node):
            self.forget(c)

    def follow(self):
        def apply(ctx, change):
            c = change.contents
            assert self.api.pin(self.conn, c.version) == OK
            now = self.children(c.version, c.host)
            rows = self.rows[c.host]  # a KeyError here: a change under a node the view never saw
            span = slice(c.position, c.position + c.count)
            if c.kind == REMOVED:
                assert len(rows[span]) == c.count
                for n in rows[span]:
                    self.forget(n)
                del rows[span]
            elif c.kind == INSERTED:
                rows[c.position:c.position] = now[span]
                for n in now[span]:
                    self.read(c.version, n, self.rows)
            expected = {}
            self.read(c.version, ROOT, expected)
            if self.rows != expected:
                failures.append((c.kind, c.host, c.position, c.count))
            self.api.unpin(self.conn, self.seq)
            self.seq = c.version
            steps.append(c.version)

        failures, steps, target = [], [], self.current()
        assert self.api.changes(self.conn, self.seq, CHANGE(apply), None) == OK
        assert failures == [] and self.seq == target  # an exception in the callback stops the versions from advancing

    def current(self):
        v = U64()
        self.api.current_version(self.conn, C.byref(v))
        return v.value


@pytest.mark.parametrize("seed", range(20))
def test_a_view_replaying_any_sequence_stays_right(seed):
    rng = random.Random(seed)
    inv, live = Inventory(), {}
    mirror = Mirror(inv)
    names = ["hapi", "srv", "ds", "Bx", "a", "b"]

    def random_path():
        return tuple(rng.choice(names) for _ in range(rng.randint(1, 4)))

    def do_add():
        path = random_path()
        try:
            live[path] = inv.add(list(path), product(path[-1]))
        except ValueError:
            pass

    def do_remove():
        path = rng.choice([*live, random_path()])
        assert inv.remove(list(path)) == (live.pop(path, None) is not None)

    def do_fill():
        lazy = [n for p, n in walk_inventory(inv) if p[-1] in ("srv", "ds")]
        if lazy:
            node = rng.choice(lazy)
            try:
                inv.fill(node, loaded_server()[0] if inv.key(node) == "srv" else loaded_dataset())
            except ValueError:
                pass

    actions = [do_add] * 5 + [do_remove] * 3 + [do_fill] * 2 + [
        lambda: inv.attach("hapi", server_segment()), lambda: inv.detach("hapi")]
    for _ in range(150):
        rng.choice(actions)()
        mirror.follow()
        nodes = list(walk_inventory(inv))
        assert len({p for p, _ in nodes}) == len(nodes) == len({n for _, n in nodes})
        for path, node in nodes:
            parent = inv.parent(node)
            assert inv.children(parent)[inv.row_in_parent(node)] == node
            assert inv.find_child(parent, path[-1]) == node
        assert all(path in dict(nodes) for path in live)  # shown, or hidden by a provider's node at that path

    inv.detach("hapi")
    for path in list(live):
        assert inv.remove(list(path))
    assert paths(inv) == []
    mirror.follow()
    mirror.api.disconnect(mirror.conn)


def test_a_product_without_uid_has_no_speasy_id():
    inv = Inventory()
    s = NativeStore()
    s.add(None, "", "", "VirtualProduct", "mine", "", {"units": "nT"})
    s.finish()
    inv.add(["vp"], s)
    assert [inv.bm25(word) for word in ("speasy", "stable", "uid")] == [[], [], []]
    assert inv.bm25("mine") and inv.bm25("units")
