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
// A free extent at least this large is remembered in State::big so a
// large request need not scan past every small hole to reach it.
const LARGE: usize = 128;
// Requests at least this large may use the remembered block. Smaller
// requests keep first-fit, which serves them from the first hole.
const LARGE_REQUEST: usize = 64;
// Sparse checkpoints into the free list: one remembered node per
// 16 KiB address bucket, 64 buckets before addresses alias. The
// 1 MiB alias span matches a VioletOS service heap budget: at the
// previous 32 x 8 KiB (256 KiB span) a 1 MiB pool aliased four
// times, distant regions evicted each other's checkpoints, and
// three-region frees scanned thousands of holes (see
// bench/violet.md). Insert and resize scans record the nodes they
// pass, so a later insert below every hint (descending teardown)
// or in a third distant region can start within a bucket or two
// of its target instead of at the head. A checkpoint is only a
// scan start and must lie below the target; an aliased checkpoint
// a span away is at worst a distant start. State grows by 64
// pointers; the wider bucket doubles the descending bound.
const CHECKPOINT_SHIFT: usize = 14;
const CHECKPOINTS: usize = 64;

// Both records live in the region. Addresses are exposed by the caller
// of add. All extents are half-open and aligned to ALIGN.
struct Free {
    end: usize,
    next: *mut Free,
    // Checkpoint slots pointing at this node, one bit per slot.
    // A node may be recorded for buckets its extent spans, not
    // only its start bucket, so invalidation needs this reverse
    // index instead of scanning every slot when a node leaves
    // the list. Still fits the minimum extent (24 bytes).
    mask: u64,
}

struct Allocation {
    start: usize,
    end: usize,
}

struct State {
    head: *mut Free,
    // A remembered free node with extent >= LARGE, or null. It is only
    // a hint: null does not prove no large block exists. big_prev is
    // its predecessor (null at the head), or big itself when the
    // predecessor is unknown and the fast path must not be used.
    big: *mut Free,
    big_prev: *mut Free,
    // Predecessors of the last two inserted extents, most recent
    // first, or null. Sorted insert and resize start from the
    // greatest hint before the target, so freeing or resizing near
    // recent activity does not rescan every hole. Two entries keep
    // interleaved frees from two distant regions (say UI churn low
    // in the pool and voice churn high in it) from thrashing one
    // hint. Hints are cleared whenever their node leaves the free
    // list; a node that merely shrinks or grows in place stays valid.
    hints: [*mut Free; 2],
    checkpoints: [*mut Free; CHECKPOINTS],
    total: usize,
    free: usize,
    blocks: usize,
    #[cfg(feature = "scan-stats")]
    scan: ScanStats,
}

/// Free-list nodes examined per operation kind, for worst-case latency
/// measurement. Only present with the `scan-stats` feature; the heap
/// itself pays nothing for it otherwise.
#[cfg(feature = "scan-stats")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub alloc_scanned: usize,
    pub alloc_max: usize,
    pub insert_scanned: usize,
    pub insert_max: usize,
    pub resize_scanned: usize,
    pub resize_max: usize,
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

    /// Nodes examined by alloc/insert/resize since reset or the last
    /// `reset_scan_stats`. A large request served from the remembered
    /// block counts as one node examined.
    #[cfg(feature = "scan-stats")]
    pub fn scan_stats(&self) -> ScanStats {
        self.locked(|s| s.scan)
    }

    #[cfg(feature = "scan-stats")]
    pub fn reset_scan_stats(&self) {
        self.locked(|s| s.scan = ScanStats::default());
    }
}

impl State {
    const EMPTY: Self = Self {
        head: null_mut(),
        big: null_mut(),
        big_prev: null_mut(),
        hints: [null_mut(), null_mut()],
        checkpoints: [null_mut(); CHECKPOINTS],
        total: 0,
        free: 0,
        blocks: 0,
        #[cfg(feature = "scan-stats")]
        scan: ScanStats {
            alloc_scanned: 0,
            alloc_max: 0,
            insert_scanned: 0,
            insert_max: 0,
            resize_scanned: 0,
            resize_max: 0,
        },
    };

