# AlphaAPI

AlphaAPI is a Django-shaped, async-native Python web framework with a Rust HTTP
server. It provides URLconfs, middleware, typed request binding, streaming,
OpenAPI generation, and a test client that makes real HTTP requests. Bring your
own database layer.

AlphaAPI is in beta and its public API may evolve.

[Documentation](https://amogus-gggy.github.io/AlphaAPI/) ·
[PyPI](https://pypi.org/project/alphaapi/)

## Install

AlphaAPI requires Python 3.9 or later. Use a virtual environment and install
from PyPI.

```bash
python -m pip install alphaapi
```

See [Getting started](docs/getting-started.md) for Windows PowerShell setup,
wheel availability, and source builds.

## Quick start

Save this as `main.py`:

```python
from alphaapi import Application, JsonResponse, path


async def index(request):
    return JsonResponse({"hello": "world"})


async def read_item(request, item_id: int):
    return JsonResponse({"item_id": item_id, "q": request.GET.get("q")})


app = Application(
    urlpatterns=[
        path("", index, name="index"),
        path("items/<int:item_id>/", read_item, name="item"),
    ],
)
```

```bash
alphaapi runserver main:app --port 8000
```

Open `http://127.0.0.1:8000/items/42/?q=hello` to see the JSON response.

For a project with a settings module, URLconf, and management script, use the
scaffold commands:

```bash
alphaapi startproject mysite
cd mysite
alphaapi startapp blog
python manage.py --port 8000
```

See the [bundled examples](examples/) for both layouts and the
[CLI reference](docs/api/cli.md) for `routes`, `check`, and reload options.

## Python event loop and HTTP transport

AlphaAPI runs async views, lifecycle hooks, and async streams on an application
loop. It uses `asyncio` by default. Set `EVENT_LOOP` or pass `--loop` to choose
another backend. `uvloop` is available on supported Unix platforms with CPython.
`rsloop` requires CPython 3.10 or later on a supported platform, including
Windows. `--loop auto` uses uvloop when available and asyncio otherwise.

```bash
python -m pip install "alphaapi[rsloop]"
alphaapi runserver main:app --loop rsloop
```

The Rust server selects its HTTP transport independently. On Linux, it tries
`io_uring` with one HTTP worker and uses Tokio if ring creation fails. Tokio
also handles multi-worker runs and runs on Windows and macOS. To require
`io_uring` on Linux:

```bash
ALPHAAPI_TRANSPORT=uring alphaapi runserver main:app --workers 1
```

Use `ALPHAAPI_TRANSPORT=tokio` on Linux to require Tokio. See the
[event-loop settings](docs/api/settings.md#python-event-loop) and the
[transport modes](docs/tutorials/deployment.md#http-transport) for details.

## In-process caching

Use the Rust-backed `Cache` for in-process application data. Create one
instance per store and reuse it across requests.

```python
from alphaapi import Cache

cache = Cache(max_entries=1024, default_ttl=60)
stored = cache.set("catalog", b'["books", "music"]', ttl=30)
payload = cache.get("catalog")
```

TTL is in seconds. A missing or expired key returns `None`. Omitting the TTL
uses the instance default, and a cache with no default keeps entries until
deleted. A TTL of zero removes the key immediately. At capacity, `set` reclaims
expired entries and returns `False` if every slot is still occupied. Use
`delete`, `clear`, or `prune` for explicit cleanup. Rust owns the byte values
and uses a hash map for average O(1) key lookup.

## Documentation

- [Build a task API](docs/tutorials/task-api.md) or a [blog](docs/tutorials/blog.md).
- [Bind and validate request parameters](docs/api/binding.md),
  [stream responses and files](docs/api/streaming.md), or publish an
  [OpenAPI schema](docs/api/openapi.md).
- Organize [reusable apps](docs/api/apps.md) and serve
  [static files](docs/api/static-files.md) or [Jinja2 templates](docs/api/templates.md).
- [Configure security](docs/api/security.md),
  [sessions](docs/api/sessions.md), and [observability](docs/api/observability.md).
- [Deploy behind a reverse proxy](docs/tutorials/deployment.md) or browse the
  [API reference](docs/api/index.md).

Build the site locally from the repository root. GitHub Pages is updated when a
GitHub release is published.

```bash
python -m pip install -e ".[docs]"
mkdocs build --strict
```

## Testing and benchmarks

```bash
python -m pip install -e ".[dev]"
python -m pytest -q
```

[CI](.github/workflows/ci.yml) runs on CPython 3.10–3.13 with Tokio and io_uring
on Linux and Tokio on Windows. The backend tests cover `asyncio`, `auto`, and
`rsloop` on both platforms and `uvloop` on Linux. See the
[`Client` reference](docs/api/testing.md) to test an application.

The [benchmarks](benchmarks/) include a FastAPI comparison, a guide to testing
[fresh connections and open descriptors](benchmarks/connections.md), and a
[profile-guided build guide](benchmarks/pgo.md).

```bash
python -m pip install -e ".[bench]"
python benchmarks/bench.py --fastapi
python benchmarks/bench.py --path /async-json --loop asyncio --loop rsloop
```

Install the `rsloop` extra before comparing event loops. Use the same worker
count and HTTP transport across runs to compare backends.

## License

[MIT](LICENSE)
