//! cargo run --release --example violet_metrics
//!
//! Synthetic Open Runtime pressure test. Reserve 59 MiB of a 64 MiB heap
//! for resident data. The remaining 5 MiB straddle the 4 MiB eviction
//! threshold. The timings include accounting and payload checks. Peak use
//! samples completed calls, so it excludes transient copies inside realloc.
//! All harness storage stays on the host stack or system heap.
use kjmalloc::violet::{HEAP, LOW_BYTES};
use std::alloc::{GlobalAlloc, Layout};
use std::time::Instant;

const MIB: usize = 1 << 20;
const POOL: usize = 64 * MIB;

#[derive(Default)]
struct Metrics {
    calls: usize,
    peak: usize,
    low: usize,
    failures: usize,
    in_place: usize,
}

impl Metrics {
    fn sample(&mut self, p: *mut u8) {
        let free = HEAP.free();
        self.calls += 1;
        self.peak = self.peak.max(POOL - free);
        self.low += usize::from(free < LOW_BYTES);
        self.failures += usize::from(p.is_null());
    }
}

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 8).unwrap()
}

// Replace a vector of 24-byte mapping records before dropping its predecessor.
// Interleave short-lived zeroed copy buffers of varying lengths.
unsafe fn churn(m: &mut Metrics) {
    let mut slots = [None; 256];
    let mut seed = 7u32;
    for step in 0..16384 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let index = (seed >> 24) as usize;
        let l = layout(24 * (1 + seed as usize % 336));
        let p = HEAP.alloc(l);
        m.sample(p);
        if !p.is_null() {
            p.write(index as u8);
            if let Some((old, old_layout)) = slots[index].replace((p, l)) {
                assert_eq!(old.read(), index as u8);
                HEAP.dealloc(old, old_layout);
            }
        }
        if step % 4 == 0 {
            let bytes = [1, 7, 4096, 131072][(step / 4) % 4];
            let buffer = Layout::from_size_align(bytes, 1).unwrap();
            let q = HEAP.alloc_zeroed(buffer);
            m.sample(q);
            if !q.is_null() {
                assert_eq!(q.read() | q.add(bytes - 1).read(), 0);
                q.write(0xff);
                HEAP.dealloc(q, buffer);
            }
        }
    }
    for (p, l) in slots.into_iter().flatten() {
        HEAP.dealloc(p, l);
    }
}

// A file vector doubles from 4 KiB to 4 MiB. Moving the last resize
// requires 6 MiB. On refusal the old allocation must remain usable.
unsafe fn growth(m: &mut Metrics) {
    for _ in 0..64 {
        let mut l = layout(4096);
        let mut p = HEAP.alloc(l);
        m.sample(p);
        if p.is_null() {
            continue;
        }
        p.write(0xab);
        while l.size() < 4 * MIB {
            let size = l.size() * 2;
            let q = HEAP.realloc(p, l, size);
            m.sample(q);
            if q.is_null() {
                break;
            }
            m.in_place += usize::from(q == p);
            p = q;
            l = layout(size);
        }
        assert_eq!(p.read(), 0xab);
        HEAP.dealloc(p, l);
    }
}

fn run(name: &str, workload: unsafe fn(&mut Metrics)) {
    let available = HEAP.free();
    let mut times = [0; 7];
    let mut m = Metrics::default();
    for time in &mut times {
        m = Metrics::default();
        let start = Instant::now();
        unsafe { workload(&mut m) };
        *time = start.elapsed().as_nanos();
        assert_eq!(HEAP.stats(), (1, available));
        assert_eq!(HEAP.free(), available);
    }
    times.sort_unstable();
    println!(
        "{name}: median_ns={} calls={} peak_bytes={} below_threshold={} failures={} in_place={}",
        times[3], m.calls, m.peak, m.low, m.failures, m.in_place
    );
}

fn main() {
    let mut pool = vec![0u128; POOL / 16];
    // The pool lives until reset, and only HEAP accesses it in between.
    unsafe {
        HEAP.add(pool.as_mut_ptr() as usize, POOL);
        assert_eq!(HEAP.total(), POOL);
        let resident = layout(59 * MIB);
        let pinned = HEAP.alloc(resident);
        assert!(!pinned.is_null());
        run("churn", churn);
        run("growth", growth);
        HEAP.dealloc(pinned, resident);
        assert_eq!(HEAP.stats(), (1, POOL));
        assert_eq!(HEAP.free(), POOL);
        HEAP.reset();
    }
}
