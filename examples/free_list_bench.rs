//! Microbenchmarks for free-list search cost. Run with:
//!   cargo run --release --example free_list_bench
//!
//! Uses `Kjmalloc` directly (not as the global allocator) so the
//! bookkeeping `Vec`s use the system allocator and do not pollute the arena.
//!
//! Two scenarios:
//! - `churn`: a ring of 1,024 live blocks, sizes 16..=512, repeatedly
//!   allocate a replacement and free the old block. The free list stays
//!   short and a fit is usually near the head.
//! - `buried`: 2,048 free 512-byte blocks buried under 8,192 free
//!   16..=64-byte blocks, then allocate 512 bytes 2,048 times. This
//!   isolates the cost of walking past unsuitable free blocks; it is a
//!   search-cost measurement, not a claim about general throughput.
//! - `realloc_small` / `realloc_large`: one block repeatedly shrunk and
//!   regrown within its original capacity (512<->128 and 8192<->4096).
//!   Every realloc could be satisfied in place; the cost measured is
//!   whatever the allocator does instead (alloc + copy + free, or not).
//! - `calloc_reused`: `alloc_zeroed` 4 KiB, dirty the ends, free, repeat.
//!   The same block is reused, so it must be re-zeroed every time.
//! - `calloc_fresh`: `alloc_zeroed` 64 KiB 1,024 times without freeing.
//!   No earlier scenario frees a block that large, so every allocation
//!   comes from fresh mmap-backed cursor memory (already zero). The
//!   data is not touched inside the timed loop, so this measures the
//!   cost `alloc_zeroed` itself pays (memset + page faults), not the
//!   deferred fault cost when the caller first touches the memory.
use kjmalloc::Kjmalloc;
use std::alloc::{GlobalAlloc, Layout};
use std::time::Instant;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size, 16).unwrap()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn size(&mut self, lo: usize, hi: usize) -> usize {
        lo + (self.next() as usize % (hi - lo + 1))
    }
}

fn main() {
    let mut checksum: u64 = 0;
    unsafe {
        // --- churn ---
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut ring: Vec<(*mut u8, usize)> = (0..1024)
            .map(|_| {
                let size = rng.size(16, 512);
                let p = Kjmalloc.alloc(layout(size));
                assert!(!p.is_null());
                (p, size)
            })
            .collect();
        let iters = 200_000usize;
        let start = Instant::now();
        for i in 0..iters {
            let slot = i % ring.len();
            let size = rng.size(16, 512);
            let p = Kjmalloc.alloc(layout(size));
            assert!(!p.is_null());
            p.write(i as u8);
            checksum = checksum.wrapping_add(p as u64 ^ size as u64);
            let (old, old_size) = ring[slot];
            Kjmalloc.dealloc(old, layout(old_size));
            ring[slot] = (p, size);
        }
        let churn = start.elapsed();
        for (p, size) in ring {
            Kjmalloc.dealloc(p, layout(size));
        }
        println!(
            "churn_ns_per_op={:.1}",
            churn.as_nanos() as f64 / iters as f64
        );

        // --- buried ---
        let smalls: Vec<(*mut u8, usize)> = (0..8192)
            .map(|i| {
                let size = 16 + (i % 4) * 16;
                let p = Kjmalloc.alloc(layout(size));
                assert!(!p.is_null());
                (p, size)
            })
            .collect();
        let larges: Vec<*mut u8> = (0..2048)
            .map(|_| {
                let p = Kjmalloc.alloc(layout(512));
                assert!(!p.is_null());
                p
            })
            .collect();
        // Free larges first, then smalls, so the small blocks sit on top
        // of (are searched before) every block that can satisfy 512 bytes.
        for p in &larges {
            Kjmalloc.dealloc(*p, layout(512));
        }
        for (p, size) in &smalls {
            Kjmalloc.dealloc(*p, layout(*size));
        }
        let start = Instant::now();
        let mut got = Vec::with_capacity(larges.len());
        for _ in 0..larges.len() {
            let p = Kjmalloc.alloc(layout(512));
            assert!(!p.is_null());
            p.write(0xa5);
            checksum = checksum.wrapping_add(p as u64);
            got.push(p);
        }
        let buried = start.elapsed();
        println!(
            "buried_ns_per_alloc={:.1}",
            buried.as_nanos() as f64 / larges.len() as f64
        );
        for p in got {
            Kjmalloc.dealloc(p, layout(512));
        }

        // --- realloc within capacity ---
        // Shrink then regrow one block; the regrown size never exceeds
        // the capacity of the original allocation.
        for (name, big, small, iters) in [
            ("realloc_small", 512usize, 128usize, 200_000usize),
            ("realloc_large", 8192, 4096, 50_000),
        ] {
            let mut p = Kjmalloc.alloc(layout(big));
            assert!(!p.is_null());
            p.write_bytes(0x5a, big);
            let start = Instant::now();
            for _ in 0..iters {
                p = Kjmalloc.realloc(p, layout(big), small);
                assert!(!p.is_null());
                assert_eq!(*p, 0x5a);
                p = Kjmalloc.realloc(p, layout(small), big);
                assert!(!p.is_null());
                checksum = checksum.wrapping_add(p as u64);
            }
            let elapsed = start.elapsed();
            println!(
                "{name}_ns_per_realloc={:.1}",
                elapsed.as_nanos() as f64 / (2 * iters) as f64
            );
            Kjmalloc.dealloc(p, layout(big));
        }

        // --- calloc / alloc_zeroed ---
        // Reused: one 4 KiB block cycled through free; it is dirty on
        // every reuse and must come back zeroed.
        let iters = 50_000usize;
        let start = Instant::now();
        for _ in 0..iters {
            let p = Kjmalloc.alloc_zeroed(layout(4096));
            assert!(!p.is_null());
            assert_eq!(*p, 0);
            assert_eq!(*p.add(4095), 0);
            *p = 0xa5;
            *p.add(4095) = 0xa5;
            checksum = checksum.wrapping_add(p as u64);
            Kjmalloc.dealloc(p, layout(4096));
        }
        println!(
            "calloc_reused_ns_per_op={:.1}",
            start.elapsed().as_nanos() as f64 / iters as f64
        );

        // Fresh: 64 KiB blocks, never freed during the loop, larger
        // than any block freed above, so none can be a reuse.
        let iters = 1_024usize;
        let mut fresh: Vec<*mut u8> = Vec::with_capacity(iters);
        let start = Instant::now();
        for _ in 0..iters {
            let p = Kjmalloc.alloc_zeroed(layout(65_536));
            assert!(!p.is_null());
            checksum = checksum.wrapping_add(p as u64);
            fresh.push(p);
        }
        println!(
            "calloc_fresh_ns_per_op={:.1}",
            start.elapsed().as_nanos() as f64 / iters as f64
        );
        // Verify (outside the timed loop) that fresh blocks are zero.
        for &p in &fresh {
            assert!((0..65_536).all(|j| *p.add(j) == 0));
        }
        for p in fresh {
            Kjmalloc.dealloc(p, layout(65_536));
        }
    }
    println!("checksum={checksum:#x}");
}
