# kjmalloc

[kjmalloc](src/lib.rs) is an attempt to break the `malloc` benchmarks and an exploration into optimizing it for mobile ARM architectures (specifically AArch64 and AArch32). You can [try it with a Rust or C program](#trying-it-out) or skip ahead to [the benchmarks](#benchmarks).

First, let's start with the basics.

Malloc's function signature is `void *malloc(size_t size);`.

It takes as input a number of bytes and returns a pointer to a block of memory of that size. There are a number of ways we can implement this.

Say we are given 2 MiB of memory that we can freely use. We can maintain a pointer at the beginning, and each time an application requests memory, it returns the pointer and increments it by the amount of memory requested. We call this the copy cursor.

On an AArch64 Linux system that supports the `brk` syscall, we could call `brk(0)` to find out the heap end. If we call `brk(size)`, it moves the top up by "size" bytes and also returns the pointer to the previous top.

Unfortunately, `brk` is deprecated and barely works on my MacBook, so I used [`mmap`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/mmap.2.html) for now. This way, I can ask for a private anonymous mapping that I can read and write to, and I don't have to open a file to map or figure out where to put it. If `mmap` returns `MAP_FAILED`, `malloc` returns `NULL`.

Here's what the first call to `malloc(24)` does in a release build on my Mac.

![A 2 MiB mapping enlarged to show the header, a 24-byte request, eight spare bytes and the next available address.](images/mapping.svg)

Already, this has taken up 48 bytes! Now we can account for the first 16 by going back to `free`.

The prototype for free is `void free(void *ptr);`.

When a pointer returned from `malloc` is passed to `free`, it's supposed to free up the space. However, if a pointer is something allocated by `malloc`, there's no way to know the size of the block it's associated with. Where do we store this info? If we had a working `malloc`, then we could allocate some space to store this info, but we would run into issues if every time we called `malloc` to reserve space, we had to call it again to reserve space.

A workaround to this is to encode some meta-information about the memory in the header. E.g., a cursor is pointing at `0x1000` and an application asks for `0x400` bytes. Instead of requesting these bytes and returning a pointer to `0x1000`, it could instead save `0x10` bytes to store the information about the block, and `malloc` would request `0x410` bytes and return the pointer to `0x1010`, hiding the `0x10` bytes of meta-information.

In Rust, we could get the header and move backward by using `p.cast::<Block>().sub(1)`. After we free up a block, how do we then handle it? If all spaces are freed up in reverse order, then sure, this technique works, but what about freeing up spaces in between? If this space needs more space than what's available, then it can also overwrite what's in front of it.

Instead, we can mark that the block has been freed without returning it to the OS, so that future calls to `malloc` can reuse the block. There are a lot of possible solutions to that. I picked a singly linked list for simplicity for now.

Here's the release build's header from [arena.rs](src/arena.rs).

```rust
#[repr(C, align(16))]
struct Block {
    capacity: usize,
    next: *mut Block,
}
```

`capacity` tells us how many bytes we can give the caller. `next` is only used when the block is free. On my Mac, each of these fields takes up 8 bytes, so every header takes up 16 bytes.

Now suppose we want the next header after a 25-byte allocation. This would put the next header at offset 40. This offset becomes a problem since we told Rust we'd put it on a 16-byte boundary, and 40 is not a multiple of 16. So we round up the 24-byte data to 32 bytes so the offset is aligned at 48. However, this rounding up leads to internal memory fragmentation.

## Reusing a block

We want to reuse the free space whenever possible and re-allocate it when we can't use it. Given the linked list, checking this is straightforward.

For our `malloc`, we want to reuse free space if possible, allocating space when we can't reuse existing space. Given that we have this linked list structure, checking if we have a free block and returning it is fairly straightforward. When we need to free up some space, we can iterate through our linked list to see if there's a free block that's large enough.

Here's how [the version with a single free list](https://github.com/krjadhav/kjmalloc/blob/80a85ed/src/arena.rs) handled the following calls.

```c
free(b);
free(c);
void *d = malloc(24);
```

![A, B and C in address order. Freeing B and then C puts C first. A 24-byte request skips C and takes B off the list.](images/first-fit.svg)

Each time we free a block, we add it to the beginning of the list. So the first block we look at is C, which is too small. Next is B, which is large enough, so we set C's `next` to B's `next` to unlink B and return a pointer to B's data. This is called first fit.

Now say we swap the two calls to `free` and ask for 8 bytes. B is now at the beginning of the list, so we return all of B even though C would have been enough. If we then ask for 64 bytes, C is too small and we have to find more space.

To avoid this, we can keep a separate list for each size. We already round everything up to a multiple of 16, so we only need 64 lists to cover requests up to 1,024 bytes. These are the `bins` in [the current arena](src/arena.rs). An 8-byte request starts at the 16-byte bin, so we get C no matter which block was freed first.

For each request, we start at the smallest bin that fits and check the first block in each one. If none of them are suitably aligned, we go back to the original linked list, which now only holds blocks larger than 1,024 bytes.

Suppose the first block we find there has 8,192 bytes but we only need 2,048. We can write another header right after our 2,048 bytes and put the remaining 6,128 bytes back on the list. We only do this when a block on the general list is at least four times the rounded request and there is enough room left for a header and at least 16 bytes of data. For now, there is no way to join these pieces back together.

## What if the address matters?

With Rust's [`Layout`](https://doc.rust-lang.org/std/alloc/struct.Layout.html), we can ask for 31 bytes starting at an address that is divisible by 1,024. B has enough space for this, but its data starts only 64 bytes into our page-aligned mapping, so we can't use it.

If C is the last thing we allocated, then `cursor` is at offset 160. The next offset that works for the data is 1,024, which puts the header at 1,008. This means we skip 848 bytes to allocate just 31! As before, we round up the 31 bytes to 32, so `cursor` ends up at 1,056.

This is why there is an `align - 1` in [the calculation](src/arena.rs#L152-L159). In the worst case, the first address we could return is one byte past a boundary and we would have to skip another 1,023 bytes to get to the next one. We usually need less padding than that, but we check that there is enough space for all of it.

If the arithmetic overflows, we return a null pointer. If we run out of space, we ask `mmap` for another 2 MiB or the amount we need, whichever is larger. When this happens, we lose track of the unused space at the end of the previous mapping, but any blocks we free from that mapping can still be reused. kjmalloc keeps all of its mappings until the process exits.

## Two threads calling free

Say two threads are each freeing a 64-byte block. Both of them read the head of the same bin, save it in their block's `next` and then set the head to their own block. The second write replaces the first, so we lose the block that went in first.

I put a single spinlock around the whole arena for simplicity. However, this also means that if one thread is searching a long list of large blocks, another thread has to wait in `free` just to return a 16-byte block to a completely different list.

## realloc and calloc

With `malloc` and `free` working, we can already write small programs that use kjmalloc. Existing programs also expect `realloc` and `calloc`, so we need both of these before we can use it with them. I'll start with `realloc`.

The prototype for realloc is `void *realloc(void *ptr, size_t size);`.

When `ptr` is null, `realloc` should do the same thing as `malloc`. When it's a pointer we returned earlier, we need to resize the block and keep as much of the existing data as fits.

![Rust realloc copies the first 24 bytes into a new 48-byte allocation. The old block has eight spare bytes that aren't part of the old layout.](images/realloc.svg)

Suppose we asked for 24 bytes earlier and now we want 32. We had already rounded that block up to 32 bytes, so we can return the same pointer.

If we want 48 bytes, as in the picture, we call `malloc` for a new block, copy the data over and then `free` the old one. If `malloc` fails, we have to leave the old block as it is, or the caller would lose the data they wanted to keep.

The [Rust](src/lib.rs) and [C](src/cffi.rs) versions are slightly different here. Rust gives us the old layout, so we know we only need to copy 24 bytes. In C, all we have is the capacity we saved in the header, so we copy 32 bytes, although the caller can only rely on the first 24. In both cases, if the new size is smaller, we only copy that much.

What if we want to go from 8,192 bytes down to 2,048? Here we keep the whole block in case it needs to grow again. If we ask for 2,032 bytes instead, we split off the rest and return the same pointer. This is because `realloc` only splits when the capacity is *more than* four times the rounded new size.

In our C wrapper, `malloc(0)` is treated as `malloc(1)`. If `p` is not null, `realloc(p, 0)` frees it and returns `NULL`. In your own C code you should call `free(p)` directly, since [C23 leaves that call to realloc undefined](https://www.man7.org/linux/man-pages/man3/malloc.3.html#HISTORY). Rust's [`GlobalAlloc`](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html) requires nonzero sizes for both allocation and reallocation.

`calloc` takes the number of elements and the size of each element, and returns memory that is set to zero. We multiply the two numbers and check for overflow, otherwise we could end up returning a tiny buffer for a very large array.

Do we always have to write the zeroes ourselves? If we are reusing B then yes, since the previous caller could have left anything in there. But an anonymous mapping is already zeroed when we get it, and `cursor` only moves forward. So [`alloc_inner`](src/arena.rs#L103) also tells us whether the bytes came straight from `cursor`, and if they did, we can skip this step.

## Trying it out

Now that we have something that kinda works, we can try it with an existing program. If it's a dynamically linked C program, we might not even need to recompile it!

For a Rust program, we can add these two lines to tell the compiler which allocator to use. They are also at the top of [examples/smoke.rs](examples/smoke.rs).

```rust
#[global_allocator]
static ALLOC: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
```

You can run it with `cargo run --example smoke`. It allocates a 1 MiB vector, writes a repeating pattern to it and checks every byte. If everything works, it won't print anything.

For C, we need a shared library. [Cargo.toml](Cargo.toml) already specifies `cdylib`, so we only have to enable the `preload` feature. We'll also compile a program that calls `free(NULL)`. Since that is the only call to `free` in the program, Clang might remove it, so we pass `-fno-builtin` to stop that.

```sh
cargo build --release --features preload
printf '#include <stdlib.h>\nint main(void) { free(NULL); }\n' | clang -g -O0 -fno-builtin -x c - -o probe
```

On Linux the library exports `malloc`, `free` and friends under their usual names.

```sh
LD_PRELOAD="$PWD/target/release/libkjmalloc.so" ./probe
```

On my Mac they're called `kj_malloc`, `kj_free`, etc. There's a [table](src/cffi.rs) in the `__DATA,__interpose` section of the library that tells the dynamic linker which function goes with which.

```sh
DYLD_INSERT_LIBRARIES="$PWD/target/release/libkjmalloc.dylib" ./probe
```

It ran and printed nothing. So did the same program without kjmalloc. How could I tell which `free` it had called?

## Debugging

We could set `DYLD_INSERT_LIBRARIES` and run [LLDB](https://lldb.llvm.org/use/map.html), but then we'd be trying to run the debugger with our allocator too. Instead we can ask LLDB to set it just for `probe`. Substitute the path printed by `echo "$PWD/target/release/libkjmalloc.dylib"` below.

```text
$ lldb ./probe
(lldb) settings set target.env-vars DYLD_INSERT_LIBRARIES=/absolute/path/to/libkjmalloc.dylib
(lldb) breakpoint set -n main
(lldb) run
(lldb) breakpoint set -n kj_free
(lldb) continue
(lldb) register read x0
(lldb) bt 3
```

I stopped at `main` first because by then the library was loaded and I could skip any calls made while the program was starting up. The top two frames of the backtrace were `libkjmalloc.dylib`'s `kj_free` and my program's `main`. On this arm64 Mac the first pointer argument was in `x0`. LLDB printed `0x0000000000000000`.

Good thing [`kj_free`](src/cffi.rs) checks for `NULL` before we go looking for a header 16 bytes below address zero.

Let's try the same thing with a pointer we can actually follow. We're going to use the vector from `smoke`, so if we've found the right header we ought to see a capacity of 1,048,576. Set a breakpoint in [`arena::free`](src/arena.rs#L296) just after we've worked out the address of the header. If you stop in a different allocation, use `continue` to get to the next one.

```text
$ lldb target/debug/examples/smoke
(lldb) breakpoint set -f arena.rs -l 296
(lldb) run
(lldb) frame variable p block
(lldb) frame variable *block
(lldb) memory read -fx -s8 -c4 block
(lldb) bt 5
```

![LLDB found capacity, next, magic and padding in the 32 bytes between 0x1001a82d0 and the vector at 0x1001a82f0.](images/header.svg)

The pointer to the vector was `0x1001a82f0`. Subtracting 16 would have put me at `0x1001a82e0`. When I looked at the eight bytes there in hex I got `0x4b4a`. That's the magic number we put in the header in debug builds! If I'd treated it as the capacity I'd have concluded that my 1 MiB vector fit in 19,274 bytes.

The actual block started at `0x1001a82d0`. LLDB showed a capacity of 1,048,576, a null `next` pointer and the magic number. The backtrace went through Rust's deallocator to the code that drops the vector. So I was looking at the right allocation after all.

What happened to the other eight bytes? The three fields take 24 bytes. The struct has 16-byte alignment, so the compiler pads it out to 32. The last eight bytes I printed didn't belong to any field. In a release build, the magic field goes away and the other two fields fit in 16 bytes. Backing up by one `Block` works in both builds.

I also learnt the limits of that magic number. The debug check in `arena::capacity` can catch an unexpected value when the C interface looks up the capacity. Freeing the block doesn't change the marker. If I free the same block twice, the marker won't tell me I've just linked the block to itself.

Some of the hardest bugs to track down happened before `main`. My first attempt at protecting the arena used `std::sync::Mutex`. On the Mac build I was debugging, initialising the mutex itself needed heap memory. Getting that memory meant calling my allocator, which tried to take the same mutex again. The stack kept growing until the program crashed. It was the same problem we'd run into trying to allocate a list node with our own `malloc`.

The other surprise was a write to the arena that stopped with `SIGBUS`. I'd put the initial, all-zero arena in an immutable static. In that build it landed in read-only memory. The [`UnsafeCell`](https://doc.rust-lang.org/std/cell/struct.UnsafeCell.html) around the arena now tells Rust that the contents can change through a shared reference. I still need the lock to keep two threads from changing them at once.

## Exercises

A few things to try if you've got the code open. You can run the [unit tests](src/lib.rs) and [concurrency tests](tests/concurrent.rs) with `cargo test` and `cargo test --release`.

1. Free two blocks of the same size, only one of which is aligned to 1,024 bytes. Ask for that alignment with Rust's `Layout`. In which order do you have to free the blocks to get the allocator to skip the aligned one?
2. Free an 8,192-byte block and ask for 2,048 bytes. Now try shrinking a live 8,192-byte block to 2,048 with `realloc`. How much space is left for the next allocation in each case? Try both builds.
3. Free B and C and ask for 96 bytes. In a release build we have 64 bytes in B, 16 in C's header and another 16 in C. How would you find out they're neighbours now that they're on different lists?
4. On my Mac `sysctl -n hw.pagesize` printed 16,384. [`kj_valloc`](src/cffi.rs) asks for 4,096-byte alignment. Can you come up with a sequence of allocations that makes it return a pointer that isn't page aligned?

## Benchmarks

My first attempt at benchmarking kjmalloc against the system allocator was remarkably successful at measuring the system allocator twice.

I'd set `DYLD_INSERT_LIBRARIES` before `/usr/bin/time`. When I used `dladdr` in a little C program to see where `malloc` lived, it said `libsystem_malloc.dylib`. Running `/usr/bin/time` first and using `env` to set the variable for the program being timed finally got me `kj_malloc` in `libkjmalloc.dylib`.

### Results from 15 December 2026

These runs used [the single-list allocator](https://github.com/krjadhav/kjmalloc/tree/80a85ed). The bins, block splitting and changes to `realloc` and `calloc` all came later.

I ran the [mimalloc-bench workloads](https://github.com/daanx/mimalloc-bench/tree/79054440fe3de71e812dd53fbdae2d294cc96c67/bench) on 15 December 2026 on a MacBook Pro with an Apple M3 Max, 14 CPU cores and 36 GiB of memory. It was running macOS 15.8.2 (24H230) on arm64. I used Rust 1.94.1, a release build of kjmalloc v0.2.3 with `preload`, and Homebrew's mimalloc 3.7.2 and jemalloc 5.4.0.

Each number is the median of three runs. I ran the four allocators in the order shown, one program at a time, then repeated the round twice. The [individual results](bench/m3-max-2026-12-15.csv) include elapsed time and maximum resident set size in bytes. I stopped each run that reached 75 seconds. A timeout means all three attempts reached that limit. In the CSV, `sys`, `kj`, `mi` and `je` correspond to the four columns below.

| Throughput, higher is better | macOS | kjmalloc | mimalloc | jemalloc |
| --- | ---: | ---: | ---: | ---: |
| `xmalloc-test`, million frees/s | 136.762 | 4.085 | 385.727 | 191.012 |
| `larson`, million operations/s | 44.752 | 3.893 | 149.266 | 176.179 |

| Elapsed time in seconds, lower is better | macOS | kjmalloc | mimalloc | jemalloc |
| --- | ---: | ---: | ---: | ---: |
| `cfrac` | 3.14 | 2.55 | 2.38 | 3.59 |
| `malloc-large` | 1.65 | 0.29 | 0.20 | 2.46 |
| `mstress` | 7.52 | timeout | 3.27 | 6.43 |
| `alloc-test` | 20.90 | 60.11 | 2.37 | 2.62 |
| `cache-thrash` | 0.15 | 0.15 | 0.16 | 0.16 |

`malloc-large` took 0.29 seconds with kjmalloc and 1.65 with the system allocator. It picks one of 20 slots, replaces the buffer in it with a new one between 5 and 25 MiB and does that 2,000 times. With only a handful of buffers in use at once there's a good chance of finding a big enough block on the free list.

![malloc-large took 0.29 seconds with kjmalloc and peaked at 1,480 MiB. System malloc took 1.65 seconds and peaked at 1,014 MiB.](images/large.svg)

The median peak resident set with kjmalloc was about 466 MiB higher than the system allocator's. Even mimalloc, which finished in 0.20 seconds, used only about 595 MiB at its peak. That measurement includes the whole process. It doesn't tell me exactly how many bytes were sitting on my free list.

In `xmalloc-test` four threads allocate batches of 64-byte objects and four others free them. So even if every request finds a suitable block at the head of the list, eight threads are trying to change that same pointer. The three kjmalloc runs managed 3.896, 4.085 and 4.316 million frees per second. The difference between those runs is small compared to the gap I was trying to explain.

### Profiling on the Mac

I got curious about what `mstress` was doing while I waited for it to finish. I took a two-second sample of the first kjmalloc attempt about 42 seconds in, using `sample <pid> 2 1 -file mstress.txt`. That asks the Mac to collect thread stacks at one-millisecond intervals. Of the eight workers I asked for, six appeared in this sample along with the main thread.

| Where the stack ended | Observations |
| --- | ---: |
| kjmalloc's Rust `GlobalAlloc::alloc` | 7,479 |
| `kj_free` | 2,189 |
| Main thread waiting for a worker | 1,612 |

I almost read the first row as time spent looking for free blocks. Then I looked at the instructions with `otool -tvV target/release/libkjmalloc.dylib`. In this build, 60 bytes into the allocation function was a load of the lock flag. At offset 136 was the load of the next pointer in the list. Both addresses turned up in the sample. In `kj_free`, offset 44 was another read of that same flag.

That made the long search a little more interesting. A thread doing the search holds the lock for the whole walk. A second thread can spend that time trying to give it exactly the block it's looking for. The counts above include waiting threads, so I can't use them to say what fraction of CPU time went into the search.

The system allocator managed about 33 times as many frees per second as kjmalloc. To see what the threads were doing, I sampled a separate run of `xmalloc-test` for two seconds. Of the 6,508 stack samples from the four threads doing the freeing, 4,952 showed them waiting on a condition variable for a batch of objects. That's about 76%. All that time I thought I was measuring how quickly those threads could free things, and for much of the sample they were waiting for something to free.

### Running the benchmark

I used the seven programs built from [mimalloc-bench](https://github.com/daanx/mimalloc-bench) in a sibling directory. [bench/setup.sh](bench/setup.sh) installs dependencies and builds the subset. On a Mac with Git, CMake, Rust and the comparison libraries already installed, these are the steps for a fresh checkout of the same benchmark revision. The Cargo command builds whichever version of kjmalloc you have checked out.

```sh
git clone https://github.com/daanx/mimalloc-bench ../mimalloc-bench
git -C ../mimalloc-bench checkout 79054440fe3de71e812dd53fbdae2d294cc96c67
cmake -S ../mimalloc-bench/bench -B ../mimalloc-bench/build -DCMAKE_BUILD_TYPE=Release
cmake --build ../mimalloc-bench/build --target cfrac mstress xmalloc-test alloc-test larson malloc-large cache-thrash
cargo build --release --features preload
```

I changed the order of `time` and `env` from the one in [bench/run.sh](bench/run.sh) for these Mac runs. There's one more difference. I found that `cache-thrash` takes a fifth argument, the concurrency. With only four it printed its usage message and exited with status 1. That explained a suspiciously good time of zero seconds.

Even with that fixed, I couldn't learn much from `cache-thrash`. In the [C++ source](https://github.com/daanx/mimalloc-bench/blob/79054440fe3de71e812dd53fbdae2d294cc96c67/bench/cache-thrash/cache-thrash.cpp) each worker calls `new[]` and `delete[]` in a loop. When I looked at `_worker` with `otool -tvV ../mimalloc-bench/build/cache-thrash`, the calls were gone. The compiler had reduced the inner loop to reads and writes of a byte on the stack. I kept the timings for completeness and left them out of my allocator comparisons.

Here's one round of `xmalloc-test` from the repository root.

```sh
kj="$PWD/target/release/libkjmalloc.dylib"
mi=/opt/homebrew/lib/libmimalloc.dylib
je=/opt/homebrew/lib/libjemalloc.dylib
(
  cd ../mimalloc-bench/build || exit 1
  /usr/bin/time -l /usr/bin/env ./xmalloc-test -w 4 -t 5 -s 64
  for lib in "$kj" "$mi" "$je"; do
    /usr/bin/time -l /usr/bin/env DYLD_INSERT_LIBRARIES="$lib" ./xmalloc-test -w 4 -t 5 -s 64
  done
)
```

For the other runs I substituted the commands below. I used a separate 75-second limit per process for the measurements. The shell example above lets each command finish.

| Program and arguments | What I recorded |
| --- | --- |
| `./xmalloc-test -w 4 -t 5 -s 64` | The program's `free/sec` in millions |
| `./larson 5 8 1000 1000 50 1 4` | `Throughput` divided by one million |
| `./cfrac 17545186520507317056371138836327483792789528` | Elapsed time to factor the number |
| `./malloc-large` | Elapsed time and maximum resident set size |
| `./mstress 8 400 50` | Elapsed time for 50 iterations at 400% load per thread |
| `./alloc-test 4` | Elapsed time with four threads |
| `./cache-thrash 4 1000 1 2000000 4` | Elapsed time for the optimised loop with four threads |

The [full suite](bench/full-bench.sh) is a separate Linux experiment. That script installs packages, builds the comparison allocators and benchmarks, and attempts to change CPU power settings. I haven't included any Linux results here.

## Progress so far

I started with [v0.1.0](https://github.com/krjadhav/kjmalloc/commit/5b5bcc4), which forwarded allocations to libc. That let me run a Rust program and build a shared library before I'd worked out how to manage a single block myself.

In [v0.2.0](https://github.com/krjadhav/kjmalloc/commit/226a1f8) the arena took over. That's when I ran into the recursive allocation and the read-only static. [v0.2.1](https://github.com/krjadhav/kjmalloc/commit/88b5c9f) added the Mac interposers and the benchmark runner. [v0.2.2](https://github.com/krjadhav/kjmalloc/commit/cd704b4) and [v0.2.3](https://github.com/krjadhav/kjmalloc/commit/ae7c584) added the full Linux run and fixed problems setting it up under WSL.

Since then, 64-byte blocks have got their own list, but there's still just one lock. You can play around with [the smaller benchmarks](examples/free_list_bench.rs) without having to install any of the other allocators.

```sh
cargo run --release --example free_list_bench
```

In `buried` we hide 2,048 free 512-byte blocks under 8,192 smaller ones and then ask for 512 bytes. With the bins we can skip all 8,192 in one go. In `contention` we keep the size fixed at 64 bytes and vary the number of threads from one to eight.

What if we gave each thread its own free list? That sounds quite reasonable until we try `xmalloc-test` again. If one thread does all the allocating and another does all the freeing, how do we get the blocks back to the thread that's going to need them?

Two approaches I've been reading about are [mimalloc's separate lists for local and concurrent frees](https://github.com/microsoft/mimalloc#readme) and [TCMalloc's per-CPU caches](https://google.github.io/tcmalloc/design.html).
