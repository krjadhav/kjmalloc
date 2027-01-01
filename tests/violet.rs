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
fn checkerboard_large_requests_stay_bounded() {
    // 512 holes of 40-byte extent plus a 16 KiB tail block. A 64-byte
    // request fits only the tail; freeing it inserts at the far end.
    // The remembered large block and insert hint must keep both
    // operations from scanning every hole, without changing which
    // allocation first-fit would have made.
    let holes = 512usize;
    let n = holes * 2;
    let pool_bytes = n * 40 + 16_384;
    let mut pool = vec![0u64; pool_bytes / 8];
    let base = pool.as_mut_ptr() as usize;
    let heap = Heap::new();
    let small = Layout::from_size_align(24, 8).unwrap();
    let large = Layout::from_size_align(64, 8).unwrap();
    unsafe {
        heap.add(base, pool_bytes);
        let mut ptrs = Vec::new();
        for _ in 0..n {
            let p = heap.alloc(small);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let guard = heap.alloc(small);
        assert!(!guard.is_null());
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 1 {
                heap.dealloc(p, small);
            }
        }
        assert_eq!(heap.stats().0, holes + 1);
        let tail_user = base + n * 40 + 40 + 16;

        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        for _ in 0..3 {
            let p = heap.alloc(large);
            assert_eq!(p as usize, tail_user);
            p.write_bytes(0x5a, 64);
            heap.dealloc(p, large);
        }
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.alloc_max <= 1, "alloc_max={}", s.alloc_max);
            assert!(s.insert_max <= 2, "insert_max={}", s.insert_max);
        }

        // In-place growth into the tail and shrink back stay bounded.
        let p = heap.alloc(large);
        assert_eq!(p as usize, tail_user);
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        assert_eq!(heap.realloc(p, large, 4096), p);
        assert_eq!(
            heap.realloc(p, Layout::from_size_align(4096, 8).unwrap(), 64),
            p
        );
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.resize_max <= 1, "resize_max={}", s.resize_max);
            assert!(s.insert_max <= 1, "insert_max={}", s.insert_max);
        }
        heap.dealloc(p, large);

        // Consuming the tail invalidates the remembered block: the
        // next large request must fail by scanning, not dangle, and
        // freeing the tail makes large requests work again.
        let huge = Layout::from_size_align(16_300, 8).unwrap();
        let q = heap.alloc(huge);
        assert!(!q.is_null());
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        assert!(heap.alloc(large).is_null());
        #[cfg(feature = "scan-stats")]
        assert_eq!(heap.scan_stats().alloc_max, heap.stats().0);
        heap.dealloc(q, huge);
        let p = heap.alloc(large);
        assert_eq!(p as usize, tail_user);
        heap.dealloc(p, large);

        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 {
                heap.dealloc(p, small);
            }
        }
        heap.dealloc(guard, small);
        assert_eq!(heap.stats(), (1, pool_bytes));
    }
}

#[test]
fn interleaved_distant_frees_stay_bounded() {
    // Checkerboard pool, then free live blocks alternating between
    // two distant clusters. One insert hint thrashes between the
    // regions and every free scans across the holes between them;
    // remembering both regions' predecessors keeps each free local.
    let slots = 4096usize;
    let pool_bytes = slots * 40;
    let mut pool = vec![0u64; pool_bytes / 8];
    let base = pool.as_mut_ptr() as usize;
    let heap = Heap::new();
    let small = Layout::from_size_align(24, 8).unwrap();
    unsafe {
        heap.add(base, pool_bytes);
        let mut ptrs = Vec::new();
        for _ in 0..slots {
            let p = heap.alloc(small);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 1 {
                heap.dealloc(p, small);
            }
        }
        // Live even slots in each cluster, freed round-robin after
        // one warmup free per cluster populates both hints.
        let cluster = |start: usize| (0..64).map(|i| start + 2 * i).collect::<Vec<_>>();
        let (a, b) = (cluster(512), cluster(3328));
        let mut freed = vec![false; slots];
        for &i in &[a[0], b[0]] {
            heap.dealloc(ptrs[i], small);
            freed[i] = true;
        }
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        for i in 1..64 {
            for &slot in &[a[i], b[i]] {
                heap.dealloc(ptrs[slot], small);
                freed[slot] = true;
            }
        }
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.insert_max <= 2, "insert_max={}", s.insert_max);
            assert!(
                s.insert_scanned <= 2 * 126,
                "insert_scanned={}",
                s.insert_scanned
            );
        }

        // Consuming free extents that hints point at must not leave
        // a dangling hint: allocate through the low cluster, free
        // everything, and the pool coalesces back to one range.
        let mut taken = Vec::new();
        for _ in 0..600 {
            let p = heap.alloc(small);
            assert!(!p.is_null());
            taken.push(p);
        }
        for p in taken {
            heap.dealloc(p, small);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 && !freed[i] {
                heap.dealloc(p, small);
            }
        }
        assert_eq!(heap.stats(), (1, pool_bytes));
    }
}

