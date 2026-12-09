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
#[no_mangle]
pub unsafe extern "C" fn malloc(n: usize) -> *mut c_void {
    aligned(n, 16)
}
#[no_mangle]
pub unsafe extern "C" fn free(p: *mut c_void) {
    if !p.is_null() {
        arena::free(p.cast())
    }
}
#[no_mangle]
pub unsafe extern "C" fn realloc(p: *mut c_void, n: usize) -> *mut c_void {
    if p.is_null() {
        return malloc(n);
    }
    if n == 0 {
        free(p);
        return ptr::null_mut();
    }
    let q = malloc(n);
    if !q.is_null() {
        ptr::copy_nonoverlapping(p, q, n.min(arena::capacity(p.cast())));
        free(p)
    }
    q
}
#[no_mangle]
pub unsafe extern "C" fn calloc(n: usize, s: usize) -> *mut c_void {
    let Some(size) = n.checked_mul(s) else {
        return ptr::null_mut();
    };
    let p = malloc(size);
    // Recycled payloads need clearing even though fresh mmap pages are zeroed.
    if !p.is_null() {
        p.write_bytes(0, size)
    }
    p
}
#[no_mangle]
pub unsafe extern "C" fn posix_memalign(out: *mut *mut c_void, a: usize, n: usize) -> i32 {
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
