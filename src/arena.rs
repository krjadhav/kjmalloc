//! First-fit arena with size-segregated free lists for small blocks.
//! Freed blocks of at most `MAX_BINNED` bytes go on a list for their exact
//! capacity, so a small request checks bin heads (smallest sufficient
//! first) instead of walking past every unsuitable free block. Larger
//! blocks keep the single first-fit list, and a block at least 4x the
//! request is split on reuse so a small allocation does not pin a huge
//! freed block whole; a `realloc` shrink to under a quarter of the
//! capacity splits the live block the same way instead of moving.
//! Every mutation of the cursor or the free lists takes the same lock,
//! so this shortens the search under the lock but does not reduce lock
//! contention. Published mappings remain valid for the process.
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
            // Split a block at least 4x the request (the same bound
            // `realloc_in_place` uses for pinning waste): the front
            // `size` bytes are handed out and the remainder goes back
            // on a free list instead of being pinned by this
            // allocation. Capacity, `size` and the header are all
            // multiples of 16 and `data` is 16-aligned, so the
            // remainder's data is 16-aligned and its capacity a
            // multiple of 16; an over-aligned future request simply
            // skips it via the alignment check above, as with any
            // reused block. There is no coalescing, so splitting is
            // one-way — the 4x bound keeps near-fits whole, preserving
            // their capacity for a later large request or in-place
            // regrow. The remainder must hold a header plus the
            // minimum 16-byte capacity to be viable at all.
            let capacity = (*block).capacity;
            if capacity / 4 >= size && capacity - size >= size_of::<Block>() + 16 {
                split_off_remainder(arena, block, size);
            }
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

/// Shrink `block` to exactly `size` bytes of capacity and put the rest
/// back on a free list (its exact-size bin if small enough, else the
/// head of the general list). The caller holds the lock, `size` and the
/// block's capacity are multiples of 16, the block's data is 16-aligned,
/// and the remainder can hold a header plus the minimum 16-byte
/// capacity — so the remainder header at `data + size` and its data are
/// 16-aligned and its capacity is a multiple of 16. The header write
/// lands strictly beyond the front `size` bytes, so no byte the front
/// block's owner can still use is touched. An over-aligned future
/// request skips a remainder whose data is only 16-aligned via the
/// usual alignment check in `alloc_inner`.
unsafe fn split_off_remainder(arena: &mut Arena, block: *mut Block, size: usize) {
    let data = block.add(1).cast::<u8>();
    let rest = data.add(size).cast::<Block>();
    let rest_capacity = (*block).capacity - size - size_of::<Block>();
    debug_assert_eq!(rest_capacity % 16, 0);
    debug_assert!(rest_capacity >= 16);
    rest.write(Block {
        capacity: rest_capacity,
        next: ptr::null_mut(),
        #[cfg(debug_assertions)]
        magic: 0x4b4a,
    });
    (*block).capacity = size;
    if rest_capacity <= MAX_BINNED {
        let bin = &mut arena.bins[rest_capacity / 16];
        (*rest).next = *bin;
        *bin = rest;
    } else {
        (*rest).next = arena.free;
        arena.free = rest;
    }
}

pub unsafe fn capacity(p: *mut u8) -> usize {
    let block = p.cast::<Block>().sub(1);
    #[cfg(debug_assertions)]
    debug_assert_eq!((*block).magic, 0x4b4a);
    (*block).capacity
}
/// Whether `realloc(p, size)` can keep the existing block, doing the
/// bookkeeping if so. Three cases when the new size fits the capacity:
///
/// - Capacity at most 4x the new size: keep the block whole, as
///   before. The spare capacity stays available for an in-place
///   regrow, and `free` later bins the block by its full capacity.
///   No lock, no bookkeeping: capacity does not change.
/// - Far shrink (capacity over 4x): split the live block in place —
///   the front keeps exactly the rounded new size, the remainder goes
///   back on a free list via `split_off_remainder`, the same mechanism
///   as splitting an oversized free block on reuse. This avoids the
///   alloc + copy + free a moving shrink paid (copying the whole new
///   size, however large that still is: 1 MiB -> 64 KiB copied 64 KiB)
///   and keeps the pointer stable. The trade-off is the same one-way
///   fragmentation as reuse splitting (no coalescing): a later regrow
///   beyond the shrunken capacity moves, where a moved shrink's freed
///   large block might have served it whole. The 4x bound confines
///   that trade to shrinks that would otherwise pin at least 4x waste.
/// - Far shrink whose remainder could not hold a header plus the
///   minimum capacity: report false and let the caller move, as
///   before. (With the current header sizes the 4x bound already
///   implies a viable remainder; the check keeps that from being a
///   silent assumption.)
///
/// The split mutates the live block's capacity and a free list, so it
/// takes the arena lock; the other cases stay lock-free. That is safe
/// because realloc's contract gives the caller exclusive ownership of
/// `p` — no other thread may free, realloc or read the capacity of
/// this block concurrently — while other threads allocating/freeing
/// *other* blocks are serialised by the lock, so none can observe the
/// remainder before its header is fully written or take it while the
/// front block still claims the old capacity. The remainder header is
/// written beyond the rounded new size, so the bytes realloc must
/// preserve (the first `size`) are untouched, and `p`'s alignment is
/// unchanged. Afterwards `free` bins the front block by its shrunken
/// capacity, and a regrow beyond it correctly moves instead of
/// growing into a remainder that may now be live. The caller must keep
/// the original alignment, which realloc does by contract. Must not be
/// called with the arena lock held (no current caller does).
pub unsafe fn realloc_in_place(p: *mut u8, size: usize) -> bool {
    let capacity = capacity(p);
    if size > capacity {
        return false;
    }
    // size <= capacity, a multiple of 16, so this cannot overflow and
    // the rounded size is at most capacity.
    let need = size.max(1).next_multiple_of(16);
    if capacity <= need.saturating_mul(4) {
        return true;
    }
    if capacity - need < size_of::<Block>() + 16 {
        return false;
    }
    let _guard = LOCK.lock();
    let arena = &mut *ARENA.0.get();
    // Re-read under the lock: the split must use the capacity as it
    // stands now, not the lock-free snapshot above.
    let block = p.cast::<Block>().sub(1);
    debug_assert_eq!((*block).capacity, capacity);
    split_off_remainder(arena, block, need);
    true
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
