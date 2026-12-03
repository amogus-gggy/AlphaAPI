# Application

The `Application` object owns your settings, URLconf, middleware, exception
handlers, and lifecycle hooks. It wraps the Rust `AppCore` server.

## Example

```python
from alphaapi import Application, JsonResponse, path

async def index(request):
    return JsonResponse({"ok": True})

app = Application(
    urlpatterns=[path("", index, name="index")],
    title="Demo",
)

if __name__ == "__main__":
    app.run(port=8000)
```

## Python workers

On CPython 3.12 or later, an importable application can run views in isolated
Python workers in the same process. Each worker has its own GIL and asyncio
loop. Set `workers` to control the Rust HTTP runtime and `python_workers` to
control the Python worker count.

```python
# run.py, beside the project package
from project.app import app

if __name__ == "__main__":
    app.run(workers=1, python_workers=2, app_target="project.app:app")
```

See the [deployment guide](../tutorials/deployment.md#python-workers) for
startup hooks, native dependency compatibility, and worker-local state.

## Schema and test client

`app.openapi()` returns an OpenAPI 3.1 document built from your routes and typed
view parameters. Set `ENABLE_OPENAPI = True` to mount the JSON schema and
Swagger UI routes automatically. See [OpenAPI](openapi.md).

`app.test_client()` returns a [Client](testing.md) that runs the real server on
an ephemeral loopback port.

## Reference

::: alphaapi.app.Application
    options:
      members:
        - add_url_patterns
        - reverse
        - openapi
        - test_client
        - on_startup
        - on_shutdown
        - exception_handler
        - stop
        - run
        - runserver

::: alphaapi.app.import_string
