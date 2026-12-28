//! Fragmentation under mixed lifetimes: does small churn destroy a
//! large free extent while exact-size holes sit unused?
//!
//! A 64 KiB block (an evicted cached app) sits at the head of the
//! pool, followed by 2,048 exact 40-byte holes left by short-lived
//! 24-byte allocations. Each cycle allocates 1,024 small (24-byte)
//! objects, frees every other one (mixed lifetimes: half stay live),
//! then asks for 48 KiB. Total free bytes are ~144 KiB throughout, so
//! the large request fails only if placement fragmented the 64 KiB
//! extent. Freeing everything restores the starting state exactly,
//! so cycles repeat.
//!
//! A second scenario has no exact holes: small churn must fall back
//! to the large extent and the 48 KiB request must fail identically.
//!
//! Run: `cargo run --release --features scan-stats \
//!         --example violet_fragmentation`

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

    const APP: usize = 65_536;
    const LARGE_REQ: usize = 49_152;
    const CHURN: usize = 1_024;

    // One mixed-lifetime cycle; returns whether the large request fit.
    unsafe fn cycle(heap: &Heap) -> bool {
        let small = layout(24);
        let mut ptrs = Vec::with_capacity(CHURN);
        for _ in 0..CHURN {
            let p = heap.alloc(small);
            assert!(!p.is_null(), "small churn allocation failed");
            ptrs.push(p);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 1 {
                heap.dealloc(p, small);
            }
        }
        let large = heap.alloc(layout(LARGE_REQ));
        let ok = !large.is_null();
        if ok {
            heap.dealloc(large, layout(LARGE_REQ));
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 {
                heap.dealloc(p, small);
            }
        }
        ok
    }

    fn median_cycle_ns(heap: &Heap) -> (f64, usize) {
        let mut successes = 0usize;
        let mut per_cycle: Vec<f64> = (0..21)
            .map(|_| {
                let t = Instant::now();
                for _ in 0..20 {
                    successes += usize::from(unsafe { cycle(heap) });
                }
                t.elapsed().as_nanos() as f64 / 20.0
            })
            .collect();
        per_cycle.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (per_cycle[per_cycle.len() / 2], successes)
    }

    // Scenario 1: exact holes exist after the large extent.
    {
        let fillers = 4_096usize;
        // APP payload plus its 16-byte header, guard extent, fillers.
        let pool_bytes = APP + 16 + 40 + fillers * 40;
        let mut pool = vec![0u64; pool_bytes / 8];
        let heap = Heap::new();
        unsafe {
            heap.add(pool.as_mut_ptr() as usize, pool_bytes);
            let app = heap.alloc(layout(APP));
            let guard = heap.alloc(layout(24));
            assert!(!app.is_null() && !guard.is_null());
            let mut ptrs = Vec::new();
            for _ in 0..fillers {
                let p = heap.alloc(layout(24));
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for (i, &p) in ptrs.iter().enumerate() {
                if i % 2 == 1 {
                    heap.dealloc(p, layout(24));
                }
            }
            heap.dealloc(app, layout(APP));
            let start = heap.stats();
            println!(
                "exact holes: start blocks={} free={} ({} exact holes + {}B extent)",
                start.0,
                start.1,
                fillers / 2,
                APP
            );
            heap.reset_scan_stats();
            let (ns, successes) = median_cycle_ns(&heap);
            let s = heap.scan_stats();
            let cycles = 21 * 20;
            println!(
                "  cycle median {ns:.0} ns, large {LARGE_REQ}B succeeded {successes}/{cycles}, \
                 alloc_max={} insert_max={} alloc_scanned/cycle={:.1} insert_scanned/cycle={:.1}",
                s.alloc_max,
                s.insert_max,
                s.alloc_scanned as f64 / cycles as f64,
                s.insert_scanned as f64 / cycles as f64
            );
            assert_eq!(heap.stats(), start, "cycle did not restore state");
            for (i, &p) in ptrs.iter().enumerate() {
                if i % 2 == 0 {
                    heap.dealloc(p, layout(24));
                }
            }
            heap.dealloc(guard, layout(24));
            assert_eq!(heap.stats(), (1, pool_bytes));
        }
    }

    // Scenario 2: no exact holes; churn has nowhere else to go.
    {
        let pool_bytes = APP + 16 + 40;
        let mut pool = vec![0u64; pool_bytes / 8];
        let heap = Heap::new();
        unsafe {
            heap.add(pool.as_mut_ptr() as usize, pool_bytes);
            let app = heap.alloc(layout(APP));
            let guard = heap.alloc(layout(24));
            assert!(!app.is_null() && !guard.is_null());
            heap.dealloc(app, layout(APP));
            let start = heap.stats();
            heap.reset_scan_stats();
            let (ns, successes) = median_cycle_ns(&heap);
            let s = heap.scan_stats();
            let cycles = 21 * 20;
            println!("no exact holes: start blocks={} free={}", start.0, start.1);
            println!(
                "  cycle median {ns:.0} ns, large {LARGE_REQ}B succeeded {successes}/{cycles}, \
                 alloc_max={} insert_max={} alloc_scanned/cycle={:.1} insert_scanned/cycle={:.1}",
                s.alloc_max,
                s.insert_max,
                s.alloc_scanned as f64 / cycles as f64,
                s.insert_scanned as f64 / cycles as f64
            );
            assert_eq!(heap.stats(), start, "cycle did not restore state");
            heap.dealloc(guard, layout(24));
            assert_eq!(heap.stats(), (1, pool_bytes));
        }
    }
}
