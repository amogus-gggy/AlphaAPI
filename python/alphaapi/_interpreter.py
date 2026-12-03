"""Execution boundary for own-GIL Python workers."""
from __future__ import annotations

import asyncio
import itertools
import pickle
import sys
from concurrent.futures import Future
from importlib import import_module
from pathlib import Path
from queue import SimpleQueue
from socket import socketpair
from threading import Lock, Thread
from typing import Any

from . import _core
from ._worker_channel import WorkerChannel
from .exceptions import IncompatibilityError
from .http import StreamingHttpResponse

_APPLICATION_SOURCE = """
from runpy import run_path
runtime = run_path(runtime_path)

async def start():
    await runtime["start"](
        target, routes, types_path, import_paths, _alphaapi_outbox, _alphaapi_cache_replies,
    )

dispatch = runtime["dispatch"]
stop = runtime["stop"]
"""

_BOOTSTRAP = """
import asyncio as _alphaapi_asyncio
from contextlib import ExitStack as _alphaapi_ExitStack
from runpy import run_path as _alphaapi_run_path
from socket import socket as _alphaapi_socket
import sys as _alphaapi_sys
import traceback as _alphaapi_traceback

_alphaapi_channel = _alphaapi_run_path(_alphaapi_channel_path)["WorkerChannel"]
with _alphaapi_ExitStack() as _alphaapi_stack:
    _alphaapi_channel_objects = []
    for _alphaapi_fd in _alphaapi_fds:
        _alphaapi_endpoint = _alphaapi_socket(fileno=_alphaapi_fd)
        # The host keeps ownership of every endpoint.
        _alphaapi_stack.callback(_alphaapi_endpoint.detach)
        _alphaapi_channel_objects.append(_alphaapi_channel(_alphaapi_endpoint))
    _alphaapi_pipe, _alphaapi_cache_replies = _alphaapi_channel_objects
    _alphaapi_outbox = _alphaapi_pipe
    try:
        exec(_alphaapi_source)
        _alphaapi_serve = _alphaapi_run_path(_alphaapi_loop_path)["serve"]
        _alphaapi_factory = None
        if _alphaapi_sys.platform == "win32" and _alphaapi_sys.version_info < (3, 14):
            _alphaapi_factory = _alphaapi_asyncio.SelectorEventLoop
        _alphaapi_asyncio.run(
            _alphaapi_serve(_alphaapi_pipe, _alphaapi_outbox, start, dispatch, stop),
            loop_factory=_alphaapi_factory,
        )
    except BaseException:
        _alphaapi_outbox.send((-2, b"", _alphaapi_traceback.format_exc()))
"""


def application_worker(target: str, routes: tuple[str, ...]) -> InterpreterWorker:
    package = Path(__file__).resolve().parent
    return InterpreterWorker(
        _APPLICATION_SOURCE,
        runtime_path=str(package / "_worker_runtime.py"),
        types_path=str(package / "_worker_types.py"),
        target=target,
        routes=routes,
        import_paths=tuple(sys.path),
    )


class InterpreterPool:
    def __init__(self, count: int, target: str, routes: tuple[str, ...]) -> None:
        self._workers: list[InterpreterWorker] = []
        try:
            for _ in range(count):
                self._workers.append(application_worker(target, routes))
        except BaseException:
            self.close()
            raise
        self._dispatch_order = itertools.cycle(self._workers)

    def close(self) -> None:
        failure = None
        for worker in self._workers:
            try:
                worker.close()
            except BaseException as error:
                failure = error
        if failure is not None:
            raise failure

    def handler(self, index: int) -> Any:
        async def proxy(request: _core.Request, /, **kwargs: Any) -> _core.Response:
            worker = next(self._dispatch_order)
            fields = {
                name: getattr(request, name)
                for name in (
                    "method", "path", "query_string", "client", "headers", "params",
                    "query_params", "body", "jwt_claims",
                )
            }
            future = worker.submit(pickle.dumps(("request", (index, fields, kwargs))))
            try:
                payload = await asyncio.wrap_future(future)
            except asyncio.CancelledError:
                worker.cancel(future)
                future.add_done_callback(lambda task: _discard_response(worker, task))
                raise
            status, headers, media_type, body, stream = pickle.loads(payload)
            if stream is None:
                return _core.Response(body, status, headers, media_type)
            response = StreamingHttpResponse(
                _RemoteStream(worker, stream), status=status, content_type=media_type,
            )
            for name, value in headers:
                response.add_header(name, value)
            return response

        return proxy


