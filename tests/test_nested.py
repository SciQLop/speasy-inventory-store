"""An inventory attached inside another one: its tree shows there in place, follows its changes, and one search covers
both. A reader of the outer one, C or Python, sees a single inventory."""
import ctypes as C
import gc
import random
import threading

import pytest

from speasy_inventory_store import Inventory, NativeStore
from test_added import DATA, INSERTED, REMOVED, Changes, Mirror, add, find, paths, product, remove
from test_capi_db import CURRENT, NOTIFY, OK, U64, connect, text
from test_inventory import ROOT, loaded_dataset, loaded_server, server_segment, walk_inventory


@pytest.fixture
def inner():
    i = Inventory()
    i.attach("hapi", server_segment())
    return i


@pytest.fixture
def outer(inner):
    o = Inventory()
    o.attach("speasy", inner)
    return o


def named(name):
    """A product shown as `name`, whatever its key."""
    s = NativeStore()
    s.add(None, "", name, "ParameterIndex", "virtual", name, {"name": name})
    s.finish()
    return s


def under(prefix, inv):
    return [prefix] + [f"{prefix}//{p}" for p in paths(inv)]


def test_shows_under_its_key_with_the_same_ids(outer, inner):
    assert paths(outer) == under("speasy", inner)
    assert find(outer, "speasy//hapi") == find(inner, "hapi")


def test_parents_and_rows_are_consistent(outer, inner):
    inner.fill(inner.children(find(inner, "hapi"))[0], loaded_server()[0])
    add(outer, "speasy//hapi//mine")
    for _, node in walk_inventory(outer):
        parent = outer.parent(node)
        assert outer.children(parent)[outer.row_in_parent(node)] == node


def test_follows_changes_made_later(outer, inner):
    server = inner.children(find(inner, "hapi"))[0]
    inner.fill(server, loaded_server()[0])
    add(inner, "virtual//vp")
    assert paths(outer) == under("speasy", inner)
    inner.detach("hapi")
    assert paths(outer) == under("speasy", inner) == ["speasy", "speasy//virtual", "speasy//virtual//vp"]


def test_changes_are_logged_as_its_own(outer, inner):
    changes = Changes(outer)
    folder = find(outer, "speasy")
    server = inner.children(find(inner, "hapi"))[0]
    inner.attach("amda", server_segment())
    assert changes() == [(INSERTED, folder, 1, 1)]
    inner.fill(server, loaded_server()[0])
    assert changes() == [(INSERTED, server, 0, len(inner.children(server))), (DATA, server, 0, 0)]
    inner.detach("hapi")
    assert changes() == [(REMOVED, folder, 0, 1)]
    changes.close()


def test_one_search_scores_both_as_one_inventory(inner):
    """Scores depend on the whole corpus: a few products of our own rank as if they were in the big one."""
    names = [f"magnetic field {i}" for i in range(200)] + ["density of ions"] * 3
    mine = {"magnetic pressure": "a", "my density": "b"}
    big, outer, single = Inventory(), Inventory(), Inventory()
    for i, name in enumerate(names):
        add(big, f"cda//p{i}", named(name))
        add(single, f"cda//p{i}", named(name))
    outer.attach("speasy", big)
    for name, key in mine.items():
        add(outer, f"mine//{key}", named(name))
        add(single, f"mine//{key}", named(name))
    for query in ("magnetic", "density", "my pressure field"):
        expected = sorted((single.display(n), pytest.approx(s)) for n, s in single.bm25(query))
        assert sorted((outer.display(n), s) for n, s in outer.bm25(query)) == expected
        assert (sorted((outer.display(n), s) for n, s in outer.search(query))
                == sorted((single.display(n), s) for n, s in single.search(query)))


def test_products_added_inside_it_survive_its_refresh(outer, inner):
    add(outer, "speasy//hapi//mine")
    inner.attach("hapi", server_segment())
    assert "speasy//hapi//mine" in paths(outer)
    inner.detach("hapi")
    assert paths(outer) == ["speasy", "speasy//hapi", "speasy//hapi//mine"]
    inner.attach("hapi", server_segment())
    assert paths(outer).count("speasy//hapi") == 1 and "speasy//hapi//mine" in paths(outer)
    assert remove(outer, "speasy//hapi//mine")
    assert paths(outer) == under("speasy", inner)


def test_its_own_node_hides_an_added_one_at_the_same_path(outer, inner):
    add(outer, "speasy//vp")
    add(inner, "vp")
    assert paths(outer).count("speasy//vp") == 1
    assert find(outer, "speasy//vp") == find(inner, "vp")
    remove(inner, "vp")
    assert paths(outer).count("speasy//vp") == 1


def test_detaching_it(outer, inner):
    add(outer, "speasy//mine")
    assert outer.detach("speasy")
    assert paths(outer) == ["speasy", "speasy//mine"]
    add(inner, "later")
    assert paths(outer) == ["speasy", "speasy//mine"]


def test_attaching_again_replaces_it_in_place(outer, inner):
    outer.attach("other", server_segment())
    second = Inventory()
    add(second, "x")
    outer.attach("speasy", second)
    assert [k for k, _ in outer.top()] == ["speasy", "other"]
    assert find(outer, "speasy//x") is not None and find(outer, "speasy//hapi") is None
    outer.attach("speasy", inner)
    assert find(outer, "speasy//hapi") is not None


