//! cargo run --release --example violet_capacity
//!
//! Fixed-pool small-object capacity for the VioletOS heap. A service in a
//! 1 MiB address range lives or dies by per-allocation overhead, so fill
//! a 64 KiB pool with one size at a time until refusal and report how
//! many objects fit, the implied extent per object, and whether freeing
//! every other object (mixed lifetimes, pinned neighbours) leaves a hole
//! big enough for a larger request. Counts are deterministic; timings
//! are not reported because fill order makes them a list-scan measure.
use kjmalloc::violet::Heap;
use std::alloc::{GlobalAlloc, Layout};

const POOL: usize = 64 << 10;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).unwrap()
}

fn main() {
    for size in [8usize, 24, 64, 256] {
        let mut pool = vec![0u128; POOL / 16];
        let heap = Heap::new();
        let l = layout(size);
        let mut live = Vec::new();
        unsafe {
            heap.add(pool.as_mut_ptr() as usize, POOL);
            loop {
                let p = heap.alloc(l);
                if p.is_null() {
                    break;
                }
                p.write(0xa5);
                live.push(p);
            }
            let count = live.len();
            let (blocks, free) = heap.stats();
            // Mixed lifetimes: free every other object, then probe the
            // largest power-of-two request the holes can still serve.
            let mut kept = Vec::new();
            for (i, p) in live.into_iter().enumerate() {
                if i % 2 == 0 {
                    heap.dealloc(p, l);
                } else {
                    kept.push(p);
                }
            }
            let (hole_blocks, hole_free) = heap.stats();
            let mut probe = 0usize;
            for cand in [64usize, 128, 256, 512, 1024, 4096] {
                let q = heap.alloc(layout(cand));
                if !q.is_null() {
                    probe = cand;
                    heap.dealloc(q, layout(cand));
                }
            }
            for p in kept {
                heap.dealloc(p, l);
            }
            assert_eq!(heap.stats(), (1, POOL));
            println!(
                "size={size} count={} extent_per_object={:.1} leftover_blocks={blocks} leftover_free={free} \
                 checkerboard_blocks={hole_blocks} checkerboard_free={hole_free} largest_probe_ok={probe}",
                count,
                (POOL - free) as f64 / count as f64,
            );
        }
    }
}
