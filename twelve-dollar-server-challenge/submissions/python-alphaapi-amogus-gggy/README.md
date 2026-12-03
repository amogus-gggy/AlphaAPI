# Python with AlphaAPI

Uses Ubuntu 24.04's CPython 3.12 and bundled SQLite 3.45 through the
standard-library `sqlite3` driver. AlphaAPI is pinned to `0.3.0b0`.

Run behind the challenge's Nginx configuration at `127.0.0.1:3000`.
`start.sh` reads `SQLITE_PATH`, `JWT_SECRET`, `HOST`, and `PORT`.
AlphaAPI serves HTTP/1.1 with keep-alive and uses one runtime worker for the
single-vCPU VM.

Each request queries SQLite directly. The feed uses the existing post
ordering index, and like counts use the existing post ID index on likes.
Each serving thread reuses its SQLite connection and prepared statements.
SQLite uses a 16 MiB page cache per connection and can memory-map up to
256 MiB of the database. Writes use WAL with `synchronous=NORMAL` and
finish their transaction before returning. Each authenticated request
verifies its HS256 signature and expiration.

From the challenge repository root, generate the seed with
`bash seed/make-seed.sh`, then run
`bash test/run.sh submissions/python-alphaapi-amogus-gggy` after installing
the runtime with `install.sh`.
