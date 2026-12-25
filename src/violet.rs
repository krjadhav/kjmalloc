//! Fixed-region heap for VioletOS. This file also works as a standalone
//! Rust 2021 module in services built directly with rustc.
//!
//! On bare metal, include this module as `heap` in place of the existing
//! global allocator. Call `heap::HEAP.add(base, len)` with the boot region
//! before constructing any collections. Add pool pages as they become
//! available. After a fault, stop all users before resetting and reseeding.
//!
//! Regions can contain dirty bytes. The default `alloc_zeroed` clears them.
//! The heap takes a spin lock. Never re-enter it from an interrupt.

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    mem::size_of,
    ptr::{self, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};

/// Runtime threshold for reclaiming cached apps.
pub const LOW_BYTES: usize = 4 << 20;

/// Service heap. Hosted programs keep their own global allocator.
#[cfg_attr(target_os = "none", global_allocator)]
pub static HEAP: Heap = Heap::new();

const ALIGN: usize = 8;
// One word of header. The payload length comes from the Layout the
// GlobalAlloc contract hands back on dealloc/realloc, so the header
// only records how much absorbed fragment sits on each side of the
// payload: a prefix or tail of at least MIN would have stayed a free
// block instead, so both deltas are below MIN and pack into one word.
// That halves the old two-word {start, end} header, which is the whole
// overhead on the small objects a 1 MiB service heap mostly holds.
const HEADER: usize = size_of::<usize>();
const MIN: usize = HEADER + ALIGN;

// Both records live in the region. Addresses are exposed by the caller
// of add. All extents are half-open and aligned to ALIGN.
struct Free {
    end: usize,
    next: *mut Free,
}

struct Allocation {
    start: usize,
    end: usize,
}

// Payload bytes an extent reserves for a request: rounded up to ALIGN,
// with a floor of ALIGN so even a zero-size request owns a full MIN
// extent that can later hold a free-list node.
fn payload(size: usize) -> usize {
    size.next_multiple_of(ALIGN).max(ALIGN)
}

impl Allocation {
    // Pack the absorbed prefix/tail lengths into the word before `user`.
    // `size` is the request size the caller will hand back in its Layout.
    unsafe fn encode(self, user: usize, size: usize) {
        let prefix = user - HEADER - self.start;
        let tail = self.end - (user + payload(size));
        debug_assert!(prefix < MIN && tail < MIN);
        ((user - HEADER) as *mut usize).write(prefix | tail << 8);
    }

    // Recover the extent from the packed word and the caller's Layout.
    unsafe fn decode(p: *mut u8, layout: Layout) -> Self {
        let user = p.addr();
        let word = ((user - HEADER) as *const usize).read();
        Self {
            start: user - HEADER - (word & 0xff),
            end: user + payload(layout.size()) + ((word >> 8) & 0xff),
        }
    }
}

struct State {
    head: *mut Free,
    total: usize,
    free: usize,
    blocks: usize,
}

/// A first-fit heap that coalesces adjacent free ranges.
pub struct Heap {
    busy: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: All state and free nodes are protected by busy except during
// exclusive restart. Live allocations are owned by GlobalAlloc callers.
unsafe impl Sync for Heap {}
unsafe impl Send for Heap {}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Heap {
    /// Create an empty heap.
    pub const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            state: UnsafeCell::new(State::EMPTY),
        }
    }

    // Only internal, non-panicking bookkeeping runs under this lock.
    fn locked<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        while self.busy.swap(true, Ordering::Acquire) {
            while self.busy.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
        }
        // SAFETY: The lock grants exclusive access until release.
        let result = f(unsafe { &mut *self.state.get() });
        self.busy.store(false, Ordering::Release);
        result
    }

    /// Donate a region. Discard unaligned edges and ignore unusable ranges.
    ///
    /// # Safety
    /// Provide exclusive writable memory at an exposed, nonzero address
    /// until reset or heap retirement. Regions must be disjoint. Adjacent
    /// regions must be valid as one contiguous allocation when combined.
    pub unsafe fn add(&self, start: usize, len: usize) {
        let Some(end) = start.checked_add(len).map(|n| n & !(ALIGN - 1)) else {
            return;
        };
        let Some(start) = start.checked_next_multiple_of(ALIGN) else {
            return;
        };
        if start != 0 && end.saturating_sub(start) >= MIN {
            self.locked(|s| {
                s.total += end - start;
                s.insert(start, end);
            });
        }
    }

    /// Forget all regions, including a lock abandoned by a faulted process.
    ///
    /// # Safety
    /// All previous users must have stopped. Ensure exclusive access during
    /// reset and never touch or deallocate an old allocation afterwards.
    pub unsafe fn reset(&self) {
        self.state.get().write(State::EMPTY);
        self.busy.store(false, Ordering::Release);
    }

    /// Usable bytes donated since reset.
    pub fn total(&self) -> usize {
        self.locked(|s| s.total)
    }

    /// Free bytes including space occupied by free list nodes.
    pub fn free(&self) -> usize {
        self.locked(|s| s.free)
    }

    /// Number of free ranges and free bytes in one constant-time snapshot.
    pub fn stats(&self) -> (usize, usize) {
        self.locked(|s| (s.blocks, s.free))
    }
}

