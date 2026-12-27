//! cargo run --release --example violet_fail_bench
//!
//! Failing-alloc cost under checkerboard fragmentation: pool filled with
//! 24 B allocations (40 B extents), every other freed, 16 KiB tail left.
//! A 32 KiB request can never fit. Reports the first failing probe after
//! building the checkerboard (median of rebuilds), steady-state probes,
//! and how many probes scan (false positives: size under the cached
//! largest-extent bound yet still failing) versus reject in O(1).
use kjmalloc::violet::Heap;
use std::alloc::{GlobalAlloc, Layout};
use std::time::Instant;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).unwrap()
}

struct Board {
    heap: Heap,
    live: Vec<*mut u8>,
    _pool: Vec<u64>,
}

fn board(holes: usize) -> Board {
    let n = holes * 2;
    let bytes = n * 40 + 16384;
    let mut pool = vec![0u64; bytes / 8];
    let heap = Heap::new();
    let mut ptrs = Vec::new();
    unsafe {
        heap.add(pool.as_mut_ptr() as usize, bytes);
        for _ in 0..n {
            let p = heap.alloc(layout(24));
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mut live = Vec::new();
        for (i, p) in ptrs.into_iter().enumerate() {
            if i % 2 == 0 {
                heap.dealloc(p, layout(24));
            } else {
                live.push(p);
            }
        }
        assert_eq!(heap.stats().0, holes + 1);
        Board {
            heap,
            live,
            _pool: pool,
        }
    }
}

fn median(mut v: Vec<u128>) -> u128 {
    v.sort_unstable();
    v[v.len() / 2]
}

fn main() {
    let probe = layout(32768);
    for holes in [512usize, 1024, 2048] {
        // First failing probe: rebuild per repetition.
        let mut first = Vec::new();
        for _ in 0..21 {
            let b = board(holes);
            let t = Instant::now();
            let p = unsafe { b.heap.alloc(probe) };
            first.push(t.elapsed().as_nanos());
            assert!(p.is_null());
            std::hint::black_box(&b.live);
        }
        // Steady-state failing probes, and probes interleaved with
        // small alloc/free churn that never touches the tail.
        let b = board(holes);
        assert!(unsafe { b.heap.alloc(probe) }.is_null());
        let mut steady = Vec::new();
        for _ in 0..21 {
            let t = Instant::now();
            for _ in 0..2000 {
                assert!(unsafe { b.heap.alloc(probe) }.is_null());
            }
            steady.push(t.elapsed().as_nanos() / 2000);
        }
        let mut churn = Vec::new();
        for _ in 0..21 {
            let t = Instant::now();
            for _ in 0..2000 {
                unsafe {
                    let p = b.heap.alloc(layout(24));
                    assert!(!p.is_null());
                    b.heap.dealloc(p, layout(24));
                    assert!(b.heap.alloc(probe).is_null());
                }
            }
            churn.push(t.elapsed().as_nanos() / 2000);
        }
        // Control: small alloc/free cycle alone.
        let mut control = Vec::new();
        for _ in 0..21 {
            let t = Instant::now();
            for _ in 0..2000 {
                unsafe {
                    let p = b.heap.alloc(layout(24));
                    assert!(!p.is_null());
                    b.heap.dealloc(p, layout(24));
                }
            }
            control.push(t.elapsed().as_nanos() / 2000);
        }
        // Classify probes by the bound before each one: size + 16 B
        // header over the bound rejects without scanning; at or under
        // it, a failing probe scanned (a false positive for the bound).
        let classify = |b: &Board| -> bool {
            let scanned = 32768 + 16 <= b.heap.largest_free_at_most();
            assert!(unsafe { b.heap.alloc(probe) }.is_null());
            scanned
        };
        let b = board(holes);
        let bound_before = b.heap.largest_free_at_most();
        let first_scanned = classify(&b);
        let bound_after = b.heap.largest_free_at_most();
        let mut steady_scans = 0;
        for _ in 0..10000 {
            steady_scans += usize::from(classify(&b));
        }
        // Churn that never touches the 16 KiB tail.
        let mut churn_scans = 0;
        for _ in 0..10000 {
            unsafe {
                let p = b.heap.alloc(layout(24));
                assert!(!p.is_null());
                b.heap.dealloc(p, layout(24));
            }
            churn_scans += usize::from(classify(&b));
        }
        // Churn that carves the tail (the largest extent) each cycle:
        // freeing it restores the exact bound, so probes stay O(1);
        // probing while it is carved costs one refreshing scan.
        let mut touch_scans = 0;
        for _ in 0..100 {
            let p = unsafe { b.heap.alloc(layout(8192)) };
            assert!(!p.is_null());
            touch_scans += usize::from(classify(&b));
            touch_scans += usize::from(classify(&b));
            unsafe { b.heap.dealloc(p, layout(8192)) };
            touch_scans += usize::from(classify(&b));
        }
        println!(
            "holes={holes} first_fail_ns={} steady_fail_ns={} churn_cycle_ns={} control_cycle_ns={} \
             bound_before={bound_before} bound_after_first={bound_after} first_scanned={first_scanned} \
             steady_scans/10000={steady_scans} churn_scans/10000={churn_scans} touch_scans/300={touch_scans}",
            median(first),
            median(steady),
            median(churn),
            median(control)
        );
    }
}
