# Command line

The `alphaapi` command scaffolds projects, runs the server, and inspects an
application.

## Scaffold

```bash
alphaapi startproject mysite
alphaapi startapp blog
```

Both accept an optional destination directory:

```bash
alphaapi startproject mysite /tmp/mysite
alphaapi startapp blog /tmp/mysite
```

`startproject` creates `manage.py` and a project package with `app.py`,
`settings.py`, `urls.py`, and `views.py`. `startapp` creates `apps.py`,
`urls.py`, `views.py`, and `__init__.py`.

From a generated project, use `python manage.py runserver`,
`python manage.py check`, `python manage.py routes`, or
`python manage.py startapp blog`.

## Run the server

```bash
alphaapi runserver project.app:app
alphaapi runserver project.app:app --host 0.0.0.0 --port 8000
alphaapi runserver project.app:app --workers 4
alphaapi runserver project.app:app --workers 1 --python-workers 2
alphaapi runserver project.app:app --loop rsloop
alphaapi runserver project.app:app --reload
alphaapi runserver project.app:app --settings project.settings
```

By default the server uses `MAX_BODY_SIZE`, `ACCESS_LOG`,
`ACCESS_LOG_FORMAT`, and `EVENT_LOOP` from the application settings. Their
corresponding CLI options override them for one run.

| Option | Meaning |
| --- | --- |
| `--host` | Bind address (default `127.0.0.1`) |
| `--port` | Port (default `8000`) |
| `--workers` | HTTP worker count. Defaults to half the available logical CPUs, rounded up, with a minimum of one. io_uring requires one worker. |
| `--python-workers` | Number of same-process Python workers with separate GILs. Defaults to zero. Requires CPython 3.12+ when enabled. |
| `--loop` | Python event-loop backend (`asyncio`, `rsloop`, `uvloop`, or `auto`). See [`EVENT_LOOP`](settings.md#python-event-loop). |
| `--max-body-size` | Maximum request body size in bytes |
| `--access-log` / `--no-access-log` | Enable or disable request access logging |
| `--access-log-format` | Choose `text`, `uvicorn`, or `json` |
| `--reload` | Restart when `.py` or `.toml` files change |
| `--settings` | Settings module, e.g. `project.settings` |

`run` is accepted as an alias for `runserver`.

On Linux, select the Rust HTTP transport with [`ALPHAAPI_TRANSPORT`](../tutorials/deployment.md#http-transport).

## Inspect routes

```bash
alphaapi routes project.app:app
```

Prints every resolved route with its name and path, followed by a count. Routes
are resolved through the same URLconf machinery the server uses, so includes and
namespaces are reflected.

## Check configuration

```bash
alphaapi check project.app:app
```

`check` resolves and registers the application, then reports configuration
problems:

- An empty `ALLOWED_HOSTS` is an error, and the command exits with status `1`.
- An empty `SECRET_KEY` while `DEBUG=True` prints a warning.

When everything passes it prints `System check identified no issues.`

## Settings module

`--settings` sets `ALPHAAPI_SETTINGS_MODULE` before loading the app:

```bash
alphaapi check project.app:app --settings project.settings
```

Generated `manage.py` files are thin wrappers around the same CLI.

## Reference

::: alphaapi.cli.main

::: alphaapi.cli.load_app