def test_an_inventory_cannot_contain_itself(outer, inner):
    for host, content in ((outer, outer), (inner, outer)):
        with pytest.raises(ValueError, match="itself"):
            host.attach("loop", content)


def test_the_same_inventory_shows_once(outer, inner):
    with pytest.raises(ValueError, match="already"):
        outer.attach("again", inner)


def test_a_node_of_the_inner_one_is_filled_there(outer, inner):
    server = inner.children(find(inner, "hapi"))[0]
    with pytest.raises(ValueError):
        outer.fill(server, loaded_server()[0])


def test_two_levels(outer, inner):
    top = Inventory()
    top.attach("all", outer)
    add(inner, "deep")
    assert paths(top) == under("all", outer)
    assert find(top, "all//speasy//deep") == find(inner, "deep")


@pytest.mark.parametrize("writes", [1, 5000], ids=["a few", "more than the change log keeps"])
def test_a_notified_reader_that_writes_to_the_inner_one_is_not_missed(outer, inner, writes):
    api, conn = connect(outer)
    written = []

    @NOTIFY
    def write_once(_):
        if not written:
            written.append(1)
            for i in range(writes):
                add(inner, f"from the callback//{i % 7}")

    token = U64()
    assert api.subscribe(conn, write_once, None, C.byref(token)) == OK
    add(inner, "first")
    assert paths(outer) == under("speasy", inner)
    assert find(outer, "speasy//from the callback//0") is not None
    api.disconnect(conn)


def test_lives_as_long_as_the_outer_one():
    outer, inner = Inventory(), Inventory()
    add(inner, "x")
    outer.attach("speasy", inner)
    del inner
    gc.collect()
    assert paths(outer) == ["speasy", "speasy//x"]


def test_the_inner_one_outlives_the_outer_one(inner):
    outer = Inventory()
    outer.attach("speasy", inner)
    del outer
    gc.collect()
    add(inner, "x")
    assert "x" in paths(inner)


def test_c_readers_see_one_inventory(outer, inner):
    api, conn = connect(outer)
    server = inner.children(find(inner, "hapi"))[0]
    inner.fill(server, loaded_server()[0])
    assert text(api, conn, CURRENT, server, 0) == (OK, inner.key(server))
    assert text(api, conn, CURRENT, find(outer, "speasy"), 0) == (OK, "speasy")
    api.disconnect(conn)


def test_writers_on_both_at_once(outer, inner):
    def write(inv, prefix):
        for i in range(300):
            add(inv, f"{prefix}{i % 5}")

    threads = [threading.Thread(target=write, args=a) for a in ((inner, "a//p"), (inner, "b//p"), (outer, "c//p"),
                                                               (outer, "speasy//a//mine"))]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)
    assert not any(t.is_alive() for t in threads)
    assert set(under("speasy", inner)) <= set(paths(outer))
    assert len(paths(outer)) == len(set(paths(outer)))


@pytest.mark.parametrize("seed", range(30))
def test_a_view_replaying_any_sequence_stays_right(seed):
    rng = random.Random(seed)
    inner, outer, live = Inventory(), Inventory(), {}
    outer.attach("speasy", inner)
    mirror = Mirror(outer)
    names = ["hapi", "srv", "ds", "Bx", "a", "b"]

    def random_path(inv):
        path = [rng.choice(names) for _ in range(rng.randint(1, 4))]
        return tuple(["speasy"] * (inv is outer and rng.random() < 0.8) + path)

    def do_add(inv):
        path = random_path(inv)
        try:
            inv.add(list(path), product(path[-1]))
            live[inv, path] = True
        except ValueError:
            pass

    def do_remove(inv):
        mine = [path for i, path in live if i is inv]
        path = rng.choice([*mine, random_path(inv)])
        assert inv.remove(list(path)) == (live.pop((inv, path), None) is not None)

    def do_fill():
        lazy = [n for p, n in walk_inventory(inner) if p[-1] in ("srv", "ds")]
        if lazy:
            node = rng.choice(lazy)
            try:
                inner.fill(node, loaded_server()[0] if inner.key(node) == "srv" else loaded_dataset())
            except ValueError:
                pass

    actions = ([lambda: do_add(inner), lambda: do_add(outer)] * 3 + [lambda: do_remove(inner), lambda: do_remove(outer)]
               * 2 + [do_fill] * 2 + [lambda: inner.attach("hapi", server_segment()), lambda: inner.detach("hapi")])
    for _ in range(150):
        if rng.random() < 0.05:
            outer.detach("speasy")
            outer.attach("speasy", inner)
        for _ in range(rng.choice([1, 1, 3])):
            rng.choice(actions)()
        mirror.follow()
        nodes = list(walk_inventory(outer))
        assert len({p for p, _ in nodes}) == len(nodes) == len({n for _, n in nodes})
        for path, node in nodes:
            parent = outer.parent(node)
            assert outer.children(parent)[outer.row_in_parent(node)] == node
            assert outer.find_child(parent, path[-1]) == node
        shown = {p for p, _ in nodes}
        assert shown >= {("speasy", *p) for p, _ in walk_inventory(inner)}
        assert all(path in shown for inv, path in live if inv is outer)

    inner.detach("hapi")
    outer.detach("speasy")
    for inv, path in list(live):
        assert inv.remove(list(path))
    assert paths(outer) == paths(inner) == []
    mirror.follow()
    mirror.api.disconnect(mirror.conn)
