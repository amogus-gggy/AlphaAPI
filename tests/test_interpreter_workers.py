import os
import pickle
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
from importlib import import_module
from textwrap import dedent

import pytest
from alphaapi._interpreter import (
    InterpreterWorker,
    WorkerExecutionError,
    application_worker,
)
from test_jwt import KEY, token

pytestmark = pytest.mark.skipif(
    sys.implementation.name != "cpython" or sys.version_info < (3, 12),
    reason="requires the CPython interpreter API",
)

SOURCE = """
import os
import sys

def start():
    global calls
    calls = 0

def dispatch(payload):
    global calls
    calls += 1
    if payload == b'fail':
        raise ValueError('worker failure')
    return f'{os.getpid()}:{id(sys.modules)}:{calls}:'.encode() + payload

def stop():
    with open(events_file, "a", encoding="utf-8") as events:
        print(id(sys.modules), file=events)
"""


def test_workers_keep_state_in_distinct_interpreters_in_one_process(tmp_path):
    events = tmp_path / "events.txt"
    first = InterpreterWorker(SOURCE, events_file=str(events))
    second = InterpreterWorker(SOURCE, events_file=str(events))
    try:
        pid, first_id, count, payload = first.submit(b"first").result(timeout=5).split(b":")
        assert int(pid) == os.getpid()
        assert int(first_id) != id(sys.modules)
        assert (count, payload) == (b"1", b"first")

        with pytest.raises(WorkerExecutionError, match="worker failure"):
            first.submit(b"fail").result(timeout=5)
        result = first.submit(b"third").result(timeout=5)
        assert result.split(b":")[1:] == [first_id, b"3", b"third"]

        pid, second_id, count, payload = second.submit(b"second").result(timeout=5).split(b":")
        assert int(pid) == os.getpid()
        assert second_id != first_id
        assert (count, payload) == (b"1", b"second")
    finally:
        first.close()
        second.close()
    assert {int(line) for line in events.read_text(encoding="utf-8").splitlines()} == {
        int(first_id),
        int(second_id),
    }


