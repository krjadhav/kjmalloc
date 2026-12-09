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
    fn zeros() {
        unsafe {
            let l = Layout::new::<u64>();
            let p = Kjmalloc.alloc_zeroed(l);
            assert_eq!(p.cast::<u64>().read(), 0);
            Kjmalloc.dealloc(p, l);
        }
    }
}
