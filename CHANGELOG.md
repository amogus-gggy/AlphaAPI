# Changelog

## 0.3.0b

Changes since `0.2.0b`.

### Added

- Added per-route JWT authentication for function and class-based views with `@jwt_required`. The Rust core validates HS256 bearer tokens before dispatch, and views can read verified claims from `request.jwt_claims`.
- Added `uvloop` and `rsloop` event loop backends. Select a backend with `EVENT_LOOP` or `runserver --loop`. The default is `asyncio`, and `auto` selects uvloop when available and asyncio otherwise.
- Added a Linux `io_uring` HTTP transport. `ALPHAAPI_TRANSPORT` selects the transport. By default, single-worker Linux deployments try `io_uring` and fall back to Tokio if ring setup fails.
- Added HTTP/1-only mode through `HTTP2_ENABLED=False`. HTTP/2 remains enabled by default.

### Performance

- Reduced per-request overhead in worker dispatch, request header handling, and async response completion. Exact-path routes now use hash-map lookup.
- Tuned fresh-connection throughput and added benchmarks for connection rates, memory use at high connection counts, and profile-guided optimization.

### Fixed

- Keep suspended async request tasks alive until they finish.
- Preserve async view cancellation errors on Python 3.10.

### Packaging and documentation

- Build and verify Linux and Windows wheels in the release workflow, alongside the source distribution built on Linux.
- Expanded CI coverage across supported event loop backends and HTTP transports. Updated the README and deployment docs to explain how to select them.
