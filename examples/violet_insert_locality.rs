//! Free-list insert locality under checkerboard fragmentation.
//!
//! Fill a fixed pool with 24-byte allocations (40-byte extents), free
//! every other one, then free live blocks from one or more distant
//! clusters. The heap remembers the predecessors of the last two
//! inserted extents as scan hints, plus sparse checkpoints recorded
//! during insert scans (one per 16 KiB address bucket). Two hints
//! cover two interleaved regions (say UI churn low in the pool and
//! voice/agent churn high in it); checkpoints bound the cases hints
//! cannot: a third interleaved region and descending teardown,
//! where every remembered predecessor lies above the next target.
//!
//! Each scenario rebuilds the pool, frees one block per region as a
//! warmup (so cold-cache scans are excluded), resets the scan
//! counters, then times only the remaining frees. Counts are exact
//! (from the `scan-stats` feature); times are median per-free batch
//! means and are scale only on a small shared VM.
//!
//! Run: `cargo run --release --features scan-stats \
//!         --example violet_insert_locality`

#[cfg(not(feature = "scan-stats"))]
fn main() {
    println!("rebuild with --features scan-stats for exact scan counts");
}

#[cfg(feature = "scan-stats")]
fn main() {
    use kjmalloc::violet::Heap;
    use std::alloc::{GlobalAlloc, Layout};
    use std::time::Instant;

    // 8,192 slots of 40-byte extent; freeing every other leaves
    // 4,096 holes. Clusters are 256 live (even) slots each, far
    // enough apart that scanning between them examines >1,000 holes.
    const SLOTS: usize = 8192;
    const CLUSTER: usize = 256;
    const A: usize = 1024;
    const C: usize = 3840;
    const B: usize = 6656;
    const REPS: usize = 15;

    fn layout() -> Layout {
        Layout::from_size_align(24, 8).unwrap()
    }

    // Live even slots in [start, start + 2*CLUSTER), in free order.
    fn cluster(start: usize, descending: bool) -> Vec<usize> {
        let mut v: Vec<usize> = (0..CLUSTER).map(|i| start + 2 * i).collect();
        if descending {
            v.reverse();
        }
        v
    }

    // Interleave the clusters round-robin: A0, B0, A1, B1, ...
    fn interleave(clusters: &[Vec<usize>]) -> Vec<usize> {
        let mut order = Vec::new();
        for i in 0..CLUSTER {
            for c in clusters {
                order.push(c[i]);
            }
        }
        order
    }

    fn scenario(name: &str, order: &[usize], warmup: usize) {
        let pool_bytes = SLOTS * 40;
        let mut times = Vec::new();
        let mut scanned = 0usize;
        let mut max = 0usize;
        let mut frees = 0usize;
        for _ in 0..REPS {
            let mut pool = vec![0u64; pool_bytes / 8];
            let base = pool.as_mut_ptr() as usize;
            let heap = Heap::new();
            unsafe {
                heap.add(base, pool_bytes);
                let mut ptrs = Vec::with_capacity(SLOTS);
                for _ in 0..SLOTS {
                    let p = heap.alloc(layout());
                    assert!(!p.is_null());
                    ptrs.push(p);
                }
                for (i, &p) in ptrs.iter().enumerate() {
                    if i % 2 == 1 {
                        heap.dealloc(p, layout());
                    }
                }
                assert_eq!(heap.stats().0, SLOTS / 2);
                let mut freed = vec![false; SLOTS];
                for &i in &order[..warmup] {
                    heap.dealloc(ptrs[i], layout());
                    freed[i] = true;
                }
                heap.reset_scan_stats();
                let t = Instant::now();
                for &i in &order[warmup..] {
                    heap.dealloc(ptrs[i], layout());
                    freed[i] = true;
                }
                let elapsed = t.elapsed().as_nanos() as f64;
                frees = order.len() - warmup;
                times.push(elapsed / frees as f64);
                let s = heap.scan_stats();
                scanned = s.insert_scanned;
                max = s.insert_max;
                // The pool must still coalesce back to one range.
                for (i, &p) in ptrs.iter().enumerate() {
                    if i % 2 == 0 && !freed[i] {
                        heap.dealloc(p, layout());
                    }
                }
                assert_eq!(heap.stats(), (1, pool_bytes));
            }
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "{name}: frees={frees} insert_scanned={scanned} per_free={:.2} \
             insert_max={max} median_ns_per_free={:.1}",
            scanned as f64 / frees as f64,
            times[times.len() / 2]
        );
    }

    // Control: one region, ascending. The single hint already works.
    scenario("single region ascending", &cluster(A, false), 1);
    // Two distant regions interleaved: both hints stay useful.
    scenario(
        "two regions interleaved",
        &interleave(&[cluster(A, false), cluster(B, false)]),
        2,
    );
    // Three regions interleaved: hints thrash, checkpoints bound it.
    scenario(
        "three regions interleaved",
        &interleave(&[cluster(A, false), cluster(C, false), cluster(B, false)]),
        3,
    );
    // Descending frees in one high region: no predecessor hint can
    // help, so this measures the checkpoint bucket bound.
    scenario("single region descending", &cluster(B, true), 1);
}
