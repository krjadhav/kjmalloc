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

## Worst-case scan under checkerboard fragmentation

First-fit alloc, sorted-insert free and resize growth are each
O(free blocks). `examples/violet_worst_case.rs` builds the bad case:
a fixed pool filled with 24-byte allocations (40-byte extents),
every other one freed, plus a 16 KiB tail block — 2,048 holes that
cannot serve a 64-byte request, which only the tail can. Exact
nodes-examined counts come from the `scan-stats` Cargo feature
(`cargo run --release --features scan-stats --example
violet_worst_case`); times are median batch means on a small shared
VM (~1.5 CPUs), so treat the counts as the result and the times as
scale only. Before = main at 00b089a, after = remembered-large-block
plus insert/resize hint.

| Operation (2,048 holes) | Nodes examined before | After | Median before | After |
| --- | ---: | ---: | ---: | ---: |
| 24 B alloc+free (fits first hole) | 1 / 1 | 1 / 1 | 17.8 ns | 19.1 ns |
| 64 B alloc+free (only tail fits) | 2,049 / 2,049 | 1 / 2 | 6,545 ns | 20.4 ns |
| Resize 64 B <-> 4 KiB in place | 2,049 / 2,049 | 1 / 1 | 7,292 ns | 22.4 ns |
| Failing 32 KiB alloc | 2,049 | 2,049 | 2,912 ns | 2,869 ns |

Counts and times are flat in hole count after (512/1,024/2,048 holes
all ~20 ns for the 64-byte cycle, versus 1,615/3,326/6,545 ns
before). Small requests were already O(1) when a hole fits; they pay
~1 ns for hint maintenance. Failure is not bounded: proving nothing
fits still scans every block. Bounding that needs a max-block index,
not a hint.

The large-request shortcut remembers one free block of extent
>= 128 bytes (and its predecessor) and carves requests >= 64 bytes
from its start, exactly as first-fit would carve that block, so
in-place growth and capacity are unchanged: `violet_metrics` churn
below-threshold samples 7,472 -> 7,465, failures 0, growth in-place
640/640 before and after. The trade-off is placement: a large
request may skip an earlier hole that would have fit it, preserving
that hole for small requests. Hints are cleared whenever their node
leaves the free list.

## Fragmentation under mixed lifetimes

`examples/violet_fragmentation.rs` models an evicted cached app: a
64 KiB free extent at the head of the pool, then 2,048 exact
40-byte holes from short-lived 24-byte allocations. Each cycle
allocates 1,024 small (24-byte) objects, frees every other one
(half stay live), then asks for 48 KiB with 147,472 bytes free.
First-fit small placement carves the large extent, the live half
pins holes inside it, and the large request fails every cycle.
Remembering the earliest small hole (the mirror of the remembered
large block) and serving requests under 64 bytes from it preserves
the extent: carving the hint notes its successor, so it chains
through the holes, and freeing an earlier hole pulls it back. A
hint that cannot serve a request (too small, alignment padding,
holes exhausted) falls back to the first-fit scan unchanged.

| Exact-holes cycle (420 cycles) | Before | After |
| --- | ---: | ---: |
| 48 KiB request succeeded | 0/420 | 420/420 |
| Alloc nodes scanned / cycle | 3,584 | 1,025 |
| Alloc max nodes examined | 2,560 | 1 |
| Insert nodes scanned / cycle | 1,536 | 2,560 |
| Insert max nodes examined | 2 | 3 |
| Cycle median (shared VM, scale only) | ~27.4 µs | ~24.4 µs |

The insert cost is the trade: freeing churn objects among the
remaining holes scans ~2.5 nodes each instead of ~1.5 in the
carved extent, still bounded by the hole spacing here, while the
failing large scan (2,560 nodes) disappears. With no exact holes
the same cycle is unchanged in every count (large request 0/420
both ways; small churn falls back to the large extent), and
`violet_metrics` is unchanged except below-threshold samples
7,465 -> 7,464 (peak, failures 0, in-place 640/640 identical).
Worst-case checkerboard counts are likewise identical; small-cycle
time moved ~21.6 -> ~22.8 ns on the shared VM, within noise but
consistent with hint maintenance on each insert.
