import time

import pytest
from alphaapi import Cache


def test_cache_capacity_and_removal():
    cache = Cache(max_entries=1)
    assert cache.get("missing") is None
    assert cache.set("first", b"")
    assert cache.get("first") == b""
    assert not cache.set("second", b"other")
    assert cache.set("first", b"updated")
    assert cache.get("first") == b"updated"
    assert cache.delete("first")
    assert not cache.delete("first")
    assert cache.set("second", b"other")
    cache.clear()
    assert cache.get("second") is None


def test_cache_ttl_and_expired_capacity():
    cache = Cache(max_entries=2, default_ttl=0.01)
    assert cache.set("default", b"value")
    assert cache.set("override", b"value", ttl=60)
    time.sleep(0.03)
    assert cache.set("new", b"value", ttl=60)
    assert cache.get("default") is None
    assert cache.get("override") == b"value"
    assert cache.set("new", b"value", ttl=0)
    assert cache.get("new") is None
    assert cache.set("prune", b"value")
    time.sleep(0.03)
    assert cache.prune() == 1
    with pytest.raises(ValueError, match="ttl"):
        cache.set("bad", b"value", ttl=float("nan"))
