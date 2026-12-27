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
const HEADER: usize = size_of::<Allocation>();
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

struct State {
    head: *mut Free,
    total: usize,
    free: usize,
    blocks: usize,
    // Upper bound on the largest free extent: never below the true
    // maximum, so a request needing more than this fails without a scan.
    // It may overestimate after the largest extent is carved; a scan that
    // walks the whole list (a failed allocation, or one served by the
    // last block) refreshes it to the exact maximum. `max_exact` records
    // whether it is currently exact, in which case `max_start` is the
    // start of a largest extent (0 when there is none) and operations
    // that leave that extent alone preserve exactness.
    max_len: usize,
    max_start: usize,
    max_exact: bool,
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

    /// Upper bound on the largest single free range, in constant time.
    ///
    /// The bound never underestimates: a request whose size alone exceeds
    /// it cannot fit in any free range and fails without scanning the
    /// list, so callers under pool pressure can decide to reclaim or
    /// degrade before trying. It may overestimate after the largest
    /// range is partly carved, until a scan refreshes it; it is exact
    /// after a failed allocation. It is not a promise that a request
    /// under the bound fits: header and alignment padding still apply.
    pub fn largest_free_at_most(&self) -> usize {
        self.locked(|s| s.max_len)
    }
}

impl State {
    const EMPTY: Self = Self {
        head: null_mut(),
        total: 0,
        free: 0,
        blocks: 0,
        max_len: 0,
        max_start: 0,
        max_exact: true,
    };

    // Record an extent seen by a whole-list scan as a candidate maximum.
    fn note_max(&mut self, start: usize, len: usize) {
        if len > self.max_len {
            self.max_len = len;
            self.max_start = start;
        }
    }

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
        let merged = if !prev.is_null() && (*prev).end == start {
            (*prev).end = end;
            (*prev).next = next;
            prev as usize
        } else {
            let node = start as *mut Free;
            node.write(Free { end, next });
            if prev.is_null() {
                self.head = node;
            } else {
                (*prev).next = node;
            }
            self.blocks += 1;
            start
        };
        // A merged extent at least the old bound is the exact maximum:
        // every other extent was at most the bound. A smaller merged
        // extent cannot have consumed a largest extent (merging only
        // grows it), so exactness and the bound both survive.
        if end - merged >= self.max_len {
            self.max_len = end - merged;
            self.max_start = merged;
            self.max_exact = true;
        }
    }

    // Replace the first fitting node with its surviving pieces directly.
    // Tiny fragments stay in the allocation until deallocation.
    unsafe fn take(&mut self, layout: Layout) -> Option<*mut u8> {
        let size = layout.size().next_multiple_of(ALIGN);
        let align = layout.align().max(ALIGN);
        // Fitting needs size + header + padding inside one extent, and
        // padding is never negative, so this rejects only requests no
        // extent could serve. It never rejects a servable request.
        if size + HEADER > self.max_len {
            return None;
        }
        let mut link = &raw mut self.head;
        // Largest extent skipped so far; a whole-list scan refreshes the
        // bound from these plus any surviving pieces of the carved block.
        let (mut seen_len, mut seen_start) = (0, 0);
        while !(*link).is_null() {
            let node = *link;
            let base = node as usize;
            let limit = (*node).end;
            let first = base + HEADER;
            // Layout bounds size and alignment by isize::MAX, so the
            // sum fits usize even when the aligned address would wrap.
            let padding = first.wrapping_neg() & (align - 1);
            if limit - first < size + padding {
                if limit - base > seen_len {
                    seen_len = limit - base;
                    seen_start = base;
                }
                link = &raw mut (*node).next;
                continue;
            }
            let last = (*node).next.is_null();
            let user = first + padding;
            let mut end = user + size;
            let mut start = user - HEADER;
            let mut next = (*node).next;
            let mut tail_len = 0;
            if limit - end >= MIN {
                let tail = end as *mut Free;
                tail.write(Free { end: limit, next });
                next = tail;
                tail_len = limit - end;
                self.blocks += 1;
            } else {
                end = limit;
            }
            let mut prefix_len = 0;
            if start - base >= MIN {
                node.write(Free { end: start, next });
                prefix_len = start - base;
            } else {
                start = base;
                *link = next;
                self.blocks -= 1;
            }
            if last {
                // Every extent was seen: the exact maximum is the best
                // skipped extent or surviving piece of the carved block.
                self.max_len = seen_len;
                self.max_start = seen_start;
                self.note_max(base, prefix_len);
                self.note_max(end, tail_len);
                self.max_exact = true;
            } else if !(self.max_exact && base != self.max_start) {
                // Carving a non-largest extent leaves an exact maximum
                // untouched; anything else may have shrunk the largest
                // extent, so the bound stays but stops being exact.
                self.max_exact = false;
            }
            self.free -= end - start;
            ((user - HEADER) as *mut Allocation).write(Allocation { start, end });
            return Some(user as *mut u8);
        }
        // The scan saw every extent and none fit: refresh to exact, so
        // the next oversized request fails above without scanning. A
        // request that only fails on alignment padding still rescans,
        // because its size alone is under the bound.
        self.max_len = seen_len;
        self.max_start = seen_start;
        self.max_exact = true;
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
        let (mut seen_len, mut seen_start) = (0, 0);
        while !(*link).is_null() && (*link as usize) < old {
            let base = *link as usize;
            if (**link).end - base > seen_len {
                seen_len = (**link).end - base;
                seen_start = base;
            }
            link = &raw mut (**link).next;
        }
        let node = *link;
        if node as usize != old || (*node).end < end {
            return false;
        }
        let Free { end: limit, next } = node.read();
        let mut tail_len = 0;
        if limit - end >= MIN {
            let tail = end as *mut Free;
            tail.write(Free { end: limit, next });
            *link = tail;
            tail_len = limit - end;
            allocation.end = end;
        } else {
            *link = next;
            self.blocks -= 1;
            allocation.end = limit;
        }
        if next.is_null() {
            // Every extent was seen, as in take's whole-list scan.
            self.max_len = seen_len;
            self.max_start = seen_start;
            self.note_max(end, tail_len);
            self.max_exact = true;
        } else if !(self.max_exact && old != self.max_start) {
            self.max_exact = false;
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

    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        let extent = p.cast::<Allocation>().sub(1).read();
        self.locked(|s| s.insert(extent.start, extent.end));
    }

    unsafe fn realloc(&self, p: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let Ok(layout) = Layout::from_size_align(size, old.align()) else {
            return null_mut();
        };
        let header = &mut *p.cast::<Allocation>().sub(1);
        if let Some(end) = p.addr().checked_add(size.next_multiple_of(ALIGN)) {
            if self.locked(|s| s.resize(header, end)) {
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