#[test]
fn descending_and_three_region_frees_stay_bounded() {
    // Two insert hints cannot cover three interleaved regions, and
    // no predecessor hint helps descending frees (every hint lies
    // above the next target). Sparse checkpoints recorded during
    // insert scans must bound both, and must not dangle when the
    // extents they point at are allocated through afterwards.
    let slots = 4096usize;
    let pool_bytes = slots * 40;
    let mut pool = vec![0u64; pool_bytes / 8];
    let base = pool.as_mut_ptr() as usize;
    let heap = Heap::new();
    let small = Layout::from_size_align(24, 8).unwrap();
    unsafe {
        heap.add(base, pool_bytes);
        let build = |heap: &Heap| {
            let mut ptrs = Vec::new();
            for _ in 0..slots {
                let p = heap.alloc(small);
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for (i, &p) in ptrs.iter().enumerate() {
                if i % 2 == 1 {
                    heap.dealloc(p, small);
                }
            }
            ptrs
        };

        // Three distant clusters freed round-robin, ascending.
        let ptrs = build(&heap);
        let cluster = |start: usize| (0..64).map(|i| start + 2 * i).collect::<Vec<_>>();
        let clusters = [cluster(512), cluster(1920), cluster(3328)];
        let mut freed = vec![false; slots];
        for c in &clusters {
            heap.dealloc(ptrs[c[0]], small);
            freed[c[0]] = true;
        }
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        for i in 1..64 {
            for c in &clusters {
                heap.dealloc(ptrs[c[i]], small);
                freed[c[i]] = true;
            }
        }
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.insert_max <= 2, "insert_max={}", s.insert_max);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 && !freed[i] {
                heap.dealloc(p, small);
            }
        }
        assert_eq!(heap.stats(), (1, pool_bytes));

        // Descending teardown of one high cluster on a rebuilt
        // checkerboard. The bound is one 16 KiB checkpoint bucket
        // of holes (spaced 80 bytes apart), not the pool size.
        let ptrs = build(&heap);
        let mut freed = vec![false; slots];
        let descending: Vec<usize> = (0..64).map(|i| 3328 + 2 * (63 - i)).collect();
        heap.dealloc(ptrs[descending[0]], small);
        freed[descending[0]] = true;
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        for &slot in &descending[1..] {
            heap.dealloc(ptrs[slot], small);
            freed[slot] = true;
        }
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.insert_max <= 256, "insert_max={}", s.insert_max);
            assert!(
                s.insert_scanned <= 256 * 63,
                "insert_scanned={}",
                s.insert_scanned
            );
        }

        // Allocate through checkpoint extents, then free everything:
        // no checkpoint may dangle into a live allocation.
        let mut taken = Vec::new();
        for _ in 0..600 {
            let p = heap.alloc(small);
            assert!(!p.is_null());
            taken.push(p);
        }
        for p in taken {
            heap.dealloc(p, small);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 && !freed[i] {
                heap.dealloc(p, small);
            }
        }
        assert_eq!(heap.stats(), (1, pool_bytes));
    }
}

#[test]
fn three_regions_on_a_1mib_pool_stay_bounded() {
    // Checkpoint alias span must cover a Violet-sized pool: at a
    // 256 KiB span (32 x 8 KiB) three regions spread across 1 MiB
    // evicted each other's checkpoints and scanned thousands of
    // holes per free. The 64 x 16 KiB geometry spans 1 MiB, so
    // each region keeps its own checkpoint slots.
    let pool_bytes = 1usize << 20;
    let slots = pool_bytes / 40;
    let mut buf = vec![0u64; (pool_bytes + 65536) / 8];
    let raw = buf.as_mut_ptr() as usize;
    let base = (raw + 65535) & !65535;
    let heap = Heap::new();
    let small = Layout::from_size_align(24, 8).unwrap();
    unsafe {
        heap.add(base, pool_bytes);
        let mut ptrs = Vec::new();
        for _ in 0..slots {
            let p = heap.alloc(small);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 1 {
                heap.dealloc(p, small);
            }
        }
        let cluster = |start: usize| (0..64).map(|i| start + 2 * i).collect::<Vec<_>>();
        // Low, middle and high regions, plus spacing that aliased
        // under the old 256 KiB span is covered by the bench.
        let clusters = [cluster(1024), cluster(11776), cluster(22528)];
        let mut freed = vec![false; slots];
        for c in &clusters {
            heap.dealloc(ptrs[c[0]], small);
            freed[c[0]] = true;
        }
        #[cfg(feature = "scan-stats")]
        heap.reset_scan_stats();
        for i in 1..64 {
            for c in &clusters {
                heap.dealloc(ptrs[c[i]], small);
                freed[c[i]] = true;
            }
        }
        #[cfg(feature = "scan-stats")]
        {
            let s = heap.scan_stats();
            assert!(s.insert_max <= 2, "insert_max={}", s.insert_max);
        }
        for (i, &p) in ptrs.iter().enumerate() {
            if i % 2 == 0 && !freed[i] {
                heap.dealloc(p, small);
            }
        }
        assert_eq!(heap.stats(), (1, pool_bytes));
    }
}
