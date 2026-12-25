# VioletOS heap experiments

Prioritize allocation success under a fixed memory budget, then time and
samples below the runtime's free-memory threshold. Keep the hosted
allocator benchmarks separate. The service heap receives regions from
its caller and cannot grow by asking the OS for another mapping.

Run `bench/violet.sh ../VioletOS` from the repository root. It builds
the same host harness twice with rustc, using each heap explicitly.
The runtime build enables free-byte accounting and leaves the host's
global allocator in place. To measure kjmalloc alone, run
`cargo run --release --example violet_metrics`.

## Host baseline

On an Apple Silicon host with rustc 1.94.1 and VioletOS 439b7c33, each
run reserved 59 MiB of a 64 MiB pool. Times below are the median of three
runs, each reporting the median of seven repetitions.

| Measurement | Runtime | kjmalloc 0.3.0 |
| --- | ---: | ---: |
| Mixed allocations, 20,480 calls | 5.78 ms | 4.19 ms |
| Mixed allocation failures | 0 | 0 |
| Mixed samples below 4 MiB free | 7,495 | 7,472 |
| Successful growth sequences | 0/64 | 64/64 |
| In-place resizes | 0/640 | 640/640 |

The mixed workload replaces arrays of mapping records and interleaves
zeroed scratch buffers. Each sample follows an allocation or resize.
The count below 4 MiB measures pressure at those points. It does not count evictions.
Both heaps must recover a single free range after each repetition.

In the growth workload, doubling a 2 MiB buffer by moving it needs room
for 6 MiB of live data. The new heap extends into the adjacent free range.
Different completion counts make growth timings unsuitable for a speed
comparison. A live neighbor can still force a move.

These synthetic results exclude the kernel and device. Before adopting
the heap in a service, check actual low-memory decisions and restart
behavior in the guest on both ARM targets.

## Small-object capacity

`cargo run --release --example violet_capacity` fills a 64 KiB pool
with one size at a time until refusal. Counts are deterministic on a
64-bit host (no timing), so they compare across machines. The header
is one word: the payload length comes from the `Layout` handed back
on dealloc/realloc, and the header packs the absorbed prefix/tail
fragment lengths, each below the minimum block size by construction.

| Request | Extent | Objects per 64 KiB | With 16-byte header |
| ---: | ---: | ---: | ---: |
| 8 B | 16 B | 4,096 | 2,730 |
| 24 B | 32 B | 2,048 | 1,638 |
| 64 B | 72 B | 910 | 819 |
| 256 B | 264 B | 248 | 240 |

Freeing every other object still leaves holes one extent wide, so a
checkerboard of 24-byte records cannot serve a 64-byte request either
way; the gain is capacity and pressure headroom, not coalescing.
