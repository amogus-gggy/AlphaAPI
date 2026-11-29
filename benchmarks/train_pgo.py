"""Exercise an instrumented AlphaAPI build before merging its LLVM profiles."""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor

from bench import ensure_loadgen, free_port, run_load_rust, wait_ready
from server_alpha import app


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--loop", choices=("asyncio", "uvloop", "rsloop"), default="asyncio")
    parser.add_argument("--requests", type=int, default=50000, help="requests per route")
    parser.add_argument("--concurrency", type=int, default=16)
    parser.add_argument("--workers", type=int, default=1)
    args = parser.parse_args()
    if min(args.requests, args.concurrency, args.workers) <= 0:
        parser.error("--requests, --concurrency, and --workers must be positive")

    loadgen = ensure_loadgen()
    if loadgen is None:
        parser.error("rustc is needed to build the load generator")

    port = free_port()
    with ThreadPoolExecutor(max_workers=1) as pool:
        server = pool.submit(
            app.run, port=port, workers=args.workers, event_loop=args.loop, access_log=False
        )
        try:
            wait_ready(port)
            for path in ("/json", "/async-json", "/async-yield", "/items/42"):
                result = run_load_rust(loadgen, port, path, args.requests, args.concurrency)
                if result.errors:
                    raise RuntimeError(f"{path}: {result.errors} failed requests")
                print(f"{path}: {result.requests} requests")
        finally:
            # Let the Python process exit normally so LLVM writes its counters.
            app.stop()
            server.result()


if __name__ == "__main__":
    main()
