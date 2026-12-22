"""Saving and loading the real trees: the store's bytes against speasy's pickled tree (what it does today)."""
import os
import pickle
import statistics
import sys
import time

from speasy.core.inventory.indexes import SpeasyIndex

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "tests"))
from speasy_inventory_store import NativeStore  # noqa: E402

LIVE = os.path.join(os.path.dirname(__file__), "..", "data", "live_trees.pkl")
SPZ = ("__spz_name__", "__spz_type__", "__spz_provider__", "__spz_uid__")


def build(root):
    store = NativeStore()

    def walk(parent, key, node):
        content = vars(node)
        me = store.add(parent, key, node.spz_name(), node.spz_type(), node.spz_provider(), node.spz_uid(),
                       {k: v for k, v in content.items() if k not in SPZ and not isinstance(v, SpeasyIndex)})
        for k, v in content.items():
            if isinstance(v, SpeasyIndex):
                walk(me, k, v)
    walk(None, "", root)
    store.finish()
    return store


def ms(f, n=7):
    times = []
    for _ in range(n):
        t = time.perf_counter()
        f()
        times.append((time.perf_counter() - t) * 1e3)
    return statistics.median(times)


def same(a, b):
    return len(a) == len(b) and all(
        (a.key(i), a.name(i), a.kind(i), a.provider(i), a.uid(i), a.parent_of(i), a.children(i), repr(a.meta(i)))
        == (b.key(i), b.name(i), b.kind(i), b.provider(i), b.uid(i), b.parent_of(i), b.children(i), repr(b.meta(i)))
        for i in range(len(a)))


if __name__ == "__main__":
    with open(LIVE, "rb") as f:
        trees = pickle.load(f)
    trees = trees if isinstance(trees, dict) else vars(trees)
    print(f"{'provider':14}{'nodes':>8}{'pickle MB':>11}{'store MB':>10}{'unpickle':>10}{'build':>8}{'save':>7}{'load':>7}  same")
    total = [0.0] * 7
    for name, tree in trees.items():
        if not isinstance(tree, SpeasyIndex):
            continue
        store, old = build(tree), pickle.dumps(tree)
        try:
            data = store.to_bytes()
        except ValueError as e:
            print(f"{name:14}{len(store):8}  {e}")
            continue
        row = [len(store), len(old) / 1e6, len(data) / 1e6, ms(lambda: pickle.loads(old), 5), ms(lambda: build(tree), 3),
               ms(store.to_bytes), ms(lambda: NativeStore.from_bytes(data))]
        total = [a + b for a, b in zip(total, row)]
        print("{:14}{:8}{:11.1f}{:10.1f}{:10.0f}{:8.0f}{:7.1f}{:7.1f}  {}".format(
            name, *row, same(store, NativeStore.from_bytes(data))))
    print("{:14}{:8.0f}{:11.1f}{:10.1f}{:10.0f}{:8.0f}{:7.1f}{:7.1f}  (times in ms)".format("total", *total))