    // A node is leaving the free list; hints and checkpoints must
    // not dangle into a live allocation.
    unsafe fn forget(&mut self, node: *mut Free) {
        if self.big == node || self.big_prev == node {
            self.big = null_mut();
            self.big_prev = null_mut();
        }
        for hint in &mut self.hints {
            if *hint == node {
                *hint = null_mut();
            }
        }
        let mut mask = (*node).mask;
        while mask != 0 {
            let index = mask.trailing_zeros() as usize;
            if self.checkpoints[index] == node {
                self.checkpoints[index] = null_mut();
            }
            mask &= mask - 1;
        }
        (*node).mask = 0;
    }

    // Point a checkpoint slot at a node still in the free list,
    // keeping the node's reverse-index mask in sync. The previous
    // checkpoint, if any, is likewise still in the list: forget
    // clears its slots when it leaves.
    unsafe fn record(&mut self, index: usize, node: *mut Free) {
        let old = self.checkpoints[index];
        if old == node {
            return;
        }
        if !old.is_null() {
            (*old).mask &= !(1u64 << index);
        }
        self.checkpoints[index] = node;
        (*node).mask |= 1u64 << index;
    }

    fn bucket(addr: usize) -> usize {
        (addr >> CHECKPOINT_SHIFT) & (CHECKPOINTS - 1)
    }

    // Record a node an insert/resize scan passed. Keep the
    // earliest node seen in each bucket: a later node in the
    // bucket may lie above the next target there (a long scan to
    // a higher region passes every bucket below it), which would
    // poison the checkpoint for that bucket, while the earliest
    // node is below every target in the bucket and bounds the
    // scan by the bucket width. Comparing offsets within the
    // bucket also handles an aliased checkpoint a span away.
    unsafe fn checkpoint(&mut self, node: *mut Free) {
        let index = Self::bucket(node as usize);
        let slot = self.checkpoints[index];
        let offset = (1usize << CHECKPOINT_SHIFT) - 1;
        // Same slot means same bucket or an aliased bucket a span
        // away; a far checkpoint is replaced outright, a near one
        // only by an earlier node in the bucket.
        if slot.is_null()
            || (slot as usize).abs_diff(node as usize) > 2usize << CHECKPOINT_SHIFT
            || node as usize & offset < slot as usize & offset
        {
            self.record(index, node);
        }
    }

    // Greatest remembered predecessor before target, or null to scan
    // from the head. Any hint or checkpoint still in the list is a
    // valid scan start: the list is address-sorted, so scanning
    // forward from it reaches the insertion point. Only the target's
    // bucket and the one below it are checked. No distance check:
    // a predecessor extent spanning many buckets starts far below
    // the target yet scans in one step, and an aliased checkpoint
    // a span (1 MiB) below is still a valid, if distant, start
    // that the greatest-below rule only picks over the head.
    fn hint_before(&self, target: usize) -> *mut Free {
        let mut best: *mut Free = null_mut();
        for hint in self.hints {
            if !hint.is_null() && (hint as usize) < target && (hint as usize) > best as usize {
                best = hint;
            }
        }
        for back in [0, 1usize << CHECKPOINT_SHIFT] {
            let Some(addr) = target.checked_sub(back) else {
                continue;
            };
            let node = self.checkpoints[Self::bucket(addr)];
            if !node.is_null() && (node as usize) < target && (node as usize) > best as usize {
                best = node;
            }
        }
        best
    }

    // Remember an inserted extent's predecessor, keeping the previous
    // distinct region in the second slot.
    fn remember(&mut self, prev: *mut Free) {
        if self.hints[0] != prev {
            self.hints[1] = self.hints[0];
            self.hints[0] = prev;
        }
    }

    // Remember a free node large enough to serve large requests.
    // prev is its predecessor, or node itself when unknown.
    unsafe fn note(&mut self, node: *mut Free, prev: *mut Free) {
        if (*node).end - node as usize >= LARGE {
            self.big = node;
            self.big_prev = prev;
        }
    }

