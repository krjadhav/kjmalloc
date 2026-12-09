use libc::c_void;
#[cfg(feature = "preload")]
use std::ptr;
// Calling the underlying zone avoids recursively resolving our own C exports.
#[cfg(target_os = "macos")]
mod native {
    use super::*;
    extern "C" {
        fn malloc_default_zone() -> *mut c_void;
        fn malloc_zone_from_ptr(p: *mut c_void) -> *mut c_void;
        fn malloc_zone_malloc(z: *mut c_void, n: usize) -> *mut c_void;
        fn malloc_zone_memalign(z: *mut c_void, a: usize, n: usize) -> *mut c_void;
        fn malloc_zone_free(z: *mut c_void, p: *mut c_void);
        fn malloc_zone_realloc(z: *mut c_void, p: *mut c_void, n: usize) -> *mut c_void;
    }
    pub unsafe fn native_alloc(n: usize) -> *mut c_void {
        malloc_zone_malloc(malloc_default_zone(), n)
    }
    pub unsafe fn native_aligned(n: usize, a: usize) -> *mut c_void {
        malloc_zone_memalign(malloc_default_zone(), a, n)
    }
    pub unsafe fn native_free(p: *mut c_void) {
        if !p.is_null() {
            malloc_zone_free(malloc_zone_from_ptr(p), p)
        }
    }
    pub unsafe fn native_realloc(p: *mut c_void, n: usize) -> *mut c_void {
        if p.is_null() {
            native_alloc(n)
        } else {
            malloc_zone_realloc(malloc_zone_from_ptr(p), p, n)
        }
    }
}
#[cfg(target_os = "linux")]
mod native {
    use super::*;
    extern "C" {
        #[link_name = "__libc_malloc"]
        pub fn native_alloc(n: usize) -> *mut c_void;
        #[link_name = "__libc_free"]
        pub fn native_free(p: *mut c_void);
        #[link_name = "__libc_realloc"]
        pub fn native_realloc(p: *mut c_void, n: usize) -> *mut c_void;
        fn __libc_memalign(a: usize, n: usize) -> *mut c_void;
    }
    pub unsafe fn native_aligned(n: usize, a: usize) -> *mut c_void {
        __libc_memalign(a, n)
    }
}
pub(crate) use native::*;
#[cfg(feature = "preload")]
mod exports {
    use super::*;
    #[no_mangle]
    pub unsafe extern "C" fn malloc(n: usize) -> *mut c_void {
        native_alloc(n)
    }
    #[no_mangle]
    pub unsafe extern "C" fn free(p: *mut c_void) {
        native_free(p)
    }
    #[no_mangle]
    pub unsafe extern "C" fn realloc(p: *mut c_void, n: usize) -> *mut c_void {
        native_realloc(p, n)
    }
    #[no_mangle]
    pub unsafe extern "C" fn calloc(n: usize, s: usize) -> *mut c_void {
        let Some(size) = n.checked_mul(s) else {
            return ptr::null_mut();
        };
        let p = malloc(size);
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
        let p = native_aligned(n, a);
        if p.is_null() {
            return libc::ENOMEM;
        }
        out.write(p);
        0
    }
}
