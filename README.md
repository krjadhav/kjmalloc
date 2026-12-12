# kjmalloc

kjmalloc is an experimental Rust allocator for studying heap reuse on Apple Silicon and Linux. The first-fit baseline maps 2 MiB chunks, protects its free list with one spinlock and copies live bytes when growing an allocation.

Run `cargo run --example smoke` to fill and verify a 1 MiB vector. To use the allocator in a Rust binary, declare a global allocator.

```rust
#[global_allocator]
static HEAP: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
```

Build the C allocation symbols with `cargo build --release --features preload`. The resulting `libkjmalloc.dylib` (macOS) / `libkjmalloc.so` (Linux) can be preloaded against any binary that calls the libc allocator:

```
# Linux
LD_PRELOAD=target/release/libkjmalloc.so your-binary args
# macOS (interposers in __DATA,__interpose)
DYLD_INSERT_LIBRARIES=target/release/libkjmalloc.dylib your-binary args
```

## Benchmarks

Benchmarks use [daanx/mimalloc-bench](https://github.com/daanx/mimalloc-bench) binaries built from source. The driver compares `kj` (kjmalloc), `sys` (platform libc), `mi` (mimalloc), `je` (jemalloc), and `tc` (tcmalloc, Linux only).

### Running the benchmark

**One command, full suite, Linux (Ubuntu/Debian/WSL2):**

```
curl -sSL https://raw.githubusercontent.com/krjadhav/kjmalloc/main/bench/full-bench.sh | bash
```

That script installs apt deps, clones this repo + mimalloc-bench side-by-side, patches `bench.sh` to register `kj` as a first-class allocator, runs the upstream `./build-bench-env.sh all` (every comparison allocator + benchmark), locks CPU governor + disables boost for repeatability, then runs `bench.sh --procs=$(nproc) --repeats=3 allt sys mi je tc kj`. Progress streams to stdout and the whole log is teed to `kjmalloc-full-bench-<host>-<date>.log` in the current directory. Expect ~30–60 min install and ~30–90 min for the bench run. Idempotent — re-running skips finished steps.

**Smaller subset** (cfrac, mstress, xmalloc-test, alloc-test, larson, malloc-large, cache-thrash; no Redis/rocksdb/lean build):

```
git clone https://github.com/krjadhav/kjmalloc && cd kjmalloc
bench/setup.sh          # one-time: installs deps, clones mimalloc-bench, builds subset
REPEATS=5 bench/run.sh  # writes .local/bench_results/<date>-<host>.txt
```

Dependencies the setup script installs:

- Linux (apt): `build-essential cmake ninja-build libmimalloc-dev libjemalloc-dev libtcmalloc-minimal4`
- macOS (brew): `cmake ninja mimalloc jemalloc coreutils gnu-time`
- Rust toolchain via `rustup` if not already present.
- `mimalloc-bench` is cloned next to this repo (`../mimalloc-bench`), not inside it.

`bench/setup.sh --full` delegates to mimalloc-bench's own `./build-bench-env.sh all` (installs every comparison allocator and benchmark — Redis, rocksdb, bazel, snmalloc, etc; ~30–60 min).

### Reproducibility notes

- macOS: numbers on `macos-14` (M-series) are stable to ~2% run-to-run on a quiet laptop plugged in.
- Linux laptop (mobile Ryzen): lock power with `ryzenadj --stapm-limit=45000 --fast-limit=45000 --slow-limit=45000`, pin governor to `performance`, disable boost for repeatable numbers:
  ```
  echo performance | sudo tee /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor
  echo 0 | sudo tee /sys/devices/system/cpu/cpufreq/boost
  ```
- Prefer bare metal over VMs; GitHub Actions runners have 5–15% variance on these micro-benchmarks and are not suitable for sub-10% deltas.

### Current results

**macOS 14 (Apple Silicon, M-series laptop, REPEATS=2, 2026-12-12)** — baseline first-fit allocator, no coalescing, no thread cache, global spinlock.

| Benchmark                     | sys        | kj         | mi         | je         | Notes                      |
|-------------------------------|-----------:|-----------:|-----------:|-----------:|----------------------------|
| cfrac (factoring, CPU-bound)  |     3.17 s |     3.17 s |     3.17 s |     3.17 s | allocator-insensitive      |
| mstress 8 400 50              |     7.47 s |     7.72 s |     7.46 s |     7.63 s | kj within 3% of mi         |
| xmalloc-test -w 4 -t 5 -s 64  | 144.7 Mop/s | 131.5 Mop/s | 121.3 Mop/s | 130.8 Mop/s | kj beats mi by ~8% avg     |
| alloc-test 4                  |    20.82 s |    20.02 s |    20.75 s |    20.73 s | kj beats mi, je, sys       |
| larson 5 8 1000 1000 50 1 4   | 42.1 Mop/s | 41.6 Mop/s | 43.0 Mop/s | 43.5 Mop/s | kj −3% vs mi               |
| malloc-large                  |     1.76 s |     1.71 s |     1.69 s |     1.63 s | kj within 5% of je         |

**Linux x86_64 (AMD Ryzen 9 5980HX, 8C/16T, 32 GB — pending)** — see WORKLOG for results when the host runs `bench/run.sh`.

Raw per-run logs are written to `.local/bench_results/` (gitignored).