    // The node before big changed; keep the fast path usable.
    fn reparent(&mut self, next: *mut Free, prev: *mut Free) {
        if !self.big.is_null() && next == self.big {
            self.big_prev = prev;
        }
    }

    #[cfg(feature = "scan-stats")]
    fn counted(&mut self, kind: u8, scanned: usize) {
        let scan = &mut self.scan;
        let (total, max) = match kind {
            0 => (&mut scan.alloc_scanned, &mut scan.alloc_max),
            1 => (&mut scan.insert_scanned, &mut scan.insert_max),
            _ => (&mut scan.resize_scanned, &mut scan.resize_max),
        };
        *total += scanned;
        *max = (*max).max(scanned);
    }

    // Caller holds the lock and returns a disjoint interval of at least MIN.
    unsafe fn insert(&mut self, start: usize, mut end: usize) {
        self.free += end - start;
        let mut prev: *mut Free = null_mut();
        let mut before: *mut Free = null_mut();
        let mut before_known = true;
        let mut next = self.head;
        let hint = self.hint_before(start);
        if !hint.is_null() {
            prev = hint;
            before_known = false;
            next = (*prev).next;
        }
        #[cfg(feature = "scan-stats")]
        let mut scanned = 0usize;
        while !next.is_null() {
            #[cfg(feature = "scan-stats")]
            {
                scanned += 1;
            }
            if (next as usize) >= start {
                break;
            }
            self.checkpoint(next);
            before = prev;
            before_known = true;
            prev = next;
            next = (*next).next;
        }
        #[cfg(feature = "scan-stats")]
        self.counted(1, scanned);
        if end == next as usize {
            self.forget(next);
            end = (*next).end;
            next = (*next).next;
            self.blocks -= 1;
        }
        if !prev.is_null() && (*prev).end == start {
            (*prev).end = end;
            (*prev).next = next;
            self.reparent(next, prev);
            self.note(prev, if before_known { before } else { prev });
        } else {
            let node = start as *mut Free;
            node.write(Free { end, next, mask: 0 });
            if prev.is_null() {
                self.head = node;
            } else {
                (*prev).next = node;
            }
            self.blocks += 1;
            self.reparent(next, node);
            self.note(node, prev);
        }
        // Keep older locality hints rather than clearing them when
        // this insert landed at the head.
        if !prev.is_null() {
            self.remember(prev);
            self.checkpoint(prev);
            // The predecessor extent may span buckets above its
            // start (a coalesced cluster); record it for the
            // target's bucket as well, or later inserts there
            // would miss it and rescan from the head. A future
            // target below it in that bucket rejects it by
            // address and falls back to the bucket below.
            self.record(Self::bucket(start), prev);
        }
    }

