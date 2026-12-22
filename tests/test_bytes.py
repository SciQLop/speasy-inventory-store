"""NativeStore.to_bytes / from_bytes: what a process saves, the next one reads back identical, or refuses."""
import datetime
import math
import random
import struct

import pytest
import fixtures
from speasy_inventory_store import Inventory, NativeStore

META = {"text": "é", "empty": "", "int": -3, "big": 2 ** 62, "float": 0.1, "nan": math.nan, "inf": -math.inf,
        "yes": True, "no": False, "none": None, "list": [1, "a", [2.5, None]], "tuple": (1, ("b",)),
        "dict": {"k": [True, {"n": ()}]}}


def build(meta=None):
    store = NativeStore()
    root = store.add(None, "", "root", "SpeasyIndex", "p", "root")
    folder = store.add(root, "f", "Folder", "SpeasyIndex", "p", "f", {"desc": "a folder"})
    store.add(folder, "a", "A", "ParameterIndex", "p", "uid_a", META if meta is None else meta)
    store.add(root, "b", "B", "DatasetIndex", "p", "uid_b", {"desc": "a folder"})
    store.finish()
    return store


def content(store):
    return [(store.key(i), store.name(i), store.kind(i), store.provider(i), store.uid(i), store.parent_of(i),
             store.children(i), repr(store.meta(i))) for i in range(len(store))]


def test_round_trip_keeps_every_value_and_its_type():
    store = build()
    again = NativeStore.from_bytes(store.to_bytes())
    assert content(again) == content(store)
    assert again.to_bytes() == store.to_bytes()


def test_the_real_inventory_round_trips():
    store = NativeStore.from_json(fixtures.inventory_text())
    again = NativeStore.from_bytes(store.to_bytes())
    assert again.to_json() == store.to_json()
    assert all(again.children(i) == store.children(i) for i in range(len(store)))


def test_the_indexes_work_after_loading():
    again = NativeStore.from_bytes(build().to_bytes())
    assert again.find_uid("p", "uid_a") == again.find_path("f/a") == 2
    assert again.lookup(1, "a") == (True, 2)
    assert again.filter(kind="DatasetIndex") == [3]
    assert again.build_search() > 0


def test_a_loaded_store_can_be_mounted():
    inventory = Inventory()
    inventory.attach("p", NativeStore.from_bytes(build().to_bytes()))
    assert [inventory.key(n) for n in inventory.children(inventory.children(0)[0])] == ["f", "b"]


@pytest.mark.parametrize("value", [datetime.datetime(2026, 1, 1), 2 ** 80, [{"x": {1, 2}}]])
def test_python_objects_cannot_be_saved(value):
    with pytest.raises(ValueError, match="Python object"):
        build({"x": value}).to_bytes()


def test_an_unfinished_store_cannot_be_saved():
    store = NativeStore()
    store.add(None, "", "root", "SpeasyIndex", "p", "root")
    with pytest.raises(ValueError, match="finish"):
        store.to_bytes()


def test_too_deep_a_value_cannot_be_saved():
    value = []
    for _ in range(500):
        value = [value]
    with pytest.raises(ValueError, match="nested"):
        build({"x": value}).to_bytes()


def test_another_format_or_version_is_refused():
    data = build().to_bytes()
    with pytest.raises(ValueError, match="not a saved"):
        NativeStore.from_bytes(b"something else, long enough for a header")
    version, = struct.unpack_from("<I", data, 8)
    with pytest.raises(ValueError, match="version"):
        NativeStore.from_bytes(data[:8] + struct.pack("<I", version + 1) + data[12:])


def test_truncated_data_is_refused():
    data = build().to_bytes()
    for size in range(len(data)):
        with pytest.raises(ValueError):
            NativeStore.from_bytes(data[:size])
    with pytest.raises(ValueError):
        NativeStore.from_bytes(data + b"\0")


def test_damaged_data_never_crashes():
    """Every byte changed, one at a time then several: an error, or a store that can be read in full."""
    data = build().to_bytes()
    rng = random.Random(0)
    damaged = [data[:i] + bytes([b]) + data[i + 1:] for i in range(len(data)) for b in (0, 1, 0x7F, 0xFF, data[i] ^ 1)]
    for _ in range(5000):
        copy = bytearray(data)
        for _ in range(rng.randint(2, 8)):
            copy[rng.randrange(12, len(copy))] = rng.randrange(256)
        damaged.append(bytes(copy))
    read = 0
    for candidate in damaged:
        try:
            store = NativeStore.from_bytes(candidate)
        except ValueError:
            continue
        content(store)
        store.to_json()
        store.build_search()
        read += 1
    assert 0 < read < len(damaged)
