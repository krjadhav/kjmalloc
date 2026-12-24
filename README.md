# kjmalloc

Say we allocate 24 bytes.

```c
void *p = malloc(24);
free(p);
```

There's something a little odd about the second line. We had to tell `malloc` how much space we wanted, but we didn't have to tell `free` how much space we were giving back. How does it know?

[kjmalloc](src/lib.rs) is my attempt at writing `malloc` and `free` in Rust. You can [try it with a Rust or C program](#trying-it-out) or skip ahead to [the benchmarks](#benchmarks).

Malloc's function signature is `void *malloc(size_t size);`.

It takes as input a number of bytes and returns a pointer to a block of memory of that size. There are a number of ways we can implement this. Suppose somebody's given us 2 MiB of memory to do whatever we like with. We can keep a pointer to the beginning of this region and, each time somebody asks us for some memory, return the pointer and increment our copy of it by the number of bytes they asked for. We'll call our copy `cursor`.

Where do we get the 2 MiB? On systems that support `sbrk`, we could call `sbrk(0)` to find out where the heap ends. In fact, if we call `sbrk` with the number of bytes we want and it succeeds, it'll extend the heap and return the old end of the heap for us.

`sbrk` is deprecated on my Mac, so I used [`mmap`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/mmap.2.html). We ask for a private, anonymous mapping that we can read from and write to. This way we don't have to open a file to map or figure out where to put it. If `mmap` returns `MAP_FAILED`, our `malloc` returns `NULL`.

Here's what the first call to `malloc(24)` actually does in a release build on my Mac.

![A 2 MiB mapping enlarged to show the header, a 24-byte request, eight spare bytes and the next available address.](images/mapping.svg)

We've used up 48 bytes already! Let's account for the first 16 by going back to `free`.

Free's prototype is `void free(void *ptr);`.

When `free` is passed a pointer that was previously returned from `malloc`, it's supposed to free the space. But given a pointer to something allocated by our `malloc`, we have no idea what size block is associated with it. Where do we store that? If we had a working `malloc`, we could allocate some space and store it there, but we're going to run into trouble if we need to call `malloc` to reserve space each time we call `malloc` to reserve space.

A common trick to work around this is to store some information about a memory region in space that we squirrel away just below the pointer that we return. Say the cursor is currently at `0x1000` and we ask for `0x400` bytes. Our simple allocator would return a pointer to `0x1000`. If we instead save `0x10` bytes to store information about the block, we advance the cursor by `0x410` bytes and return a pointer to `0x1010`, hiding our 16-byte header from the code that's calling `malloc`.

We can get at the header again with `p.cast::<Block>().sub(1)` in Rust. The cast is important here. Subtracting one from a pointer to a `Block` backs us up by the size of a whole `Block`. We'll see why that's handy when we [run this under a debugger](#debugging).

What do we do with the space once we've found it? If we only ever freed things in the reverse order in which we allocated them, we could just move `cursor` back. But say we allocate three blocks, A, B and C, and free B. If we move `cursor` back to B, a sufficiently large request will overwrite C.

Instead, we can mark that the block has been freed without returning it to the OS, so that future calls to `malloc` can reuse the block. There are a lot of possible solutions to that. I picked a singly linked list for simplicity.

The nice thing about having set aside some space for the size is that we can squirrel away a pointer there too. Here's the release build's header from [arena.rs](src/arena.rs).

```rust
#[repr(C, align(16))]
struct Block {
    capacity: usize,
    next: *mut Block,
}
```

`capacity` tells us how many bytes we can give the caller. We only have a use for `next` when the block is free. On my Mac each field takes up eight bytes.

That leaves us with eight bytes to account for in the picture. Suppose we put the next header immediately after our 24 bytes. It'd start 40 bytes into the mapping, which is a bit of a problem given that we just told Rust we'd put it on a 16-byte boundary. So we round 24 up to 32 and store 32 in `capacity`. Our next header can go at offset 48.

## Reusing a block

For our `malloc`, we want to reuse free space if possible, allocating space when we can't reuse existing space. Given that we have this linked list structure, checking if we have a free block and returning it is fairly straightforward.

Let's give A, B and C sizes of 24, 64 and 16 bytes respectively. Here's how [the version with a single free list](https://github.com/krjadhav/kjmalloc/blob/80a85ed/src/arena.rs) handled the following calls.

```c
free(b);
free(c);
void *d = malloc(24);
```

![A, B and C in address order. Freeing B and then C puts C first. A 24-byte request skips C and takes B off the list.](images/first-fit.svg)

Each time we free a block we stick it at the beginning of the list. So we look at C first. It's too small. B will do, though, so we unlink B by setting C's `next` to B's `next` and return a pointer to B's data. This is called first fit.

Now swap the two calls to `free` and ask for eight bytes. We'll happily give the caller all of B, even though C would've done just fine. And if we ask for 64 bytes immediately afterwards, we'll have to go looking for more space.

What if we kept a separate list for each size? Since we're rounding everything up to a multiple of 16 anyway, we only need 64 lists to cover requests up to 1,024 bytes. That's what the `bins` in [the current arena](src/arena.rs) are for. An eight-byte request starts with the 16-byte bin, so we'll get C whichever way we freed the two blocks.

We check the first block in each bin, starting with the smallest size that'll do. If we don't find a suitably aligned block, we try the original linked list, which now holds blocks larger than 1,024 bytes.

Say the first block we find there has 8,192 bytes and we only want 2,048. We can put another header just past our 2,048 bytes and put the remaining 6,128 bytes back on the list. We do this when a block on the general list is at least four times the rounded request and there's room left for a header and at least 16 bytes of data. We don't yet have a way of joining the pieces back together.

## What if the address matters?

Rust's [`Layout`](https://doc.rust-lang.org/std/alloc/struct.Layout.html) lets us do things like ask for 31 bytes starting at an address divisible by 1,024. B has plenty of room, but its data starts just 64 bytes into our page-aligned mapping. We can't use it.

If we haven't allocated anything past C, `cursor` is at offset 160. We can put the data at 1,024 and the header at 1,008. That's 848 bytes we skip to allocate 31 bytes! We round the 31 up to 32 as usual and leave `cursor` at 1,056.

This is where the `align - 1` in [the calculation](src/arena.rs#L152-L159) comes from. If the first address we could give the caller happened to be one byte past a suitable boundary, we'd have to skip another 1,023 bytes. We check that we have enough space for that much padding, even though we'll generally use less.

If the arithmetic overflows we return a null pointer. If we just run out of room, we ask `mmap` for another 2 MiB or as much as we need, whichever is larger. We lose track of the unused tail of the previous mapping. We can still reuse any blocks we free from it. kjmalloc keeps all its mappings until the process exits.

## Two threads calling free

Suppose two threads are freeing 64-byte blocks. Both read the head of the same bin, store it in their respective `next` fields and make their own block the head. We've just lost whichever block went in first.

For simplicity I put a single spinlock around the whole arena. That also means that while one thread is looking through a long list of large blocks, another thread can be sitting in `free` waiting to put a 16-byte block back in an entirely different list.

## realloc and calloc

Now that we've got `malloc` and `free`, we can write programs using our custom memory allocator! But before we can drop our allocator into existing code, we'll need to implement a couple more common functions, `realloc` and `calloc`. Calloc clears the memory before returning it, so let's look at `realloc` first.

Realloc's function prototype is `void *realloc(void *ptr, size_t size);`.

If we pass `realloc` a null pointer, it's supposed to act just like `malloc`. If we pass it a previously allocated pointer, we want to adjust the size of the block and keep as much of its contents as will fit.

![Rust realloc copies the first 24 bytes into a new 48-byte allocation. The old block has eight spare bytes that aren't part of the old layout.](images/realloc.svg)

Suppose we change our minds about the 24 bytes and decide we want 32. We've already got 32! We can just return the pointer we were passed.

If we want 48, as in the picture, we can `malloc` 48 bytes, copy the contents over and `free` the old block. If `malloc` fails we have to leave the old block alone. Otherwise the caller would lose the very data they were trying to keep.

There's a slight difference between the [Rust](src/lib.rs) and [C](src/cffi.rs) versions here. Rust passes us the old layout, so we know to copy 24 bytes. All we've saved in the header is the capacity, so the C version copies 32 in this example. The caller can only count on the first 24. In either case we stop at the new size if it's smaller.

What about going from 8,192 bytes down to 2,048? We keep the whole block in case we need to grow it again. Ask for 2,032 instead and we'll split off the rest, leaving the pointer alone. For `realloc` we split when the capacity is *more than* four times the rounded new size.

Our C wrapper treats `malloc(0)` as `malloc(1)` and frees a non-null `p` passed to `realloc(p, 0)`, returning `NULL`. Use `free(p)` directly in C code since [C23 leaves that call to realloc undefined](https://www.man7.org/linux/man-pages/man3/malloc.3.html#HISTORY). Rust's [`GlobalAlloc`](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html) requires nonzero sizes for allocation and reallocation.

`calloc` takes the number of elements and the size of each element. We multiply the two, checking for overflow so we don't accidentally allocate a tiny buffer for a very large array.

Do we have to write zeroes to the whole thing? If we got B back, we certainly do. Whoever had it last could've written anything there. But the memory we get from an anonymous mapping is already zeroed and `cursor` only moves forwards. So [`alloc_inner`](src/arena.rs#L103) returns one extra bit of information along with the pointer. If the bytes came straight from `cursor`, we're done.

## Trying it out

Now that we have something that kinda works, we can use it with an existing program. In the case of a dynamically linked C program, we might not even have to recompile it!

For a Rust program we can tell the compiler which allocator to use by adding these two lines. You'll find them at the top of [examples/smoke.rs](examples/smoke.rs).

```rust
#[global_allocator]
static ALLOC: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
```

Run `cargo run --example smoke`. It allocates a 1 MiB vector, writes a repeating pattern to it and checks every byte. If everything works, the program won't print anything.

For C we'll need a shared library. [Cargo.toml](Cargo.toml) already specifies `cdylib`, so all we have to do is enable the `preload` feature. Let's also compile a program that calls `free(NULL)`. The `-fno-builtin` is there to keep Clang from helpfully getting rid of our one and only call to `free`.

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