def test_worker_loads_alphaapi_and_runs_streaming_view(tmp_path, monkeypatch):
    (tmp_path / "worker_example.py").write_text(
        dedent("""
            import asyncio
            import os
            import sys
            from alphaapi import Application, StreamingHttpResponse, path

            async def view(request):
                assert request.GET["x"] == "1"
                assert asyncio.get_running_loop() is loop
                async def chunks():
                    yield "first"
                    await asyncio.sleep(0)
                    yield b"second"
                response = StreamingHttpResponse(chunks())
                response.headers.add("Set-Cookie", "a=1")
                response.headers.add("Set-Cookie", "b=2")
                response.headers["x-pid"] = str(os.getpid())
                response.headers["x-interpreter"] = str(id(sys.modules))
                return response

            app = Application(urlpatterns=[path("", view)])

            @app.on_startup
            async def initialize():
                global loop
                loop = asyncio.get_running_loop()
        """),
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    worker = application_worker("worker_example:app", ("/",))

    def request(operation, *args):
        return pickle.loads(worker.submit(pickle.dumps((operation, args))).result(timeout=5))

    try:
        status, headers, _, _, stream = request("request", 0, dict(
            method="GET", path="/", query_string="x=1", client="127.0.0.1",
            headers={}, params={}, query_params={"x": "1"}, body=b"", jwt_claims=None,
        ), {})
        assert status == 200
        assert headers[:2] == [("Set-Cookie", "a=1"), ("Set-Cookie", "b=2")]
        assert request("next", stream) == b"first"
        assert request("next", stream) == b"second"
        assert request("next", stream) is None
    finally:
        worker.close()


def test_http_requests_use_python_workers(tmp_path, monkeypatch, start_server):
    (tmp_path / "worker_http.py").write_text(
        dedent("""
            import os
            import sys
            from alphaapi import (
                Application, Cache, JsonResponse, StreamingHttpResponse, jwt_required, path,
            )

            cache = Cache(max_entries=1)

            async def view(request, item_id):
                async def chunks():
                    yield f'{item_id}:'
                    yield request.GET['q']
                return StreamingHttpResponse(chunks(), headers={
                    'x-pid': str(os.getpid()),
                    'x-interpreter': str(id(sys.modules)),
                })

            def status():
                assert cache.set("status", b"ready")
                assert cache.get("status") == b"ready"
                assert not cache.set("other", b"full")
                assert cache.set("status", b"expired", ttl=0)
                assert cache.get("status") is None
                return JsonResponse({'ready': True})

            @jwt_required(secret=b"test-key-for-hs256-with-at-least-32-bytes")
            async def private(request):
                return JsonResponse({'subject': request.jwt_claims['sub']})

            app = Application(urlpatterns=[
                path("item/<int:item_id>/", view), path("", status), path("private/", private),
            ])
        """),
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    app = import_module("worker_http").app
    run = app.run
    app.run = lambda **kwargs: run(python_workers=2, app_target="worker_http:app", **kwargs)
    server = start_server(app, workers=1)
    try:
        first = server.request("GET", "/item/42/?q=hello")
        second = server.request("GET", "/item/6/?q=world")
        assert (first[0], first[2]) == (200, b"42:hello")
        assert (second[0], second[2]) == (200, b"6:world")
        assert first[1]["x-interpreter"] != second[1]["x-interpreter"]
        assert int(first[1]["x-pid"]) == int(second[1]["x-pid"]) == os.getpid()
        assert server.request("GET", "/")[2] == b'{"ready":true}'
        assert server.request("GET", "/private/")[0] == 401
        claims = {"sub": "worker", "exp": time.time() + 60}
        authorization = {"Authorization": f"Bearer {token(claims, key=KEY)}"}
        assert server.request("GET", "/private/", headers=authorization)[2] == b'{"subject":"worker"}'
    finally:
        server.stop()


def test_one_python_worker_overlaps_async_requests(tmp_path, monkeypatch, start_server):
    (tmp_path / "worker_concurrent.py").write_text(
        dedent("""
            import asyncio
            from alphaapi import Application, JsonResponse, path

            waiting = asyncio.Event()
            released = asyncio.Event()

            async def wait():
                waiting.set()
                await asyncio.wait_for(released.wait(), timeout=3)
                return JsonResponse({'released': True})

            async def release():
                await asyncio.wait_for(waiting.wait(), timeout=3)
                released.set()
                return JsonResponse({'waiting': True})

            app = Application(urlpatterns=[path("wait/", wait), path("release/", release)])
        """),
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    app = import_module("worker_concurrent").app
    run = app.run
    app.run = lambda **kwargs: run(
        python_workers=1, app_target="worker_concurrent:app", **kwargs,
    )
    server = start_server(app, workers=1)
    try:
        with ThreadPoolExecutor(max_workers=2) as clients:
            waiting = clients.submit(server.request, "GET", "/wait/")
            released = clients.submit(server.request, "GET", "/release/")
            assert released.result(timeout=5)[2] == b'{"waiting":true}'
            assert waiting.result(timeout=5)[2] == b'{"released":true}'
    finally:
        server.stop()


def test_worker_releases_timed_out_requests_and_disconnected_streams(
    tmp_path, monkeypatch, start_server,
):
    (tmp_path / "worker_cancel.py").write_text(
        dedent("""
            import asyncio
            from pathlib import Path
            from alphaapi import Application, StreamingHttpResponse, path

            directory = Path(__file__).parent

            async def slow():
                try:
                    await asyncio.sleep(30)
                finally:
                    (directory / "request-cancelled").touch()

            async def stream():
                async def chunks():
                    try:
                        yield b"first"
                        await asyncio.sleep(30)
                    finally:
                        (directory / "stream-closed").touch()
                return StreamingHttpResponse(chunks())

            app = Application(
                urlpatterns=[path("slow/", slow), path("stream/", stream)],
                settings_config={"REQUEST_TIMEOUT": 0.5},
            )
        """),
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    app = import_module("worker_cancel").app
    run = app.run
    app.run = lambda **kwargs: run(python_workers=1, app_target="worker_cancel:app", **kwargs)
    server = start_server(app, workers=1)

    def wait_for_file(name):
        deadline = time.monotonic() + 5
        while not (tmp_path / name).exists():
            assert time.monotonic() < deadline, name
            time.sleep(0.02)

    try:
        assert server.request("GET", "/slow/")[0] == 504
        wait_for_file("request-cancelled")

        connection = HTTPConnection("127.0.0.1", server.port, timeout=5)
        try:
            connection.request("GET", "/stream/")
            response = connection.getresponse()
            assert response.status == 200
            assert response.read(5) == b"first"
            response.close()
        finally:
            connection.close()
        wait_for_file("stream-closed")
    finally:
        server.stop()