def _discard_response(worker: InterpreterWorker, task: Future[bytes]) -> None:
    if task.cancelled() or task.exception() is not None:
        return
    stream = pickle.loads(task.result())[-1]
    if stream is not None:
        try:
            worker.submit(pickle.dumps(("close", (stream,))))
        except RuntimeError:
            # The worker closes all streams during shutdown.
            pass


class _RemoteStream:
    __alphaapi_cancel_on_disconnect__ = True

    def __init__(self, worker: InterpreterWorker, stream: int) -> None:
        self._worker = worker
        self._stream = stream
        self._next: WorkerFuture | None = None
        self._closed = False

    def __aiter__(self) -> _RemoteStream:
        return self

    async def __anext__(self) -> bytes:
        if self._closed:
            raise StopAsyncIteration
        pending = self._worker.submit(pickle.dumps(("next", (self._stream,))))
        self._next = pending
        try:
            payload = await asyncio.wrap_future(pending)
            chunk = pickle.loads(payload)
        finally:
            if pending.done():
                self._next = None
        if chunk is None:
            self._closed = True
            raise StopAsyncIteration
        return chunk

    async def aclose(self) -> None:
        if self._closed:
            return
        self._closed = True
        pending = self._next
        if pending is not None:
            self._worker.cancel(pending)
            try:
                await asyncio.wrap_future(pending)
            except WorkerExecutionError:
                pass
        await asyncio.wrap_future(self._worker.submit(pickle.dumps(("close", (self._stream,)))))


def check_python_workers() -> None:
    if sys.implementation.name != "cpython" or sys.version_info < (3, 12):
        raise IncompatibilityError(
            "Only CPython 3.12 and later support multiple Python workers. "
            "Try using multiple processes."
        )


class WorkerFuture(Future[bytes]):
    def __init__(self, number: int) -> None:
        super().__init__()
        self.number = number