impl State {
    const EMPTY: Self = Self {
        head: null_mut(),
        total: 0,
        free: 0,
        blocks: 0,
    };

    // Caller holds the lock and returns a disjoint interval of at least MIN.
    unsafe fn insert(&mut self, start: usize, mut end: usize) {
        self.free += end - start;
        let mut prev: *mut Free = null_mut();
        let mut next = self.head;
        while !next.is_null() && (next as usize) < start {
            prev = next;
            next = (*next).next;
        }
        if end == next as usize {
            end = (*next).end;
            next = (*next).next;
            self.blocks -= 1;
        }
        if !prev.is_null() && (*prev).end == start {
            (*prev).end = end;
            (*prev).next = next;
        } else {
            let node = start as *mut Free;
            node.write(Free { end, next });
            if prev.is_null() {
                self.head = node;
            } else {
                (*prev).next = node;
            }
            self.blocks += 1;
        }
    }

    // Replace the first fitting node with its surviving pieces directly.
    // Tiny fragments stay in the allocation until deallocation.
    unsafe fn take(&mut self, layout: Layout) -> Option<*mut u8> {
        let size = payload(layout.size());
        let align = layout.align().max(ALIGN);
        let mut link = &raw mut self.head;
        while !(*link).is_null() {
            let node = *link;
            let base = node as usize;
            let limit = (*node).end;
            let first = base + HEADER;
            // Layout bounds size and alignment by isize::MAX, so the
            // sum fits usize even when the aligned address would wrap.
            let padding = first.wrapping_neg() & (align - 1);
            if limit - first < size + padding {
                link = &raw mut (*node).next;
                continue;
            }
            let user = first + padding;
            let mut end = user + size;
            let mut start = user - HEADER;
            let mut next = (*node).next;
            if limit - end >= MIN {
                let tail = end as *mut Free;
                tail.write(Free { end: limit, next });
                next = tail;
                self.blocks += 1;
            } else {
                end = limit;
            }
            if start - base >= MIN {
                node.write(Free { end: start, next });
            } else {
                start = base;
                *link = next;
                self.blocks -= 1;
            }
            self.free -= end - start;
            Allocation { start, end }.encode(user, layout.size());
            return Some(user as *mut u8);
        }
        None
    }

    // The live header belongs exclusively to this caller. On a failed
    // growth leave both the header and the adjacent free range untouched.
    unsafe fn resize(&mut self, allocation: &mut Allocation, end: usize) -> bool {
        let old = allocation.end;
        if end <= old {
            if old - end >= MIN {
                allocation.end = end;
                self.insert(end, old);
            }
            return true;
        }

        let mut link = &raw mut self.head;
        while !(*link).is_null() && (*link as usize) < old {
            link = &raw mut (**link).next;
        }
        let node = *link;
        if node as usize != old || (*node).end < end {
            return false;
        }
        let Free { end: limit, next } = node.read();
        if limit - end >= MIN {
            let tail = end as *mut Free;
            tail.write(Free { end: limit, next });
            *link = tail;
            allocation.end = end;
        } else {
            *link = next;
            self.blocks -= 1;
            allocation.end = limit;
        }
        self.free -= allocation.end - old;
        true
    }
}

// SAFETY: take removes the entire recorded extent under the lock before
// handing it out. Only its owner can return that extent to the list.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.locked(|s| s.take(layout)).unwrap_or(null_mut())
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let extent = Allocation::decode(p, layout);
        self.locked(|s| s.insert(extent.start, extent.end));
    }

    unsafe fn realloc(&self, p: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let Ok(layout) = Layout::from_size_align(size, old.align()) else {
            return null_mut();
        };
        let mut extent = Allocation::decode(p, old);
        if let Some(end) = p.addr().checked_add(payload(size)) {
            if self.locked(|s| s.resize(&mut extent, end)) {
                extent.encode(p.addr(), size);
                return p;
            }
        }
        // Shrinks always succeed above. Copy the old payload outside the lock.
        let q = self.alloc(layout);
        if !q.is_null() {
            ptr::copy_nonoverlapping(p, q, old.size());
            self.dealloc(p, old);
        }
        q
    }
}
