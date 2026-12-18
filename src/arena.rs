//! First-fit arena with size-segregated free lists for small blocks.
//! Freed blocks of at most `MAX_BINNED` bytes go on a list for their exact
//! capacity, so a small request checks bin heads (smallest sufficient
//! first) instead of walking past every unsuitable free block. Larger
//! blocks keep the single first-fit list. Every mutation of the cursor or
//! the free lists takes the same lock, so this shortens the search under
//! the lock but does not reduce lock contention. Published mappings remain
//! valid for the process.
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
/// Capacities are multiples of 16, so bin `capacity / 16` holds exactly the
/// blocks of that capacity. Bin 0 is unused (minimum capacity is 16).
const MAX_BINNED: usize = 1024;
const BINS: usize = MAX_BINNED / 16 + 1;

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
    bins: [*mut Block; BINS],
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
    bins: [ptr::null_mut(); BINS],
    cursor: ptr::null_mut(),
    remaining: 0,
}));
static LOCK: Lock = Lock(AtomicBool::new(false));

pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    alloc_inner(layout).0
}

/// `alloc`, but the returned memory is zeroed. A block reused from a bin
/// or the general free list may hold a previous owner's bytes, so it is
/// memset. A block carved from the cursor is not: cursor memory comes
/// from anonymous private `mmap` (kernel-zeroed), the cursor only ever
/// advances within a mapping, and an abandoned chunk tail is never
/// revisited, so cursor memory has never been handed out or written.
/// Skipping the memset also defers the page faults to first touch,
/// which is the point of large `calloc`s.
pub unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
    let (p, fresh) = alloc_inner(layout);
    if !p.is_null() && !fresh {
        p.write_bytes(0, layout.size());
    }
    p
}

/// Returns the block and whether it is fresh cursor memory (see
/// `alloc_zeroed`) as opposed to a reused free block.
unsafe fn alloc_inner(layout: Layout) -> (*mut u8, bool) {
    let _guard = LOCK.lock();
    let arena = &mut *ARENA.0.get();
    let size = layout.size().max(1).next_multiple_of(16);
    let align = layout.align().max(16);
    if size <= MAX_BINNED {
        // Smallest sufficient bin first. A head block with the wrong
        // alignment for an over-aligned request is left in place; the
        // request falls through to larger bins, the general list, or the
        // cursor.
        for bin in &mut arena.bins[size / 16..] {
            let block = *bin;
            if !block.is_null() {
                let data = block.add(1).cast::<u8>();
                if data.addr() % align == 0 {
                    *bin = (*block).next;
                    return (data, false);
                }
            }
        }
    }
    let mut link = &raw mut arena.free;
    while !(*link).is_null() {
        let block = *link;
        let data = block.add(1).cast::<u8>();
        if (*block).capacity >= size && data.addr() % align == 0 {
            *link = (*block).next;
            return (data, false);
        }
        link = &raw mut (*block).next;
    }
    let header = size_of::<Block>();
    let Some(need) = size
        .checked_add(header)
        .and_then(|n| n.checked_add(align - 1))
        .filter(|&n| n <= isize::MAX as usize)
    else {
        return (ptr::null_mut(), false);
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
            return (ptr::null_mut(), false);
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
    (data, true)
}

pub unsafe fn capacity(p: *mut u8) -> usize {
    let block = p.cast::<Block>().sub(1);
    #[cfg(debug_assertions)]
    debug_assert_eq!((*block).magic, 0x4b4a);
    (*block).capacity
}
/// Whether `realloc(p, size)` can keep the existing block: the new size
/// fits the block's capacity and the capacity is at most 4x the new size.
/// The bound is the fragmentation trade-off: without splitting, an
/// in-place shrink pins the whole block, so a far shrink (say 8192 -> 16)
/// moves instead and returns the large block to the free list, at the
/// cost of one copy of the small new size. Capacity never changes while
/// a block is live, so this needs no lock and no bookkeeping update;
/// `free` later bins the block by its (unchanged) capacity. The caller
/// must keep the original alignment, which realloc does by contract.
pub unsafe fn realloc_in_place(p: *mut u8, size: usize) -> bool {
    let capacity = capacity(p);
    if size > capacity {
        return false;
    }
    // size <= capacity, a multiple of 16, so this cannot overflow and
    // the rounded size is at most capacity.
    let need = size.max(1).next_multiple_of(16);
    capacity <= need.saturating_mul(4)
}
pub unsafe fn free(p: *mut u8) {
    let _guard = LOCK.lock();
    let arena = &mut *ARENA.0.get();
    let block = p.cast::<Block>().sub(1);
    let capacity = (*block).capacity;
    debug_assert_eq!(capacity % 16, 0);
    if capacity <= MAX_BINNED {
        let bin = &mut arena.bins[capacity / 16];
        (*block).next = *bin;
        *bin = block;
    } else {
        (*block).next = arena.free;
        arena.free = block;
    }
}
