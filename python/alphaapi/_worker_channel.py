"""Framed messages over private socket pairs shared by the host and workers."""
from __future__ import annotations

import pickle
from socket import socket
from struct import Struct
from threading import Lock
from typing import Any

_LENGTH = Struct("!Q")


class WorkerChannel:
    def __init__(self, endpoint: socket) -> None:
        self._endpoint = endpoint
        self._write_lock = Lock()

    def _read(self, size: int) -> bytes:
        data = bytearray(size)
        view = memoryview(data)
        offset = 0
        while offset < size:
            count = self._endpoint.recv_into(view[offset:])
            if count == 0:
                raise EOFError("Python worker channel closed")
            offset += count
        return bytes(data)

    def get(self) -> Any:
        size, = _LENGTH.unpack(self._read(_LENGTH.size))
        return pickle.loads(self._read(size))

    def send(self, value: Any) -> None:
        # These socket pairs connect only to another interpreter in this process.
        payload = pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)
        with self._write_lock:
            self._endpoint.sendall(_LENGTH.pack(len(payload)))
            self._endpoint.sendall(payload)
