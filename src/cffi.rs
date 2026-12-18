#![cfg(feature = "preload")]
use crate::{arena, Kjmalloc};
use std::{
    alloc::{GlobalAlloc, Layout},
    ffi::c_void,
    ptr,
};

unsafe fn aligned(n: usize, a: usize) -> *mut c_void {
    Layout::from_size_align(n.max(1), a).map_or(ptr::null_mut(), |l| Kjmalloc.alloc(l).cast())
}

// Exported symbols. On Linux these are resolved by LD_PRELOAD. On macOS they
// are wired via __DATA,__interpose below (DYLD_INSERT_LIBRARIES).
#[no_mangle]
pub unsafe extern "C" fn kj_malloc(n: usize) -> *mut c_void {
    aligned(n, 16)
}
#[no_mangle]
pub unsafe extern "C" fn kj_free(p: *mut c_void) {
    if !p.is_null() {
        arena::free(p.cast())
    }
}
#[no_mangle]
pub unsafe extern "C" fn kj_realloc(p: *mut c_void, n: usize) -> *mut c_void {
    if p.is_null() {
        return kj_malloc(n);
    }
    if n == 0 {
        kj_free(p);
        return ptr::null_mut();
    }
    if arena::realloc_in_place(p.cast(), n) {
        return p;
    }
    let q = kj_malloc(n);
    if !q.is_null() {
        ptr::copy_nonoverlapping(p, q, n.min(arena::capacity(p.cast())));
        kj_free(p)
    }
    q
}
#[no_mangle]
pub unsafe extern "C" fn kj_calloc(n: usize, s: usize) -> *mut c_void {
    let Some(size) = n.checked_mul(s) else {
        return ptr::null_mut();
    };
    // Same fresh-memory memset skip as `alloc_zeroed`.
    Layout::from_size_align(size.max(1), 16)
        .map_or(ptr::null_mut(), |l| arena::alloc_zeroed(l).cast())
}
#[no_mangle]
pub unsafe extern "C" fn kj_posix_memalign(out: *mut *mut c_void, a: usize, n: usize) -> i32 {
    if !a.is_power_of_two() || a < std::mem::size_of::<usize>() {
        return libc::EINVAL;
    }
    let p = aligned(n, a);
    if p.is_null() {
        return libc::ENOMEM;
    }
    out.write(p);
    0
}
#[no_mangle]
pub unsafe extern "C" fn kj_malloc_size(p: *const c_void) -> usize {
    if p.is_null() { 0 } else { arena::capacity(p as *mut u8) }
}
#[no_mangle]
pub unsafe extern "C" fn kj_valloc(n: usize) -> *mut c_void {
    aligned(n, 4096)
}
#[no_mangle]
pub unsafe extern "C" fn kj_aligned_alloc(a: usize, n: usize) -> *mut c_void {
    aligned(n, a)
}

// On Linux just export the standard names directly (LD_PRELOAD finds them).
#[cfg(target_os = "linux")]
mod linux_exports {
    use super::*;
    #[no_mangle]
    pub unsafe extern "C" fn malloc(n: usize) -> *mut c_void { kj_malloc(n) }
    #[no_mangle]
    pub unsafe extern "C" fn free(p: *mut c_void) { kj_free(p) }
    #[no_mangle]
    pub unsafe extern "C" fn realloc(p: *mut c_void, n: usize) -> *mut c_void { kj_realloc(p, n) }
    #[no_mangle]
    pub unsafe extern "C" fn calloc(n: usize, s: usize) -> *mut c_void { kj_calloc(n, s) }
    #[no_mangle]
    pub unsafe extern "C" fn posix_memalign(o: *mut *mut c_void, a: usize, n: usize) -> i32 { kj_posix_memalign(o, a, n) }
    #[no_mangle]
    pub unsafe extern "C" fn aligned_alloc(a: usize, n: usize) -> *mut c_void { kj_aligned_alloc(a, n) }
}

// macOS interposers.
#[cfg(target_os = "macos")]
mod darwin_interpose {
    use super::*;
    extern "C" {
        fn malloc(n: usize) -> *mut c_void;
        fn free(p: *mut c_void);
        fn calloc(n: usize, s: usize) -> *mut c_void;
        fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
        fn posix_memalign(out: *mut *mut c_void, a: usize, n: usize) -> i32;
        fn malloc_size(p: *const c_void) -> usize;
        fn malloc_good_size(n: usize) -> usize;
        fn valloc(n: usize) -> *mut c_void;
        fn aligned_alloc(a: usize, n: usize) -> *mut c_void;
    }

    #[no_mangle]
    pub unsafe extern "C" fn kj_malloc_good_size(n: usize) -> usize {
        (n.max(1) + 15) & !15usize
    }

    #[repr(C)]
    pub struct Interpose {
        replacement: *const (),
        target: *const (),
    }
    unsafe impl Sync for Interpose {}

    #[used]
    #[link_section = "__DATA,__interpose"]
    pub static INTERPOSERS: [Interpose; 9] = [
        Interpose { replacement: kj_malloc as *const (), target: malloc as *const () },
        Interpose { replacement: kj_free as *const (), target: free as *const () },
        Interpose { replacement: kj_calloc as *const (), target: calloc as *const () },
        Interpose { replacement: kj_realloc as *const (), target: realloc as *const () },
        Interpose { replacement: kj_posix_memalign as *const (), target: posix_memalign as *const () },
        Interpose { replacement: kj_malloc_size as *const (), target: malloc_size as *const () },
        Interpose { replacement: kj_malloc_good_size as *const (), target: malloc_good_size as *const () },
        Interpose { replacement: kj_valloc as *const (), target: valloc as *const () },
        Interpose { replacement: kj_aligned_alloc as *const (), target: aligned_alloc as *const () },
    ];
}
