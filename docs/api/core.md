# Low-level core

These types are implemented in Rust and exposed through `alphaapi._core`. Most
applications use the higher-level classes such as `HttpRequest`,
`HttpResponse`, and `Application`, but the low-level types are available when
you need direct control.

```python
from alphaapi._core import Response, dumps

response = Response(
    b'{"ok":true}',
    status_code=200,
    headers=[("content-type", "application/json")],
    media_type="application/json",
)

# Serialize a value with the Rust JSON encoder.
payload = dumps({"ok": True})
```

## Response headers

`Response.headers` accepts a mapping or an iterable of `(name, value)` pairs.
Use the header methods to preserve repeated fields:

```python
response.add_header("set-cookie", "a=1")
response.add_header("set-cookie", "b=2")
response.get_all_headers("set-cookie")  # ["a=1", "b=2"]
```

## Cache

`alphaapi.Cache` stores string keys and byte values in a Rust hash map with
average O(1) key lookup. Reuse a cache instance across requests. Each instance
starts empty and its contents last only as long as the instance.

```python
from alphaapi import Cache

catalog = Cache(max_entries=1024, default_ttl=60)
catalog.set("featured", b'["books", "music"]', ttl=30)
payload = catalog.get("featured")
```

| Method | Behavior |
| --- | --- |
| `get(key)` | Return the stored bytes, or `None` if the key is missing or expired. |
| `set(key, value, *, ttl=None)` | Store or replace a value. TTL is in seconds. `None` uses the instance default, and `0` removes the key. At capacity, the cache reclaims expired entries and returns `False` if it still cannot insert the key. |
| `delete(key)` | Remove the key and return whether it had a live value. |
| `prune()` | Remove expired entries and return the number removed. |
| `clear()` | Remove all entries. |

The default capacity is 1,024 entries. With no default TTL, values remain
until explicitly removed. Each [Python worker](../tutorials/deployment.md#python-workers)
gets its own cache instances.

## Reference

::: alphaapi._core.Request

::: alphaapi._core.Response
    options:
      members:
        - header_items
        - add_header
        - set_header
        - remove_header
        - get_all_headers
        - clear_headers

::: alphaapi._core.dumps

::: alphaapi._core.AppCore
