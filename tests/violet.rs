use kjmalloc::violet::Heap;
use std::alloc::{GlobalAlloc, Layout};
use std::slice;

#[test]
fn boot_pool_extension_and_restart() {
    let mut pool = [u64::MAX; 1024];
    let base = pool.as_mut_ptr() as usize;
    let heap = Heap::new();
    let layout = Layout::from_size_align(257, 256).unwrap();
    unsafe {
        assert!(heap.alloc(layout).is_null());
        heap.add(base, 1024);
        let p = heap.alloc_zeroed(layout);
        assert!(!p.is_null());
        assert_eq!(p.addr() % layout.align(), 0);
        assert_eq!(slice::from_raw_parts(p, 257), &[0; 257]);
        p.write_bytes(0xff, 257);

        heap.add(base + 4096, 4096);
        heap.add(base + 1024, 3072);
        assert_eq!(heap.total(), 8192);
        assert_eq!(heap.stats().1, heap.free());
        assert_eq!(slice::from_raw_parts(p, 257), &[0xff; 257]);
        heap.dealloc(p, layout);
        assert_eq!(heap.stats(), (1, 8192));

        // A restarted service abandons all allocations from the old instance.
        assert!(!heap.alloc(layout).is_null());
        heap.reset();
        assert_eq!(heap.total(), 0);
        assert_eq!(heap.free(), 0);
        assert_eq!(heap.stats(), (0, 0));
        assert!(heap.alloc(layout).is_null());
        heap.add(base, 1024);
        let q = heap.alloc_zeroed(layout);
        assert!(!q.is_null());
        assert_eq!(slice::from_raw_parts(q, 257), &[0; 257]);
        heap.dealloc(q, layout);
        assert_eq!(heap.stats(), (1, 1024));
    }
}

#[test]
fn resize_under_pressure() {
    let mut pool = [0u64; 512];
    let bytes = size_of_val(&pool);
    let heap = Heap::new();
    let layout = Layout::from_size_align(2048, 16).unwrap();
    unsafe {
        heap.add(pool.as_mut_ptr() as usize, bytes);
        let p = heap.alloc(layout);
        assert!(!p.is_null());
        p.write_bytes(42, 2048);
        let before = heap.stats();
        assert!(heap.realloc(p, layout, 8192).is_null());
        assert_eq!(heap.stats(), before);
        assert_eq!(heap.free(), before.1);
        assert_eq!(slice::from_raw_parts(p, 2048), &[42; 2048]);
        // Only an in-place grow can succeed while p owns half the pool.
        assert!(heap.free() < 3072);
        let q = heap.realloc(p, layout, 3072);
        assert_eq!(q, p);
        assert_eq!(slice::from_raw_parts(q, 2048), &[42; 2048]);
        assert!(heap.free() < before.1);

        let r = heap.realloc(q, Layout::from_size_align(3072, 16).unwrap(), 256);
        assert_eq!(r, q);
        assert_eq!(slice::from_raw_parts(r, 256), &[42; 256]);
        assert!(heap.free() > before.1);
        let large = Layout::from_size_align(3500, 16).unwrap();
        let s = heap.alloc(large);
        assert!(!s.is_null());
        heap.dealloc(s, large);
        heap.dealloc(r, Layout::from_size_align(256, 16).unwrap());
        assert_eq!(heap.stats(), (1, bytes));
    }
}

#[test]
fn mixed_layouts_preserve_live_bytes() {
    let mut pool = [0u64; 4096];
    let bytes = size_of_val(&pool);
    let heap = Heap::new();
    let mut seed = 0x6123_9801u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    let mut slots: [Option<(*mut u8, Layout)>; 32] = [None; 32];
    unsafe {
        heap.add(pool.as_mut_ptr() as usize, bytes);
        for _ in 0..3000 {
            let i = next() % slots.len();
            let tag = i as u8 + 1;
            let size = next() % 2048 + 1;
            let (p, layout) = if let Some((p, old)) = slots[i] {
                assert!(slice::from_raw_parts(p, old.size())
                    .iter()
                    .all(|&b| b == tag));
                if next() & 1 == 0 {
                    heap.dealloc(p, old);
                    slots[i] = None;
                    continue;
                }
                let q = heap.realloc(p, old, size);
                if q.is_null() {
                    continue;
                }
                assert!(slice::from_raw_parts(q, size.min(old.size()))
                    .iter()
                    .all(|&b| b == tag));
                (q, Layout::from_size_align(size, old.align()).unwrap())
            } else {
                let layout = Layout::from_size_align(size, 1 << (next() % 10)).unwrap();
                let p = heap.alloc(layout);
                if p.is_null() {
                    continue;
                }
                (p, layout)
            };
            assert_eq!(p.addr() % layout.align(), 0);
            p.write_bytes(tag, size);
            slots[i] = Some((p, layout));
            assert_eq!(heap.stats().1, heap.free());
        }
        for (i, slot) in slots.into_iter().enumerate() {
            if let Some((p, layout)) = slot {
                assert!(slice::from_raw_parts(p, layout.size())
                    .iter()
                    .all(|&b| b == i as u8 + 1));
                heap.dealloc(p, layout);
            }
        }
        assert_eq!(heap.stats(), (1, bytes));
        assert_eq!(heap.free(), heap.total());
    }
}