class InterpreterWorker:
    """Run one worker on a dedicated OS thread and isolated interpreter.

    Bootstrap source installs three worker-local callables in the interpreter:
    start(), dispatch(bytes) -> bytes, and stop(). Only bytes move through
    the request boundary. App objects, exceptions, and event loops stay local.
    """

    def __init__(self, source: str, **bindings: Any) -> None:
        check_python_workers()
        self._host_pipe, self._worker_pipe = socketpair()
        self._host_cache, self._worker_cache = socketpair()
        self._pipe = WorkerChannel(self._host_pipe)
        self._cache_replies = WorkerChannel(self._host_cache)
        self._inbox: SimpleQueue[tuple[int, bytes | None] | None] = SimpleQueue()
        self._lock = Lock()
        self._closed = False
        self._ready: Future[None] = Future()
        self._pending: dict[int, Future[bytes]] = {}
        self._sequence = itertools.count()
        self._error: BaseException | None = None
        self._reader = Thread(target=self._read, name="alphaapi-python-results")
        self._writer = Thread(target=self._write, name="alphaapi-python-dispatch")
        self._thread = Thread(
            target=self._run, args=(source, bindings), name="alphaapi-python-worker",
        )
        self._reader.start()
        self._writer.start()
        self._thread.start()
        try:
            self._ready.result()
        except BaseException:
            if not self._ready.done():
                self._inbox.put_nowait(None)
            self._thread.join()
            raise

    def _run(self, source: str, bindings: dict[str, Any]) -> None:
        try:
            package = Path(__file__).resolve().parent
            variables = dict(
                bindings, _alphaapi_source=source,
                _alphaapi_fds=(self._worker_pipe.fileno(), self._worker_cache.fileno()),
                _alphaapi_channel_path=str(package / "_worker_channel.py"),
                _alphaapi_loop_path=str(package / "_worker_loop.py"),
            )
            if sys.version_info < (3, 14):
                setup = f"import pickle\nglobals().update(pickle.loads({pickle.dumps(variables)!r}))\n"
                _core._run_own_gil_interpreter(setup + _BOOTSTRAP)
            else:
                interpreters = import_module("concurrent.interpreters")
                interpreter = interpreters.create()
                try:
                    interpreter.prepare_main(variables)
                    interpreter.exec(_BOOTSTRAP)
                finally:
                    interpreter.close()
        except BaseException as error:
            self._error = error
        finally:
            self._worker_pipe.close()
            self._worker_cache.close()
            self._inbox.put_nowait(None)
            self._reader.join()
            self._writer.join()
            self._host_pipe.close()
            self._host_cache.close()

    def _write(self) -> None:
        try:
            while True:
                message = self._inbox.get()
                self._pipe.send(message)
                if message is None:
                    return
        except OSError:
            # The reader reports the interpreter's terminal status.
            pass

    def _read(self) -> None:
        try:
            self._receive()
        except (EOFError, OSError):
            pass
        failure = self._error or RuntimeError("Python worker stopped")
        with self._lock:
            self._closed = True
            pending = tuple(self._pending.values())
            self._pending.clear()
        if not self._ready.done():
            self._ready.set_exception(failure)
        for future in pending:
            future.set_exception(failure)

    def _receive(self) -> None:
        caches: dict[int, _core.Cache] = {}
        cache_handles = itertools.count()
        while True:
            message = self._pipe.get()
            if message[0] == "cache":
                _, operation, handle, args = message
                try:
                    if operation == "new":
                        result = next(cache_handles)
                        caches[result] = _core.Cache(max_entries=args[0], default_ttl=args[1])
                    elif operation == "set":
                        result = caches[handle].set(args[0], args[1], ttl=args[2])
                    elif operation in {"get", "delete", "clear", "prune"}:
                        result = getattr(caches[handle], operation)(*args)
                    else:
                        raise ValueError(f"unknown cache operation {operation!r}")
                except Exception as error:
                    self._cache_replies.send((None, type(error).__name__, str(error)))
                else:
                    self._cache_replies.send((result, "", ""))
                continue
            if message[0] == "release":
                caches.pop(message[1], None)
                continue
            number, payload, failure_message = message
            if number == -2:
                self._error = WorkerExecutionError(failure_message)
                continue
            if number == -1:
                self._ready.set_result(None)
                continue
            with self._lock:
                future = self._pending.pop(number)
            if failure_message:
                future.set_exception(WorkerExecutionError(failure_message))
            else:
                future.set_result(payload)

    def submit(self, payload: bytes) -> WorkerFuture:
        if not isinstance(payload, bytes):
            raise TypeError("worker request must be bytes")
        with self._lock:
            if self._closed:
                raise RuntimeError("Python worker is closed")
            number = next(self._sequence)
            future = WorkerFuture(number)
            future.set_running_or_notify_cancel()
            self._pending[number] = future
            self._inbox.put_nowait((number, payload))
            return future

    def cancel(self, future: WorkerFuture) -> None:
        with self._lock:
            if not self._closed and self._pending.get(future.number) is future:
                self._inbox.put_nowait((future.number, None))

    def close(self) -> None:
        with self._lock:
            if not self._closed:
                self._closed = True
                self._inbox.put_nowait(None)
        self._thread.join()
        if self._error is not None:
            raise self._error


class WorkerExecutionError(RuntimeError):
    """A request failed inside a Python worker."""
