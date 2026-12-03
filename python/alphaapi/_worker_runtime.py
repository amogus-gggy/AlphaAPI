"""Bootstrap source executed only in an isolated view interpreter."""
from __future__ import annotations

import inspect
import itertools
import pickle
import runpy
import sys
from importlib import import_module
from types import ModuleType
from typing import Any

app: Any
handlers: list[Any]
streams: dict[int, Any] = {}
stream_ids = itertools.count()


async def lifecycle(hooks: list[Any]) -> None:
    for hook in hooks:
        result = hook()
        if inspect.isawaitable(result):
            await result


async def start(
    target: str, expected_routes: tuple[str, ...], types_path: str, import_paths: tuple[str, ...],
    outbox: Any, cache_replies: Any,
) -> None:
    global app, handlers
    sys.path[:] = import_paths
    core = ModuleType("alphaapi._core")
    values = runpy.run_path(types_path)
    values["Cache"]._outbox = outbox
    values["Cache"]._reply = cache_replies
    for name in ("AppCore", "Cache", "JwtPolicy", "Request", "Response", "dumps"):
        setattr(core, name, values[name])
    sys.modules[core.__name__] = core

    module, _, attribute = target.partition(":")
    app = getattr(import_module(module), attribute)
    app._ensure_resolved()
    routes = tuple(pattern.router_path for pattern in app._resolved)
    if routes != expected_routes:
        raise RuntimeError("Python worker resolved a different URLconf from the HTTP server")
    handlers = [app._make_handler(pattern) for pattern in app._resolved]

    await lifecycle(app._startup)


async def invoke(index: int, request: Any, kwargs: dict[str, Any]) -> Any:
    from alphaapi.app import _ensure_response
    from alphaapi.exceptions import HTTPException
    from alphaapi.http import JsonResponse

    handler, is_async, _ = handlers[index]
    try:
        if is_async:
            return await handler(None, request, **kwargs)
        return handler(request, **kwargs)
    except Exception as error:
        for exception_type, custom in app._exception_handlers.items():
            if isinstance(error, exception_type):
                result = app._wrap_exception_handler(custom)(request, error)
                if inspect.isawaitable(result):
                    result = await result
                return _ensure_response(result)
        if isinstance(error, HTTPException):
            return JsonResponse(
                {"detail": error.detail}, status=error.status_code, headers=error.headers,
            )
        raise


async def open_response(index: int, fields: dict[str, Any], kwargs: dict[str, Any]) -> tuple:
    from alphaapi import Request

    response = await invoke(index, Request(**fields), kwargs)
    stream = getattr(response, "__alphaapi_stream__", None)
    stream_id = None
    if stream is not None:
        stream_id = next(stream_ids)
        streams[stream_id] = stream.__aiter__() if hasattr(stream, "__aiter__") else iter(stream)
    return response.status_code, response.header_items(), response.media_type, response.body, stream_id


async def close_stream(stream_id: int) -> None:
    stream = streams.pop(stream_id, None)
    if hasattr(stream, "aclose"):
        await stream.aclose()
    elif hasattr(stream, "close"):
        stream.close()


async def next_chunk(stream_id: int) -> bytes | None:
    from alphaapi._core import dumps

    stream = streams[stream_id]
    try:
        chunk = await stream.__anext__() if hasattr(stream, "__anext__") else next(stream)
    except (StopAsyncIteration, StopIteration):
        await close_stream(stream_id)
        return None
    if isinstance(chunk, str):
        return chunk.encode()
    if isinstance(chunk, (bytes, bytearray)):
        return bytes(chunk)
    return dumps(chunk)


async def dispatch(payload: bytes) -> bytes:
    operation, args = pickle.loads(payload)
    result: Any = None
    if operation == "request":
        result = await open_response(*args)
    elif operation == "next":
        result = await next_chunk(*args)
    elif operation == "close":
        await close_stream(*args)
    else:
        raise ValueError(f"unknown worker operation {operation!r}")
    return pickle.dumps(result)


async def stop() -> None:
    try:
        for stream_id in tuple(streams):
            await close_stream(stream_id)
    finally:
        await lifecycle(app._shutdown)