#[test]
fn concurrent_pool_users() {
    let mut pool = [0u64; 1024];
    let bytes = size_of_val(&pool);
    let heap = Heap::new();
    unsafe { heap.add(pool.as_mut_ptr() as usize, bytes) };
    std::thread::scope(|scope| {
        for tag in 1..=4 {
            let heap = &heap;
            scope.spawn(move || unsafe {
                for size in 1..=512 {
                    let layout = Layout::from_size_align(size, 16).unwrap();
                    let p = heap.alloc(layout);
                    assert!(!p.is_null());
                    p.write_bytes(tag, size);
                    assert!(heap.stats().1 < heap.total());
                    assert!(slice::from_raw_parts(p, size).iter().all(|&b| b == tag));
                    heap.dealloc(p, layout);
                }
            });
        }
    });
    assert_eq!(heap.stats(), (1, bytes));
}

#[test]
fn unaligned_region_keeps_both_guard_bytes() {
    let mut pool = [0xacu8; 1026];
    let base = pool.as_mut_ptr() as usize;
    let heap = Heap::new();
    unsafe {
        heap.add(base + 1, 1024);
        let usable = ((base + 1025) & !7) - (base + 1).next_multiple_of(8);
        assert_eq!(heap.stats(), (1, usable));
        let huge = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
        assert!(heap.alloc(huge).is_null());
        let layout = Layout::from_size_align(usable - 2 * size_of::<usize>(), 8).unwrap();
        let p = heap.alloc(layout);
        assert!(!p.is_null());
        assert_eq!(heap.stats(), (0, 0));
        p.write_bytes(0, layout.size());
        heap.dealloc(p, layout);
        assert_eq!(heap.stats(), (1, usable));
        heap.reset();
    }
    assert_eq!((pool[0], pool[1025]), (0xac, 0xac));
}

#[test]
fn small_objects_pack_into_fixed_pool() {
    // 24-byte records are the mapping-record size in violet_metrics.
    // With an 8-byte header each extent is 32 bytes, so a 4 KiB pool
    // holds exactly 128; the old 16-byte header held 102.
    let mut pool = [0u64; 512];
    let bytes = size_of_val(&pool);
    let heap = Heap::new();
    unsafe {
        heap.add(pool.as_mut_ptr() as usize, bytes);
        for (size, want) in [(24usize, 128usize), (8, 256)] {
            let layout = Layout::from_size_align(size, 8).unwrap();
            let mut live = Vec::new();
            loop {
                let p = heap.alloc(layout);
                if p.is_null() {
                    break;
                }
                p.write_bytes(0xa5, size);
                live.push(p);
            }
            assert_eq!(live.len(), want, "size {size}");
            assert_eq!(heap.stats(), (0, 0));
            for p in live {
                assert!(slice::from_raw_parts(p, size).iter().all(|&b| b == 0xa5));
                heap.dealloc(p, layout);
            }
            assert_eq!(heap.stats(), (1, bytes));
        }
    }
}

#[test]
fn packed_header_recovers_absorbed_fragments() {
    let mut pool = [0u64; 128];
    let bytes = size_of_val(&pool);
    let heap = Heap::new();
    unsafe {
        heap.add(pool.as_mut_ptr() as usize, bytes);
        // Absorbed prefix: an 8-byte filler leaves the next block where
        // a 32-aligned request needs 8 bytes of padding, too small to
        // stay a free block, so it folds into the extent.
        // Position the free block at 16 mod 32 either way, so the
        // 32-aligned request below always absorbs an 8-byte prefix.
        let filler = Layout::from_size_align(8, 8).unwrap();
        let a = if pool.as_ptr() as usize % 32 == 0 {
            heap.alloc(filler)
        } else {
            std::ptr::null_mut()
        };
        let aligned = Layout::from_size_align(8, 32).unwrap();
        let b = heap.alloc(aligned);
        assert!(!b.is_null());
        assert_eq!(b.addr() % 32, 0);
        b.write_bytes(0x5a, 8);
        heap.dealloc(b, aligned);
        if !a.is_null() {
            heap.dealloc(a, filler);
        }
        assert_eq!(heap.stats(), (1, bytes));

        // Absorbed tail: leave 8 bytes after the payload, too small to
        // split off. Then shrink to zero and free with a zero layout.
        let big = Layout::from_size_align(bytes - 16, 8).unwrap();
        let p = heap.alloc(big);
        assert!(!p.is_null());
        assert_eq!(heap.stats(), (0, 0));
        let q = heap.realloc(p, big, 0);
        assert_eq!(q, p);
        heap.dealloc(q, Layout::from_size_align(0, 8).unwrap());
        assert_eq!(heap.stats(), (1, bytes));

        // Grow absorbing the tail of the neighbouring free block.
        let half = Layout::from_size_align(512, 8).unwrap();
        let p = heap.alloc(half);
        let rest = Layout::from_size_align(bytes - 512 - 16, 8).unwrap();
        let neighbour = heap.alloc(rest);
        assert!(!p.is_null() && !neighbour.is_null());
        heap.dealloc(neighbour, rest);
        let grown = heap.realloc(p, half, bytes - 16);
        assert_eq!(grown, p);
        assert_eq!(heap.stats(), (0, 0));
        heap.dealloc(grown, Layout::from_size_align(bytes - 16, 8).unwrap());
        assert_eq!(heap.stats(), (1, bytes));
    }
}
