# Linux connection throughput

Use a release build. Select one logical CPU for the entire AlphaAPI process
and put the load generator on different cores. On systems with SMT, use
`lscpu -e=CPU,CORE` to exclude the server CPU's sibling from the load generator.

Build the wheel and load generator before entering the private namespace.

```bash
maturin develop --release
cargo build --release --locked --example connload
```

On a local Linux host with unprivileged namespaces enabled, run the server
and load generator in a private network namespace for repeated tests. This
keeps the benchmark's TCP traffic out of the host's firewall rules and
connection-tracking table.

```bash
unshare --user --map-root-user --net bash
ip link set lo up
```

```bash
prlimit --nofile=65536 -- taskset -c 0 env WORKERS=1 python benchmarks/server_alpha.py &
server_pid=$!

taskset -c 2-11 target/release/examples/connload 127.0.0.1:8000 /json 150000 512 6 32
```

This load generator measures connection setup, one HTTP/1.1 request, the
response, and connection close. The final argument uses 32 client-side
loopback addresses to spread connections across ephemeral port ranges. Omit
it when running the generator on a separate machine. Repeat at several
concurrency levels and compare runs with zero errors.

With rsloop installed, set `ALPHAAPI_BENCH_LOOP=rsloop` in the server command
and use `/async-json` in the load command to measure the async handler.

Set `ALPHAAPI_TRANSPORT=uring` to require io_uring on Linux with one HTTP
worker. Set `ALPHAAPI_TRANSPORT=tokio` for the readiness-based comparison.
The startup line identifies the selected transport. `EVENT_LOOP` continues
to select the separate Python event loop for async views.

For tests that run in the host namespace, check
`/proc/sys/net/netfilter/nf_conntrack_count` against `nf_conntrack_max` if
clients report `Timeout(Connect)`. Closed connections can occupy tracking
entries for seconds after the file descriptors have been released.

To measure open descriptors separately, hold incomplete requests until the
server reaches its limit. The probe completes a sample of admitted requests
and checks that a fresh connection succeeds after releasing the held sockets.
Run it while the server is otherwise idle.

```bash
prlimit --nofile=131072 -- taskset -c 2-11 python benchmarks/fd_probe.py "$server_pid" 8000
kill "$server_pid"
```

The server's descriptor count includes its listener, event-loop descriptors,
and inherited descriptors. The descriptor test measures simultaneous open
sockets. The throughput test measures completed requests per second.

## Profile training with fresh connections

Follow the [PGO build guide](pgo.md) and use the following training command
after installing or extracting the instrumented wheel. Run it in the same
private network namespace as the load generator.

```bash
taskset -c 0 python benchmarks/train_pgo.py --loop rsloop --requests 20000 \
  --concurrency 512 --connload target/release/examples/connload --client-cpus 2-11
```

## WSL2 measurements

On a Core i5-10400F with CPython 3.14.4, AlphaAPI and all its threads were
pinned to one logical CPU. The load generator ran on other cores in the same
private network namespace. Each run made 80,000 requests with one TCP
connection per request. All runs in the table had zero request errors.

| Build | Handler | Concurrency | Requests/s |
| --- | --- | ---: | ---: |
| `94a4c9e` release | Sync JSON | 128 | 8,294 |
| Tuned release | Sync JSON | 128 | 8,372 |
| Tuned release | Sync JSON | 512 | 8,484 |
| Tuned release | Sync JSON | 1,024 | 7,991 |
| Tuned release | Async JSON with rsloop | 512 | 17,219 |
| Tuned release | Async JSON with rsloop | 1,024 | 11,971 |
| Minimal C fixed-response server | Fixed JSON | 128 | 51,966 |

In the descriptor probe, AlphaAPI reached 65,536 open descriptors, including
65,523 client sockets. Admitted requests completed at the limit, and a fresh
connection succeeded after releasing the held sockets. Earlier runs in the
host namespace stalled in `SYN-SENT` when its 262,144-entry conntrack table
filled. The private namespace kept its conntrack count at zero through the
throughput and descriptor tests.

The Linux PGO wheel used 160,000 fresh connections for training with `asyncio`
and `rsloop`. The `-Cprofile-generate` and `-Cprofile-use` arguments were passed
after `--` to `maturin build` to profile the AlphaAPI crate. Each result below
is the median of two runs of 80,000 requests at concurrency 512. The release
and PGO builds ran in alternating order, with zero request errors.

| Handler | Tuned release req/s | PGO req/s |
| --- | ---: | ---: |
| Sync JSON | 9,664 | 11,160 |
| Async JSON with rsloop | 14,630 | 15,487 |

## io_uring transport

