"""Fill a local Linux server's open-file limit with incomplete HTTP requests."""
from __future__ import annotations

import argparse
import asyncio
import os
import socket
from pathlib import Path


async def probe(pid: int, port: int, path: str) -> None:
    process = Path(f"/proc/{pid}")
    limits = (process / "limits").read_text().splitlines()
    soft_limit = int(next(line.split()[3] for line in limits if line.startswith("Max open files")))

    def fd_count() -> int:
        return len(os.listdir(process / "fd"))

    initial = fd_count()
    sockets: list[socket.socket] = []
    loop = asyncio.get_running_loop()
    address = ("127.0.0.1", port)
    start = f"GET {path} HTTP/1.1\r\n".encode()
    end = b"Host: 127.0.0.1\r\nConnection: close\r\n\r\n"

    async def open_partial(index: int) -> None:
        sock = socket.socket()
        sockets.append(sock)
        sock.setblocking(False)
        sock.bind((f"127.0.0.{2 + index % 32}", 0))
        await loop.sock_connect(sock, address)
        await loop.sock_sendall(sock, start)

    async def expect_response(sock: socket.socket, suffix: bytes) -> None:
        await loop.sock_sendall(sock, suffix)
        response = bytearray()
        while chunk := await loop.sock_recv(sock, 4096):
            response.extend(chunk)
        if not response.startswith(b"HTTP/1.1 200 "):
            raise RuntimeError(f"expected a 200 response, got {response[:64]!r}")

    try:
        # Leave some connections queued in the kernel after accept reaches EMFILE.
        client_count = soft_limit - initial + 32
        for first in range(0, client_count, 256):
            batch = range(first, min(first + 256, client_count))
            await asyncio.wait_for(asyncio.gather(*(open_partial(i) for i in batch)), 10)
        at_limit = fd_count()
        if at_limit != soft_limit:
            raise RuntimeError(f"server has {at_limit} open descriptors with a limit of {soft_limit}")
        print(f"server reached {at_limit} descriptors ({at_limit - initial} client sockets)", flush=True)
        rss = next(line for line in (process / "status").read_text().splitlines() if line.startswith("VmRSS:"))
        print(rss, flush=True)
        await asyncio.wait_for(
            asyncio.gather(*(expect_response(sock, end) for sock in sockets[:16])), 5
        )
    finally:
        for sock in sockets:
            sock.close()

    with socket.socket() as sock:
        sock.setblocking(False)
        await asyncio.wait_for(loop.sock_connect(sock, address), 5)
        await asyncio.wait_for(expect_response(sock, start + end), 5)
    print("admitted requests completed at the limit and a new connection succeeded after recovery")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int, help="PID of the local AlphaAPI server under test")
    parser.add_argument("port", type=int)
    parser.add_argument("--path", default="/json")
    args = parser.parse_args()
    asyncio.run(probe(args.pid, args.port, args.path))


if __name__ == "__main__":
    main()