    // Replace the first fitting node with its surviving pieces directly.
    // Tiny fragments stay in the allocation until deallocation.
    unsafe fn take(&mut self, layout: Layout) -> Option<*mut u8> {
        let size = layout.size().next_multiple_of(ALIGN);
        let align = layout.align().max(ALIGN);
        // Large requests go straight to the remembered large block
        // instead of scanning past small holes that cannot fit them.
        // The allocation is carved from the block's start, exactly as
        // first-fit would carve it, so in-place growth into the
        // surviving tail still works and no prefix splinter remains.
        if size >= LARGE_REQUEST && !self.big.is_null() && self.big_prev != self.big {
            let node = self.big;
            let base = node as usize;
            let limit = (*node).end;
            let first = base + HEADER;
            let padding = first.wrapping_neg() & (align - 1);
            if limit - first >= size + padding {
                let user = first + padding;
                let mut end = user + size;
                let mut start = user - HEADER;
                let mut next = (*node).next;
                let prev = self.big_prev;
                self.forget(node);
                if limit - end >= MIN {
                    let tail = end as *mut Free;
                    tail.write(Free {
                        end: limit,
                        next,
                        mask: 0,
                    });
                    next = tail;
                    self.blocks += 1;
                } else {
                    end = limit;
                }
                if start - base >= MIN {
                    node.write(Free {
                        end: start,
                        next,
                        mask: 0,
                    });
                    self.reparent(next, node);
                    self.note(node, prev);
                } else {
                    start = base;
                    if prev.is_null() {
                        self.head = next;
                    } else {
                        (*prev).next = next;
                    }
                    self.blocks -= 1;
                    self.reparent(next, prev);
                }
                if !next.is_null() && next != node {
                    self.note(next, if start == base { prev } else { node });
                }
                self.free -= end - start;
                ((user - HEADER) as *mut Allocation).write(Allocation { start, end });
                #[cfg(feature = "scan-stats")]
                self.counted(0, 1);
                return Some(user as *mut u8);
            }
        }
        let mut link = &raw mut self.head;
        let mut prev: *mut Free = null_mut();
        #[cfg(feature = "scan-stats")]
        let mut scanned = 0usize;
        while !(*link).is_null() {
            #[cfg(feature = "scan-stats")]
            {
                scanned += 1;
            }
            let node = *link;
            let base = node as usize;
            let limit = (*node).end;
            // Refresh the remembered block as the scan passes large
            // nodes, so the next large request can start there.
            self.note(node, prev);
            let first = base + HEADER;
            // Layout bounds size and alignment by isize::MAX, so the
            // sum fits usize even when the aligned address would wrap.
            let padding = first.wrapping_neg() & (align - 1);
            if limit - first < size + padding {
                prev = node;
                link = &raw mut (*node).next;
                continue;
            }
            let user = first + padding;
            let mut end = user + size;
            let mut start = user - HEADER;
            let mut next = (*node).next;
            if limit - end >= MIN {
                let tail = end as *mut Free;
                tail.write(Free {
                    end: limit,
                    next,
                    mask: 0,
                });
                next = tail;
                self.blocks += 1;
            } else {
                end = limit;
            }
            if start - base >= MIN {
                // Prefix splinter stays in the list at the same
                // address, so its checkpoint slots stay valid.
                node.write(Free {
                    end: start,
                    next,
                    mask: (*node).mask,
                });
                if self.big == node && start - base < LARGE {
                    self.big = null_mut();
                    self.big_prev = null_mut();
                }
                self.reparent(next, node);
                if next != node && !next.is_null() {
                    self.note(next, node);
                }
            } else {
                start = base;
                *link = next;
                self.blocks -= 1;
                self.forget(node);
                self.reparent(next, prev);
                if !next.is_null() {
                    self.note(next, prev);
                }
            }
            self.free -= end - start;
            ((user - HEADER) as *mut Allocation).write(Allocation { start, end });
            #[cfg(feature = "scan-stats")]
            self.counted(0, scanned);
            return Some(user as *mut u8);
        }
        #[cfg(feature = "scan-stats")]
        self.counted(0, scanned);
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
        let mut prev: *mut Free = null_mut();
        let hint = self.hint_before(old);
        if !hint.is_null() {
            prev = hint;
            link = &raw mut (*hint).next;
        }
        #[cfg(feature = "scan-stats")]
        let mut scanned = 0usize;
        while !(*link).is_null() {
            #[cfg(feature = "scan-stats")]
            {
                scanned += 1;
            }
            if (*link as usize) >= old {
                break;
            }
            self.checkpoint(*link);
            prev = *link;
            link = &raw mut (**link).next;
        }
        #[cfg(feature = "scan-stats")]
        self.counted(2, scanned);
        let node = *link;
        if node as usize != old || (*node).end < end {
            return false;
        }
        let Free {
            end: limit, next, ..
        } = node.read();
        self.forget(node);
        if limit - end >= MIN {
            let tail = end as *mut Free;
            tail.write(Free {
                end: limit,
                next,
                mask: 0,
            });
            *link = tail;
            allocation.end = end;
            self.reparent(next, tail);
            self.note(tail, prev);
        } else {
            *link = next;
            self.blocks -= 1;
            allocation.end = limit;
            self.reparent(next, prev);
            if !next.is_null() {
                self.note(next, prev);
            }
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