The Linux one-worker transport keeps up to 32 accepts in flight and reuses
read buffers across short-lived connections. The same HTTP/1.1 and HTTP/2
server handles requests on both transports.

In the first paired batched-accept comparison at concurrency 512, each
transport ran 40,000 requests twice with zero errors. Median sync throughput
rose from 8,927 req/s on Tokio to 10,497 req/s on io_uring. Median async
throughput with rsloop rose from 11,660 to 12,048 req/s.

The io_uring descriptor probe reached 65,536 descriptors, including 65,522
client sockets. Admitted requests completed at the limit, and a new connection
succeeded after recovery. A separate request negotiated cleartext HTTP/2 and
received the expected JSON response.

After training the io_uring build on 96,000 fresh connections, both transports
were compared in the same PGO wheel. Each number is the median of two runs of
40,000 requests at concurrency 512, with one logical server CPU, a fresh TCP
connection per request, and zero errors.

| Handler | Tokio req/s | io_uring req/s |
| --- | ---: | ---: |
| Sync JSON | 8,572 | 10,309 |
| Async JSON with rsloop | 11,801 | 13,628 |

## Techniques from the Twelve Dollar Server Challenge

AlphaAPI starts io_uring reads with a 1 KiB buffer and grows to 8 KiB if a
read fills it. This adapts the smaller receive buffers used by a Rust
submission to AlphaAPI's owned-buffer adapter. [Receive buffer PR #551](https://github.com/arjaythedev/twelve-dollar-server-challenge/pull/551)

An accept error that needs a retry drains outstanding completions during one
10 ms backoff window. Interrupted accepts and peer resets can be rearmed
immediately. [Rust accept lifecycle PR #539](https://github.com/arjaythedev/twelve-dollar-server-challenge/pull/539)

The JSON encoder scans the clean prefix in eight-byte blocks. The io_uring
adapter also accepts vectored writes from Hyper and gathers them directly into
its owned send buffer. [Rust JSON scanning PR #265](https://github.com/arjaythedev/twelve-dollar-server-challenge/pull/265) · [Rust vectored I/O PR #547](https://github.com/arjaythedev/twelve-dollar-server-challenge/pull/547)

We tested several accept depths after reviewing the challenge's accept-depth
experiment. Set `ALPHAAPI_URING_ACCEPT_DEPTH` from 1 to 1,024 to repeat this
experiment. The default is 32. [Accept depth PR #526](https://github.com/arjaythedev/twelve-dollar-server-challenge/pull/526)

On the same pinned WSL2 CPU, each depth ran 30,000 fresh connections twice
with 512 concurrent clients, `/async-json`, and rsloop. All requests succeeded.

| Pending accepts | Median req/s |
| ---: | ---: |
| 32 | 20,642 |
| 128 | 18,049 |
| 512 | 17,560 |
| 1,024 | 17,697 |

At the 65,536-descriptor limit, process RSS fell from 1,490,500 KiB to
1,298,632 KiB in one matched probe. Both builds served admitted requests and
recovered after the held sockets were released.

In the final comparison, the previous and updated io_uring release builds
ran in alternating order. Each HTTP result is the median of two runs of
40,000 fresh connections at concurrency 512 on one logical server CPU. All
requests succeeded.

| Workload | Previous | Updated |
| --- | ---: | ---: |
| Sync JSON req/s | 14,707 | 15,267 |
| Async JSON req/s with rsloop | 19,993 | 20,948 |
| Mixed plain and escaped JSON documents/s | 400,309 | 481,606 |

The serializer row measures Python calls to `alphaapi._core.dumps` over a
document with both plain and escaped strings. Each result is the median of
two runs of 400,000 calls pinned to one logical CPU.

## Header sharing and HTTP/1-only mode

The Rust dispatcher shares the parsed header map with the Python request.
Unique request headers can be inserted directly into the Python dictionary.
For HTTP/1-only deployments, `HTTP2_ENABLED = False` skips protocol detection.
Set `ALPHAAPI_BENCH_HTTP1=1` in `server_alpha.py`'s environment to test it.

The following results compare release wheels on one logical server CPU with
io_uring, 512 concurrent clients, and a fresh TCP connection per request.
Each result is the median of two 50,000-request runs with zero errors.

| Handler | Baseline `032fcb2` req/s | Shared headers req/s | Shared headers and HTTP/1 only req/s |
| --- | ---: | ---: | ---: |
| Sync JSON | 15,505 | 15,775 | 16,384 |
| Async JSON with rsloop | 21,406 | 22,112 | 22,037 |

In a paired descriptor probe, both modes reached 65,536 descriptors and
recovered. At that limit, process RSS was 1,271,844 KiB with automatic protocol
detection and 1,530,960 KiB with HTTP/1 only.
