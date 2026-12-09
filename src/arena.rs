//! First-fit arena. Every mutation of the allocation cursor or free list
//! takes the same lock. Published mappings remain valid for the process.
//!
//! The lock is a raw spinlock, not `std::sync::Mutex`: std's Mutex lazily
//! heap-allocates its inner pthread mutex on first lock (OnceBox), so an
//! allocator built on it recurses into itself during runtime init and
//! overflows the stack before `main`.
use std::{
    alloc::Layout,
    cell::UnsafeCell,
    mem::size_of,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

const CHUNK: usize = 2 << 20;

struct Lock(AtomicBool);
impl Lock {
    fn lock(&self) -> Guard<'_> {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.0.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        Guard(self)
    }
}
struct Guard<'a>(&'a Lock);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0 .0.store(false, Ordering::Release);
    }
}
#[repr(C, align(16))]
struct Block {
    capacity: usize,
    next: *mut Block,
    #[cfg(debug_assertions)]
    magic: usize,
}

struct Arena {
    free: *mut Block,
    cursor: *mut u8,
    remaining: usize,
}
// The lock protects all pointers owned by the arena.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}
// UnsafeCell wrapper: an all-zero `static` would otherwise be constant-folded
// into read-only __TEXT,__const, and the first write would fault with SIGBUS.
struct SharedArena(UnsafeCell<Arena>);
unsafe impl Sync for SharedArena {}
static ARENA: SharedArena = SharedArena(UnsafeCell::new(Arena {
    free: ptr::null_mut(),
    cursor: ptr::null_mut(),
    remaining: 0,
}));
static LOCK: Lock = Lock(AtomicBool::new(false));

pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    let _guard = LOCK.lock();
    let arena = &mut *ARENA.0.get();
    let size = layout.size().max(1).next_multiple_of(16);
    let align = layout.align().max(16);
    let mut link = &raw mut arena.free;
    while !(*link).is_null() {
        let block = *link;
        let data = block.add(1).cast::<u8>();
        if (*block).capacity >= size && data.addr() % align == 0 {
            *link = (*block).next;
            return data;
        }
        link = &raw mut (*block).next;
    }
    let header = size_of::<Block>();
    let Some(need) = size
        .checked_add(header)
        .and_then(|n| n.checked_add(align - 1))
        .filter(|&n| n <= isize::MAX as usize)
    else {
        return ptr::null_mut();
    };
    if arena.remaining < need {
        let len = CHUNK.max(need);
        let base = libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        );
        if base == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        arena.cursor = base.cast();
        arena.remaining = len;
    }
    let offset = header + arena.cursor.add(header).align_offset(align);
    let data = arena.cursor.add(offset);
    let block = data.cast::<Block>().sub(1);
    block.write(Block {
        capacity: size,
        next: ptr::null_mut(),
        #[cfg(debug_assertions)]
        magic: 0x4b4a,
    });
    arena.cursor = data.add(size);
    arena.remaining -= offset + size;
    data
}

#[cfg(feature = "preload")]
pub unsafe fn capacity(p: *mut u8) -> usize {
    let block = p.cast::<Block>().sub(1);
    #[cfg(debug_assertions)]
    debug_assert_eq!((*block).magic, 0x4b4a);
    (*block).capacity
}
pub unsafe fn free(p: *mut u8) {
    let _guard = LOCK.lock();
    let arena = &mut *ARENA.0.get();
    let block = p.cast::<Block>().sub(1);
    (*block).next = arena.free;
    arena.free = block;
}
