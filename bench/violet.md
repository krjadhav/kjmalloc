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

## Failing allocations under fragmentation

A request that fits nowhere used to scan every free range, so an
oversized request under pool pressure cost more the more fragmented the
pool was. The heap now caches an upper bound on the largest free extent
(`largest_free_at_most`): a request needing more than the bound fails
without scanning. The bound never underestimates, so no servable request
is rejected; it may overestimate after the largest extent is carved
mid-list, in which case one failing scan refreshes it to exact. Scans
that walk the whole list (a failure, or an allocation served by the
last extent) also refresh it, and operations that leave a known largest
extent alone preserve exactness. A request that fails only on alignment
padding still scans, since its size alone is under the bound.

`cargo run --release --example violet_fail_bench` builds a checkerboard
(24 B allocations, every other freed, 16 KiB tail) and probes with a
32 KiB request that can never fit. On a small shared VM (not device
hardware), steady-state failing probes went from 710 / 1,476 / 2,878 ns
at 512 / 1,024 / 2,048 holes to 8-9 ns flat, with zero scanning probes
in 10,000 steady and 10,000 small-churn-interleaved probes at each size;
the bound was already exact (16,384) before the first probe because
setup allocations carved the last extent. Treat the times as scale
only; the scan counts and bound values are exact.
