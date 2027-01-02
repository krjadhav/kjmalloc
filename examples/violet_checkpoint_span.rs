//! Checkpoint span/bucket tradeoff on a Violet-sized 1 MiB pool.
//!
//! Sparse checkpoints (src/violet.rs) remember one free-list node per
//! address bucket; bucket width times bucket count is the alias
//! span, beyond which addresses share a checkpoint slot. The
//! current geometry is 128 buckets of 8 KiB (1 MiB span, 1 KiB of
//! checkpoint state): span must cover the pool or distant regions
//! alias into the same slots and evict each other's checkpoints,
//! and bucket width bounds descending frees. A VioletOS service
//! heap is budgeted around 1 MiB. This example measures that
//! geometry question: same checkerboard fragmentation as
//! `violet_insert_locality`, but a 1 MiB pool, regions spread
//! across the whole pool, and three regions spaced 256 KiB apart
//! so they aliased under the old 256 KiB span.
//!
//! The pool base is aligned to 64 KiB so bucket phase is identical
//! across geometries and runs; counts are exact (scan-stats), times
//! are median per-free batch means, scale only on a shared VM.
//! Rebuild with different CHECKPOINT_SHIFT/CHECKPOINTS in
//! src/violet.rs to compare geometries; state cost is
//! CHECKPOINTS * 8 bytes of checkpoint pointers (plus a two-byte
//! reverse-index slot range in each free node, which is what
//! lets 128 buckets fit the 24-byte minimum extent).
//!
//! Run: `cargo run --release --features scan-stats \
//!         --example violet_checkpoint_span`

#[cfg(not(feature = "scan-stats"))]
fn main() {
    println!("rebuild with --features scan-stats for exact scan counts");
}

#[cfg(feature = "scan-stats")]
fn main() {
    use kjmalloc::violet::Heap;
    use std::alloc::{GlobalAlloc, Layout};
    use std::time::Instant;

    // 1 MiB pool of 40-byte extents (24-byte allocations); freeing
    // every other leaves ~13k holes. Clusters are 256 live (even)
    // slots each. A/C/B spread across the pool; ALIAS spacing is
    // 6,554 slots = 262,160 bytes, one 256 KiB span plus 16 bytes
    // (40 does not divide 256 KiB), so the three alias regions land
    // in the same checkpoint buckets under a 256 KiB span.
    const POOL: usize = 1 << 20;
    const SLOTS: usize = POOL / 40;
    const CLUSTER: usize = 256;
    const A: usize = 1024;
    const C: usize = 11776;
    const B: usize = 22528;
    const ALIAS: usize = 6554;
    const REPS: usize = 15;

    fn layout() -> Layout {
        Layout::from_size_align(24, 8).unwrap()
    }

    fn cluster(start: usize, descending: bool) -> Vec<usize> {
        let mut v: Vec<usize> = (0..CLUSTER).map(|i| start + 2 * i).collect();
        if descending {
            v.reverse();
        }
        v
    }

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
        let mut times = Vec::new();
        let mut scanned = 0usize;
        let mut max = 0usize;
        let mut frees = 0usize;
        for _ in 0..REPS {
            // Align the donated base to 64 KiB: bucket phase must
            // not depend on where the host allocator put the buffer.
            let mut buf = vec![0u64; (POOL + 65536) / 8];
            let raw = buf.as_mut_ptr() as usize;
            let base = (raw + 65535) & !65535;
            let heap = Heap::new();
            unsafe {
                heap.add(base, POOL);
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
                for (i, &p) in ptrs.iter().enumerate() {
                    if i % 2 == 0 && !freed[i] {
                        heap.dealloc(p, layout());
                    }
                }
                assert_eq!(heap.stats(), (1, POOL));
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

    println!("pool={POOL} slots={SLOTS} holes={}", SLOTS / 2);
    // Control: one region, ascending. Local-free cost.
    scenario("single region ascending", &cluster(A, false), 1);
    // Two regions near opposite ends of the 1 MiB pool.
    scenario(
        "two regions interleaved",
        &interleave(&[cluster(A, false), cluster(B, false)]),
        2,
    );
    // Three regions spread across the pool, no span aliasing
    // between their start buckets under the current geometry.
    scenario(
        "three regions interleaved",
        &interleave(&[cluster(A, false), cluster(C, false), cluster(B, false)]),
        3,
    );
    // Three regions one 256 KiB span apart: aliasing geometry.
    scenario(
        "three alias-spaced regions",
        &interleave(&[
            cluster(A, false),
            cluster(A + ALIAS, false),
            cluster(A + 2 * ALIAS, false),
        ]),
        3,
    );
    // Descending frees high in the pool: bucket-width bound.
    scenario("single region descending", &cluster(B, true), 1);
}
