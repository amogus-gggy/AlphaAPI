# Profile-guided optimization

Build two release wheels with the same Rust toolchain and target. The first
collects LLVM counters while `train_pgo.py` serves real HTTP requests. The
second uses those counters during compilation. Run the commands from the
repository root in an activated virtual environment.

The training workload submits equal numbers of sync JSON, immediate async
JSON, suspending async JSON, and sync path-parameter requests. Change `--loop`,
`--workers`, `--concurrency`, and `--requests` to reflect your deployment.
Run the trainer once per backend to include multiple backends in the profile.

## Linux or macOS

```bash
python -m pip install maturin rsloop
rustup component add llvm-tools-preview
host=$(rustc -vV | sed -n 's/^host: //p')
profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
profile_dir=$(mktemp -d)
mkdir "$profile_dir/raw"

CARGO_ENCODED_RUSTFLAGS="-Cprofile-generate=$profile_dir/raw" \
  python -m maturin build --release --locked --target "$host" --out "$profile_dir/instrumented"
python -m pip install --force-reinstall --no-deps "$profile_dir"/instrumented/*.whl
LLVM_PROFILE_FILE="$profile_dir/raw/alphaapi-%p.profraw" \
  python benchmarks/train_pgo.py --loop rsloop

"$profdata" merge -o "$profile_dir/alphaapi.profdata" "$profile_dir/raw"
CARGO_ENCODED_RUSTFLAGS="-Cprofile-use=$profile_dir/alphaapi.profdata" \
  python -m maturin build --release --locked --target "$host" --out target/pgo-wheel
```

## Windows PowerShell

Use the Rust MSVC toolchain with Visual Studio C++ Build Tools. Put the rustup
shims first on `PATH` for this shell so Cargo, rustc, and `llvm-profdata` come
from the same toolchain.

```powershell
python -m pip install maturin rsloop
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
$env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-msvc'
rustup component add llvm-tools-preview
$target = 'x86_64-pc-windows-msvc'
$profdata = Join-Path (rustc --print sysroot) "lib\rustlib\$target\bin\llvm-profdata.exe"
$profileDir = (New-Item -ItemType Directory (Join-Path $env:TEMP ([guid]::NewGuid()))).FullName
$rawDir = (New-Item -ItemType Directory (Join-Path $profileDir 'raw')).FullName
$merged = Join-Path $profileDir 'alphaapi.profdata'

$env:CARGO_ENCODED_RUSTFLAGS = "-Cprofile-generate=$rawDir"
python -m maturin build --release --locked --target $target --out "$profileDir\instrumented"
python -m pip install --force-reinstall --no-deps (Get-ChildItem "$profileDir\instrumented\*.whl").FullName
$env:LLVM_PROFILE_FILE = Join-Path $rawDir 'alphaapi-%p.profraw'
python benchmarks/train_pgo.py --loop rsloop

& $profdata merge -o $merged $rawDir
$env:CARGO_ENCODED_RUSTFLAGS = "-Cprofile-use=$merged"
python -m maturin build --release --locked --target $target --out target/pgo-wheel
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS, Env:LLVM_PROFILE_FILE
```

Install the wheel in `target/pgo-wheel` to benchmark it. Compare with a regular
release wheel built for the same target. Keep the Python version, loop,
Tokio worker count, request count, and concurrency fixed between runs.

## Windows benchmark

On a Core i5-10400F with CPython 3.13.14 and Rust 1.98.1 (MSVC), we trained
with 50,000 requests per route and backend (`asyncio` and `rsloop`). The table
shows median requests per second over three trials per build, each with
30,000 requests, 16 persistent connections, and one Tokio worker. All
requests succeeded.

| Handler | Event loop | Release | PGO |
| --- | --- | ---: | ---: |
| Sync JSON | asyncio | 8,934 | 9,296 |
| Async JSON | asyncio | 13,776 | 15,273 |
| Async JSON | rsloop | 14,438 | 14,844 |
| Async JSON with `await asyncio.sleep(0)` | asyncio | 10,491 | 11,221 |
| Async JSON with `await asyncio.sleep(0)` | rsloop | 11,498 | 13,191 |
