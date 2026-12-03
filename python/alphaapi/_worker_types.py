"""Interpreter-local HTTP values for workers that cannot import the extension."""
from __future__ import annotations

import json
from dataclasses import dataclass
from threading import Lock
from typing import Any
from weakref import finalize


def dumps(value: Any) -> bytes:
    from alphaapi._helpers import to_builtin

    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()
    except TypeError:
        return json.dumps(to_builtin(value), ensure_ascii=False, separators=(",", ":")).encode()


@dataclass(frozen=True)
class Request:
    method: str
    path: str
    query_string: str
    client: str | None
    headers: dict[str, str]
    params: dict[str, str]
    query_params: dict[str, Any]
    body: bytes
    jwt_claims: dict[str, Any] | None

    def text(self) -> str:
        return self.body.decode("utf-8", errors="replace")

    def json(self) -> Any:
        return json.loads(self.body)

    def header(self, name: str, default: Any = None) -> Any:
        return self.headers.get(name.lower(), default)

    def query_param(self, name: str, default: Any = None) -> Any:
        value = self.query_params.get(name, default)
        if name in self.query_params and isinstance(value, list):
            return value[-1]
        return value


class Response:
    status_code: int
    media_type: str | None

    def __new__(
        cls, content: Any = None, status_code: int = 200, headers: Any = None,
        media_type: str | None = None,
    ) -> Response:
        response = super().__new__(cls)
        response.status_code = status_code
        response.media_type = media_type
        response._header_items = response._coerce_headers(headers)
        response.body = b"" if content is None else content
        return response

    @property
    def body(self) -> bytes:
        return self._body

    @body.setter
    def body(self, value: Any) -> None:
        if isinstance(value, str):
            self._body = value.encode()
        elif isinstance(value, (bytes, bytearray)):
            self._body = bytes(value)
        else:
            self._body = dumps(value)

    @property
    def headers(self) -> dict[str, str]:
        return dict(self._header_items)

    @headers.setter
    def headers(self, value: Any) -> None:
        self._header_items = self._coerce_headers(value)

    @staticmethod
    def _coerce_headers(value: Any) -> list[tuple[str, str]]:
        if hasattr(value, "items"):
            value = value.items()
        return [(str(key), str(item)) for key, item in (value or ())]

    def header_items(self) -> list[tuple[str, str]]:
        return self._header_items.copy()

    def add_header(self, name: str, value: str) -> None:
        self._header_items.append((name, value))

    def set_header(self, name: str, value: str) -> None:
        self.remove_header(name)
        self.add_header(name, value)

    def remove_header(self, name: str) -> bool:
        before = len(self._header_items)
        self._header_items = [
            (key, value) for key, value in self._header_items if key.lower() != name.lower()
        ]
        return before != len(self._header_items)

    def get_all_headers(self, name: str) -> list[str]:
        return [value for key, value in self._header_items if key.lower() == name.lower()]

    def clear_headers(self) -> None:
        self._header_items.clear()


@dataclass(frozen=True)
class JwtPolicy:
    """Metadata only. The HTTP runtime authenticates before dispatch."""

    secret: bytes
    issuer: str | None = None
    audience: str | None = None
    missing_error: str | None = None
    invalid_error: str | None = None


class AppCore:
    """Placeholder for Application construction in the view interpreter."""


class Cache:
    """A worker-local handle to a cache stored in the Rust host runtime."""

    _outbox: Any = None
    _reply: Any = None
    _lock = Lock()

    def __init__(self, *, max_entries: int = 1024, default_ttl: float | None = None) -> None:
        self._handle = self._call("new", None, max_entries, default_ttl)
        cleanup = finalize(self, self._release, self._outbox, self._handle)
        cleanup.atexit = False

    @staticmethod
    def _release(outbox: Any, handle: int) -> None:
        try:
            outbox.send(("release", handle))
        except OSError:
            # The host releases all remaining caches when the worker exits.
            pass

    def _call(self, operation: str, handle: int | None, *args: Any) -> Any:
        with self._lock:
            self._outbox.send(("cache", operation, handle, args))
            result, error_type, message = self._reply.get()
        if error_type:
            error = {
                "TypeError": TypeError,
                "ValueError": ValueError,
                "OverflowError": OverflowError,
            }.get(error_type, RuntimeError)
            raise error(message)
        return result

    def set(self, key: str, value: bytes, *, ttl: float | None = None) -> bool:
        return self._call("set", self._handle, key, value, ttl)

    def get(self, key: str) -> bytes | None:
        return self._call("get", self._handle, key)

    def delete(self, key: str) -> bool:
        return self._call("delete", self._handle, key)

    def clear(self) -> None:
        self._call("clear", self._handle)

    def prune(self) -> int:
        return self._call("prune", self._handle)
