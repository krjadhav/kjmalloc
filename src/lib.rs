//! Use [violet] for fixed memory regions in VioletOS services.
//! On hosted targets, Kjmalloc obtains anonymous mappings from the OS.
//! ```
//! #[global_allocator]
//! static HEAP: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
//! assert_eq!(vec![3u8; 16].len(), 16);
//! ```
#![cfg_attr(target_os = "none", no_std)]
pub mod violet;

#[cfg(not(target_os = "none"))]
mod arena;
#[cfg(not(target_os = "none"))]
mod cffi;
#[cfg(not(target_os = "none"))]
use std::alloc::{GlobalAlloc, Layout};
#[cfg(not(target_os = "none"))]
use std::ptr;

#[cfg(not(target_os = "none"))]
pub struct Kjmalloc;

#[cfg(not(target_os = "none"))]
unsafe impl GlobalAlloc for Kjmalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        arena::alloc(layout)
    }
    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        arena::free(p)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        arena::alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, p: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, old.align()) else {
            return ptr::null_mut();
        };
        // `p` already satisfies `old.align()`, which is the new alignment.
        if arena::realloc_in_place(p, size) {
            return p;
        }
        let q = self.alloc(new);
        if !q.is_null() {
            ptr::copy_nonoverlapping(p, q, size.min(old.size()));
            self.dealloc(p, old);
        }
        q
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// Every test here drives the one process-global arena, and several
    /// assert on *which* free block an allocation reuses (exact pointer,
    /// split-remainder address range, capacity). Run in parallel, one
    /// test's multi-MiB split remainder lands on the head of the shared
    /// general free list and another test's first-fit allocation takes
    /// it, failing those assertions ~1 run in 6 (measured 8/50 parallel
    /// debug runs, 2026-12-24) even though the allocator behaved
    /// correctly. So the unit tests take this lock and run one at a
    /// time; concurrent allocation itself is covered by
    /// `tests/concurrent.rs`, which makes no reuse-identity assertions.
    /// Poison-tolerant: one test panicking must not fail the rest.
    /// `Kjmalloc` is not the global allocator in these tests, so std's
    /// `Mutex` cannot recurse into the arena (see `arena.rs`).
    static SERIAL: Mutex<()> = Mutex::new(());
    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn alignment() {
        let _serial = serial();
        unsafe {
            let l = Layout::from_size_align(31, 1024).unwrap();
            let p = Kjmalloc.alloc(l);
            assert!(!p.is_null());
            assert_eq!(p as usize % 1024, 0);
            Kjmalloc.dealloc(p, l);
        }
    }
    #[test]
    fn binned_reuse_keeps_live_blocks_intact() {
        let _serial = serial();
        // Free small blocks of several sizes in scrambled order, then
        // reallocate while neighbours stay live: reuse must not hand out
        // a live block or one too small for the request.
        unsafe {
            let sizes = [16usize, 64, 512, 32, 1024, 48, 2048];
            let mut blocks: Vec<(*mut u8, Layout)> = sizes
                .iter()
                .enumerate()
                .map(|(i, &size)| {
                    let layout = Layout::from_size_align(size, 16).unwrap();
                    let p = Kjmalloc.alloc(layout);
                    assert!(!p.is_null());
                    p.write_bytes(i as u8 + 1, size);
                    (p, layout)
                })
                .collect();
            // Free every other block; the rest must keep their pattern.
            for i in (0..blocks.len()).step_by(2) {
                Kjmalloc.dealloc(blocks[i].0, blocks[i].1);
            }
            for (i, &(p, layout)) in blocks.iter().enumerate().skip(1).step_by(2) {
                assert!((0..layout.size()).all(|j| *p.add(j) == i as u8 + 1));
            }
            // Reallocate the freed sizes (including an over-aligned small
            // request) and check alignment and non-overlap with live blocks.
            for i in (0..blocks.len()).step_by(2) {
                let layout = blocks[i].1;
                let p = Kjmalloc.alloc(layout);
                assert!(!p.is_null());
                assert_eq!(p as usize % 16, 0);
                p.write_bytes(0xf0, layout.size());
                blocks[i].0 = p;
            }
            let aligned = Layout::from_size_align(32, 256).unwrap();
            let p = Kjmalloc.alloc(aligned);
            assert!(!p.is_null());
            assert_eq!(p as usize % 256, 0);
            Kjmalloc.dealloc(p, aligned);
            for (i, &(p, layout)) in blocks.iter().enumerate().skip(1).step_by(2) {
                assert!((0..layout.size()).all(|j| *p.add(j) == i as u8 + 1));
            }
            for (p, layout) in blocks {
                Kjmalloc.dealloc(p, layout);
            }
        }
    }
    #[test]
    fn realloc_within_capacity_stays_in_place() {
        let _serial = serial();
        // Sizes above the binned range (and above every other test's
        // blocks) so the capacity is exactly the requested size, not a
        // larger reused block, regardless of test order.
        unsafe {
            // Over-aligned shrink stays put and keeps its alignment.
            let l = Layout::from_size_align(6000, 1024).unwrap();
            let p = Kjmalloc.alloc(l);
            assert!(!p.is_null());
            assert_eq!(p as usize % 1024, 0);
            let q = Kjmalloc.realloc(p, l, 3000);
            assert_eq!(q, p);
            Kjmalloc.dealloc(q, Layout::from_size_align(3000, 1024).unwrap());

            // Shrink, then regrow within the original capacity: same
            // pointer both times, contents preserved.
            let l = Layout::from_size_align(6000, 16).unwrap();
            let p = Kjmalloc.alloc(l);
            assert!(!p.is_null());
            for i in 0..6000 {
                *p.add(i) = (i % 251) as u8;
            }
            let q = Kjmalloc.realloc(p, l, 2000);
            assert_eq!(q, p);
            assert!((0..2000).all(|i| *q.add(i) == (i % 251) as u8));
            let r = Kjmalloc.realloc(q, Layout::from_size_align(2000, 16).unwrap(), 6000);
            assert_eq!(r, p);
            assert!((0..2000).all(|i| *r.add(i) == (i % 251) as u8));

            // Growing beyond capacity moves and copies.
            let s = Kjmalloc.realloc(r, l, 24000);
            assert!(!s.is_null());
            assert_ne!(s, p);
            assert!((0..6000).all(|i| *s.add(i) == (i % 251) as u8));
            Kjmalloc.dealloc(s, Layout::from_size_align(24000, 16).unwrap());

            // A far shrink (capacity over 4x the new size) stays in
            // place by splitting: same pointer, contents preserved,
            // and the remainder returns to a free list instead of
            // being pinned by the small allocation (covered directly
            // by `realloc_far_shrink_splits_in_place`).
            let l = Layout::from_size_align(16000, 16).unwrap();
            let p = Kjmalloc.alloc(l);
            assert!(!p.is_null());
            p.write_bytes(0x7e, 16000);
            let q = Kjmalloc.realloc(p, l, 2000);
            assert_eq!(q, p);
            assert!((0..2000).all(|i| *q.add(i) == 0x7e));
            Kjmalloc.dealloc(q, Layout::from_size_align(2000, 16).unwrap());
        }
    }
    #[test]
    fn zeros() {
        let _serial = serial();
        unsafe {
            let l = Layout::new::<u64>();
            let p = Kjmalloc.alloc_zeroed(l);
            assert_eq!(p.cast::<u64>().read(), 0);
            Kjmalloc.dealloc(p, l);
        }
    }
    #[test]
    fn alloc_zeroed_fresh_and_reused_dirty_blocks_are_zero() {
        let _serial = serial();
        // Sizes far above every other test's blocks, so no freed block
        // from another test can satisfy them: the first allocation must
        // come from fresh cursor memory, and the dirty block freed here
        // is the one `alloc_zeroed` reuses. The final blocks are
        // deliberately leaked: freeing a block this large would put it
        // at the head of the general free list, where another test's
        // allocation would take it and see the wrong capacity.
        unsafe {
            // Fresh: never handed out before, zero without a memset.
            let l = Layout::from_size_align(262_144, 16).unwrap();
            let p = Kjmalloc.alloc_zeroed(l);
            assert!(!p.is_null());
            assert!((0..262_144).all(|i| *p.add(i) == 0));

            // Reused: dirty every byte, free, and require the same
            // block back fully zeroed (the memset must not be skipped).
            let l = Layout::from_size_align(131_072, 16).unwrap();
            let p = Kjmalloc.alloc(l);
            assert!(!p.is_null());
            p.write_bytes(0xa5, 131_072);
            Kjmalloc.dealloc(p, l);
            let q = Kjmalloc.alloc_zeroed(l);
            assert_eq!(q, p);
            assert!((0..131_072).all(|i| *q.add(i) == 0));
        }
    }
    #[test]
    fn oversized_free_block_is_split_on_reuse() {
        let _serial = serial();
        // Far larger than every other test's blocks, so the freed block
        // is the only one that can satisfy the allocations below and
        // they must be carved from it ("inside the range" rather than
        // exact addresses, so the assertions do not encode first-fit
        // order or header size; tests are serialised by `serial()`
        // because a parallel test's split remainder on the shared
        // free-list head would otherwise be taken here). Without splitting,
        // the first 2 KiB allocation would consume the whole block and
        // the rest would land outside the range.
        unsafe {
            let big = Layout::from_size_align(4 * 1024 * 1024, 16).unwrap();
            let base = Kjmalloc.alloc(big);
            assert!(!base.is_null());
            Kjmalloc.dealloc(base, big);
            let in_range = |p: *mut u8, size: usize| {
                (base as usize..base as usize + big.size()).contains(&(p as usize))
                    && p as usize + size <= base as usize + big.size()
            };

            let small = Layout::from_size_align(2048, 16).unwrap();
            let p = Kjmalloc.alloc(small);
            assert!(!p.is_null() && in_range(p, 2048));
            assert_eq!(p as usize % 16, 0);
            p.write_bytes(0x11, 2048);

            // The split remainder is reusable immediately, does not
            // overlap the live front block, and writing it (and the
            // next split header beside it) leaves the front intact.
            let q = Kjmalloc.alloc(small);
            assert!(!q.is_null() && in_range(q, 2048));
            assert_eq!(q as usize % 16, 0);
            assert!(q as usize + 2048 <= p as usize || p as usize + 2048 <= q as usize);
            q.write_bytes(0x22, 2048);
            assert!((0..2048).all(|i| *p.add(i) == 0x11));
            assert!((0..2048).all(|i| *q.add(i) == 0x22));

            // The remainder also serves a large request, still inside
            // the original block, without disturbing the small ones.
            let large = Layout::from_size_align(512 * 1024, 16).unwrap();
            let r = Kjmalloc.alloc(large);
            assert!(!r.is_null() && in_range(r, 512 * 1024));
            r.write_bytes(0x33, 512 * 1024);
            assert!((0..2048).all(|i| *p.add(i) == 0x11));
            assert!((0..2048).all(|i| *q.add(i) == 0x22));

            // Consume the leftover remainder whole (3 MiB is over a
            // quarter of it, so it is not split again) and leak
            // everything: leaving a multi-MiB block on the general
            // free list would let another test's allocation take it
            // and see an unexpected capacity.
            let rest = Layout::from_size_align(3 * 1024 * 1024, 16).unwrap();
            let s = Kjmalloc.alloc(rest);
            assert!(!s.is_null());
        }
    }
    #[test]
    fn realloc_far_shrink_splits_in_place() {
        let _serial = serial();
        // Far larger than every other test's blocks, so the capacity is
        // exactly the requested size and the split remainder is the
        // only block that can serve the 1 MiB allocation below
        // ("inside the range" rather than an exact address, so the
        // assertions do not encode first-fit order or header size;
        // tests are serialised by `serial()` because a parallel test's
        // split remainder on the shared free-list head would otherwise
        // be taken here). Everything large is leaked:
        // freeing it would put a multi-MiB block on the general free
        // list where another test's allocation could take it and see
        // an unexpected capacity or address range.
        unsafe {
            let big = Layout::from_size_align(8 * 1024 * 1024, 16).unwrap();
            let base = Kjmalloc.alloc(big);
            assert!(!base.is_null());
            for i in 0..2048 {
                *base.add(i) = (i % 251) as u8;
            }

            // Far shrink (4096x): same pointer, contents intact, no copy.
            let q = Kjmalloc.realloc(base, big, 2048);
            assert_eq!(q, base);
            assert!((0..2048).all(|i| *q.add(i) == (i % 251) as u8));

            // The split remainder is reusable immediately, inside the
            // original range, 16-aligned, and does not overlap the
            // live shrunken block; writing it (and the next split
            // header beside it) leaves the shrunken block intact.
            let large = Layout::from_size_align(1024 * 1024, 16).unwrap();
            let r = Kjmalloc.alloc(large);
            assert!(!r.is_null());
            assert_eq!(r as usize % 16, 0);
            assert!(
                (base as usize..base as usize + big.size()).contains(&(r as usize))
                    && r as usize + large.size() <= base as usize + big.size()
            );
            assert!(r as usize + large.size() <= q as usize || q as usize + 2048 <= r as usize);
            r.write_bytes(0x44, large.size());
            assert!((0..2048).all(|i| *q.add(i) == (i % 251) as u8));

            // A second far shrink of the front block (2048 -> 256,
            // remainder goes to the general list) also stays put.
            let s = Kjmalloc.realloc(q, Layout::from_size_align(2048, 16).unwrap(), 256);
            assert_eq!(s, base);
            assert!((0..256).all(|i| *s.add(i) == (i % 251) as u8));

            // Regrowing beyond the shrunken capacity must move (the
            // remainder may be live) and copy the preserved bytes.
            let t = Kjmalloc.realloc(s, Layout::from_size_align(256, 16).unwrap(), 4096);
            assert!(!t.is_null());
            assert_ne!(t, base);
            assert!((0..256).all(|i| *t.add(i) == (i % 251) as u8));
        }
    }
}
