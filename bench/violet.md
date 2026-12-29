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

## Insert locality when frees interleave between distant regions

Sorted insert starts from a remembered predecessor hint. With one
hint, interleaving frees from two distant regions of a fragmented
pool (UI churn low in the pool, voice/agent churn high in it)
thrashes it: every free scans from the head or across the holes
between the regions. `examples/violet_insert_locality.rs` builds
4,096 checkerboard holes, then frees 256 live blocks per cluster
round-robin after a one-free-per-cluster warmup. Exact counts from
`scan-stats`; times are median per-free batch means on a small
shared VM, scale only. Before = main at e262ed9, after = two-entry
hint cache (both regions' predecessors remembered, greatest hint
before the target wins).

| Scenario | Nodes/free before | After | Median before | After |
| --- | ---: | ---: | ---: | ---: |
| Single region ascending (control) | 1.00 | 1.00 | 10.9 ns | 11.5 ns |
| Two regions interleaved | 1,600.50 | 1.00 | 2,246 ns | 11.5 ns |
| Three regions interleaved (bound) | 1,024.33 | 1,024.33 | 1,451 ns | ~1,450 ns |
| Single region descending (limitation) | 3,456.00 | 3,456.00 | 4,772 ns | ~4,770 ns |

The cache is exactly two regions deep: three interleaved regions
thrash it the same way one hint thrashes on two, and descending
frees still scan from the head because every remembered predecessor
lies above the next target. Bounding those needs a different
structure (checkpoints or an index), not more hints. Placement is
unchanged apart from second-order effects through the large-block
hint's predecessor knowledge: `violet_metrics` churn peak
63,154,360 -> 63,154,408 bytes, below-threshold 7,465 -> 7,464,
failures 0 and in-place resizes 640/640 before and after;
worst-case checkerboard counts are identical. State grows by one
pointer; header and API are unchanged.
