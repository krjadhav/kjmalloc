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
//! - `split_reuse`: free one touched 16 MiB block, then allocate 4,096
//!   live 2 KiB blocks (8 MiB live). 2 KiB is above the binned range,
//!   so every allocation searches the general free list, whose head is
//!   the freed 16 MiB block. If oversized blocks are consumed whole,
//!   only the first allocation lands inside the freed block and the
//!   rest come from other free blocks or fresh cursor memory; if they
//!   are split on reuse, all 4,096 are carved from it and the remainder
//!   stays free. Reports how many landed inside, the address span of
//!   the live blocks, and ns/alloc. The count/span are the
//!   fragmentation measurement; the timing only checks that splitting
//!   does not make the allocation path itself slower.
//! - `realloc_far_shrink`: 128 live 1 MiB blocks (larger than any block
//!   freed above, so they come from the cursor) each shrunk to 64 KiB,
//!   a 16x shrink. Reports ns/realloc and how many stayed at the same
//!   address: a moving shrink pays alloc + 64 KiB copy + free, a
//!   splitting shrink pays neither and returns the remainder to a free
//!   list. Afterwards 128 512 KiB allocations check that the returned
//!   space (split remainders, or the freed whole blocks if it moved) is
//!   reusable inside the original ranges without overlapping the shrunk
//!   blocks. Runs after `calloc_fresh` (whose no-large-free-block
//!   assumption it would break) and leaks its blocks; `split_reuse`
//!   is unaffected because its freed 16 MiB block goes to the head of
//!   the general list and every split remainder stays at the head.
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

        // --- realloc far shrink ---
        let (big_size, small_size, iters) = (1024 * 1024usize, 64 * 1024usize, 128usize);
        let mut blocks: Vec<*mut u8> = (0..iters)
            .map(|_| {
                let p = Kjmalloc.alloc(layout(big_size));
                assert!(!p.is_null());
                p.write_bytes(0x5a, small_size);
                p
            })
            .collect();
        let originals = blocks.clone();
        let start = Instant::now();
        for p in &mut blocks {
            *p = Kjmalloc.realloc(*p, layout(big_size), small_size);
            assert!(!p.is_null());
            checksum = checksum.wrapping_add(*p as u64);
        }
        println!(
            "realloc_far_shrink_ns_per_realloc={:.1}",
            start.elapsed().as_nanos() as f64 / iters as f64
        );
        let stayed = blocks
            .iter()
            .zip(&originals)
            .filter(|(p, o)| p == o)
            .count();
        println!("realloc_far_shrink_stayed={stayed}/{iters}");
        // Contents of every shrunk block must survive.
        assert!(blocks
            .iter()
            .all(|&p| (0..small_size).all(|j| *p.add(j) == 0x5a)));
        // The space the shrink returned must be reusable: 512 KiB
        // allocations land inside the original 1 MiB ranges and do not
        // overlap any live shrunk block.
        let reuse_size = 512 * 1024usize;
        let mut inside = 0usize;
        for _ in 0..iters {
            let p = Kjmalloc.alloc(layout(reuse_size));
            assert!(!p.is_null());
            *p = 0xa5;
            *p.add(reuse_size - 1) = 0xa5;
            checksum = checksum.wrapping_add(p as u64);
            if originals.iter().any(|&o| {
                (o as usize..o as usize + big_size).contains(&(p as usize))
                    && p as usize + reuse_size <= o as usize + big_size
            }) {
                inside += 1;
            }
            assert!(blocks.iter().all(|&q| {
                p as usize + reuse_size <= q as usize || q as usize + small_size <= p as usize
            }));
        }
        println!("realloc_far_shrink_reuse_inside={inside}/{iters}");
        // Leaked deliberately (see the scenario note above).

        // --- split oversized free blocks on reuse ---
        // Larger than any block freed above, so it comes from the
        // cursor; touched so its pages are resident, then freed to the
        // head of the general free list.
        let big_size = 16 * 1024 * 1024usize;
        let big = Kjmalloc.alloc(layout(big_size));
        assert!(!big.is_null());
        big.write_bytes(0x5a, big_size);
        Kjmalloc.dealloc(big, layout(big_size));
        let iters = 4_096usize;
        let mut smalls: Vec<*mut u8> = Vec::with_capacity(iters);
        let start = Instant::now();
        for _ in 0..iters {
            let p = Kjmalloc.alloc(layout(2048));
            assert!(!p.is_null());
            *p = 0xa5;
            *p.add(2047) = 0xa5;
            checksum = checksum.wrapping_add(p as u64);
            smalls.push(p);
        }
        println!(
            "split_reuse_ns_per_alloc={:.1}",
            start.elapsed().as_nanos() as f64 / iters as f64
        );
        let inside = smalls
            .iter()
            .filter(|&&p| (big as usize..big as usize + big_size).contains(&(p as usize)))
            .count();
        let lo = smalls.iter().map(|&p| p as usize).min().unwrap();
        let hi = smalls.iter().map(|&p| p as usize + 2048).max().unwrap();
        println!("split_reuse_inside={inside}/{iters}");
        println!("split_reuse_span_kib={}", (hi - lo) / 1024);
        // Contents of every live block must survive its neighbours'
        // allocations (a split writes a new header next to live data).
        assert!(smalls.iter().all(|&p| *p == 0xa5 && *p.add(2047) == 0xa5));
        for p in smalls {
            Kjmalloc.dealloc(p, layout(2048));
        }
    }
    println!("checksum={checksum:#x}");
}
