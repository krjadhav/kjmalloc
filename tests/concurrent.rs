//! M0/M1 safety smoke: several threads allocating and freeing concurrently.
//! The arena is guarded by a single mutex, so this must not crash, race, or
//! corrupt the free list.
use std::thread;

#[global_allocator]
static ALLOC: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;

#[test]
fn concurrent_vec_allocations() {
    let handles: Vec<_> = (0..8)
        .map(|t| {
            thread::spawn(move || {
                let mut keep = Vec::new();
                for round in 0..200 {
                    let n = 32 + ((t * 131 + round * 17) % 4096);
                    let mut v: Vec<u8> = vec![t as u8; n];
                    for (i, b) in v.iter_mut().enumerate() {
                        *b = b.wrapping_add(i as u8);
                    }
                    let sum: u64 = v.iter().map(|&b| b as u64).sum();
                    keep.push((n, sum));
                    if keep.len() > 16 {
                        keep.remove(0);
                    }
                }
                keep
            })
        })
        .collect();
    for h in handles {
        let kept = h.join().expect("thread panicked");
        assert!(!kept.is_empty());
    }
}

#[test]
fn alloc_free_cycles_single_thread() {
    for i in 0..10_000 {
        let n = 16 + (i % 512);
        let v: Vec<u64> = vec![i as u64; n];
        assert_eq!(v[0], i as u64);
        assert_eq!(v[n - 1], i as u64);
    }
}
