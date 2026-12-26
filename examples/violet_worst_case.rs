//! Worst-case free-list scan under checkerboard fragmentation.
//!
//! Fill a fixed pool with 24-byte allocations, free every other one,
//! and leave a 16 KiB tail block: the free list is ~2,048 holes of
//! 40-byte extent plus the tail. Then measure, per operation kind,
//! how many free-list nodes are examined (exact counts, from the
//! `scan-stats` feature) and the median batch time per cycle.
//!
//! Run: `cargo run --release --features scan-stats \
//!         --example violet_worst_case`

#[cfg(not(feature = "scan-stats"))]
fn main() {
    println!("rebuild with --features scan-stats for exact scan counts");
}

#[cfg(feature = "scan-stats")]
fn main() {
    use kjmalloc::violet::Heap;
    use std::alloc::{GlobalAlloc, Layout};
    use std::time::Instant;

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    fn median_ns(mut f: impl FnMut(), cycles: usize) -> f64 {
        let mut per_op: Vec<f64> = (0..21)
            .map(|_| {
                let t = Instant::now();
                for _ in 0..cycles {
                    f();
                }
                t.elapsed().as_nanos() as f64 / cycles as f64
            })
            .collect();
        per_op.sort_by(|a, b| a.partial_cmp(b).unwrap());
        per_op[per_op.len() / 2]
    }

    for holes in [512usize, 1024, 2048] {
        let n = holes * 2;
        // 24-byte requests take 40-byte extents (16-byte header).
        let pool_bytes = n * 40 + 16_384;
        let mut pool = vec![0u64; pool_bytes / 8];
        let heap = Heap::new();
        unsafe {
            heap.add(pool.as_mut_ptr() as usize, pool_bytes);
            let mut ptrs = Vec::new();
            for _ in 0..n {
                let p = heap.alloc(layout(24));
                assert!(!p.is_null());
                ptrs.push(p);
            }
            // Guard keeps the last hole from coalescing with the tail.
            let guard = heap.alloc(layout(24));
            assert!(!guard.is_null());
            for (i, &p) in ptrs.iter().enumerate() {
                if i % 2 == 1 {
                    heap.dealloc(p, layout(24));
                }
            }
            let (blocks, free) = heap.stats();
            println!("holes={holes} blocks={blocks} free={free}");

            // Small request fits the first hole.
            heap.reset_scan_stats();
            let ns = median_ns(
                || {
                    let p = heap.alloc(layout(24));
                    assert!(!p.is_null());
                    heap.dealloc(p, layout(24));
                },
                20_000,
            );
            let s = heap.scan_stats();
            println!(
                "  small 24B cycle: {ns:.1} ns, alloc_max={} insert_max={}",
                s.alloc_max, s.insert_max
            );

            // 64-byte request cannot fit a 40-byte hole; only the
            // tail block can serve it, and freeing it inserts at the
            // far end of the list.
            heap.reset_scan_stats();
            let ns = median_ns(
                || {
                    let p = heap.alloc(layout(64));
                    assert!(!p.is_null());
                    heap.dealloc(p, layout(64));
                },
                2_000,
            );
            let s = heap.scan_stats();
            println!(
                "  large 64B cycle: {ns:.1} ns, alloc_max={} insert_max={}",
                s.alloc_max, s.insert_max
            );

            // Grow a tail allocation in place and shrink it back.
            let p = heap.alloc(layout(64));
            assert!(!p.is_null());
            heap.reset_scan_stats();
            let ns = median_ns(
                || {
                    assert_eq!(heap.realloc(p, layout(64), 4096), p);
                    assert_eq!(heap.realloc(p, layout(4096), 64), p);
                },
                2_000,
            );
            let s = heap.scan_stats();
            println!(
                "  resize 64<->4096: {ns:.1} ns, resize_max={} insert_max={}",
                s.resize_max, s.insert_max
            );
            heap.dealloc(p, layout(64));

            // A request nothing can serve still scans every block:
            // the hints bound the success paths, not failure.
            heap.reset_scan_stats();
            let ns = median_ns(|| assert!(heap.alloc(layout(32_768)).is_null()), 2_000);
            let s = heap.scan_stats();
            println!("  failing 32KiB: {ns:.1} ns, alloc_max={}", s.alloc_max);

            for (i, &p) in ptrs.iter().enumerate() {
                if i % 2 == 0 {
                    heap.dealloc(p, layout(24));
                }
            }
            heap.dealloc(guard, layout(24));
            assert_eq!(heap.stats(), (1, pool_bytes));
        }
    }
}
