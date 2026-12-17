//! An experimental heap allocator.
//! ```
//! #[global_allocator]
//! static HEAP: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
//! assert_eq!(vec![3u8; 16].len(), 16);
//! ```
mod arena;
mod cffi;
use std::alloc::{GlobalAlloc, Layout};
use std::ptr;

pub struct Kjmalloc;

unsafe impl GlobalAlloc for Kjmalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        arena::alloc(layout)
    }
    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        arena::free(p)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = self.alloc(layout);
        if !p.is_null() {
            p.write_bytes(0, layout.size());
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, old.align()) else {
            return ptr::null_mut();
        };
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
    #[test]
    fn alignment() {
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
    fn zeros() {
        unsafe {
            let l = Layout::new::<u64>();
            let p = Kjmalloc.alloc_zeroed(l);
            assert_eq!(p.cast::<u64>().read(), 0);
            Kjmalloc.dealloc(p, l);
        }
    }
}
