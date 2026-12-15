# kjmalloc

Let's write a simple `malloc` and see if we can get it to beat the system allocator on a benchmark.

I got a different answer depending on which benchmark I ran. On my M3 Max, `malloc-large` took 0.29 seconds with kjmalloc and 1.65 seconds with the system allocator. Then I tried allocating 64 bytes on one thread and freeing them on another. The system allocator managed about 33 times as many frees per second. How could the same few lines of code do so well in one case and so badly in the other?

[kjmalloc](src/lib.rs) is my attempt at writing a heap allocator in Rust. As of v0.2.3, I can use it for a Rust program or load it into an existing C program. It has one arena, one list of free blocks and one lock. It keeps everything it maps until the process exits. I'm still learning what that costs. [The measurements and profiles are below](#benchmarks).

Malloc's function signature is `void *malloc(size_t size);`.

It takes as input a number of bytes and returns a pointer to a block of memory of that size. There are a number of ways we can implement this. The simplest one I could think of was to keep a pointer to the first unused byte. When a program asks for some space, save the pointer, advance it by the number of bytes the program asked for and return the saved pointer.

Where do we get that first pointer?

One way of doing this on a system with `sbrk` is to ask for the current top of the heap with `sbrk(0)`. A successful `sbrk(size)` moves the top up by `size` bytes and returns a pointer to the previous top. What I liked about this was that the return value was just the pointer I wanted to give the caller.

The SDK on my Mac marks `sbrk` as deprecated. In kjmalloc, [the arena](src/arena.rs) asks for a private, anonymous mapping with [`mmap`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/mmap.2.html). "Anonymous" means I don't have to supply a file to back the mapping. I ask for read and write access and let the OS pick the address. If the call fails, `mmap` returns `MAP_FAILED`, which kjmalloc translates into a null pointer.

Now I can do the same little trick with a pointer of my own. I call it `cursor` and keep a count of the bytes `remaining`. The first ordinary request gets a 2 MiB mapping. On this Mac, `sysctl -n hw.pagesize` returned 16,384, so that's 128 pages. I can make quite a few small allocations before I have to ask the OS for anything again.

![A 2 MiB mapping enlarged to show the header, a 24-byte request, eight spare bytes and the next available address.](images/mapping.svg)

There are two things in that picture that the simple version doesn't explain. Why did we skip the first 16 bytes? And why did we advance the cursor by 48 bytes when we only asked for 24?

To answer the first question I had to figure out how `free` works. Free's prototype is `void free(void *ptr);`.

When `free` is passed a pointer that was previously returned from `malloc`, it's supposed to free the space. But given a pointer to something allocated by our `malloc`, we have no idea what size block is associated with it. Where do we store that? If we had a working `malloc`, we could allocate some space and store it there, but we're going to run into trouble if we need to call `malloc` to reserve space each time we call `malloc` to reserve space.

A common trick to work around this is to store some information about a memory region in space that we squirrel away just below the pointer that we return. Say the cursor is currently at `0x1000` and we ask for `0x400` bytes. Our simple allocator would return a pointer to `0x1000`. If we instead save `0x10` bytes to store information about the block, we advance the cursor by `0x410` bytes and return a pointer to `0x1010`, hiding our 16-byte header from the code that's calling `malloc`.

That lets us find a block, but then what? Say we allocate three blocks and free the one in the middle. Even if we were willing to copy everything above the newly freed region down to fill the hole, there's no way to notify all of the code with pointers into those blocks that those pointers need to be adjusted. And the middle block might share a page with both of its neighbours.

Instead, we can mark that the block has been freed without returning it to the OS, so that future calls to `malloc` can reuse the block. There are a lot of possible solutions to that. I picked a singly linked list for simplicity.

For each block, I ended up needing just two things in a release build.

| Field | What I keep there |
| --- | --- |
| `capacity` | How many bytes the block can hold, excluding the header |
| `next` | A pointer to the next block while this one is on the free list |

Each of these takes up eight bytes on my Mac. There's a magic number here for debugging purposes too, which I'll come back to. I thought I'd also need a flag to tell me whether a block was free. Then I realised I was only ever going to walk the list looking for free blocks. Why put the others on it?

The head of the list is `arena.free`. Initially it's null. For our `malloc`, we want to reuse free space if possible, allocating space when we can't reuse existing space. Given that we have this linked list structure, checking if we have a free block and returning it is fairly straightforward.

I tried the following sequence against a fresh release build of the arena. I asked for 24, 64 and 16 bytes, in that order. I'll call the blocks A, B and C. The pointers I got back were 16, 64 and 144 bytes from the start of the mapping.

![A, B and C in address order. Freeing B and then C puts C first. A 24-byte request skips C and takes B off the list.](images/first-fit.svg)

I freed B and then C. Each call to `free` puts a block at the head of the list, so the first block we'll look at is C. Now let's ask for another 24 bytes.

* C has room for 16 bytes. Keep going.
* B has room for 64 bytes. Its data pointer also has the alignment we need. Change C's `next` to point to whatever followed B, in this case nothing.
* Return B's old data pointer. When I asked for eight bytes next, I got C back.

That's first fit. If I'd freed C and then B, even an eight-byte request would have taken B. I was surprised at how much the order of two calls to `free` could matter. The block I got for my 24 bytes still had a capacity of 64. The other 40 bytes were unavailable to anyone else until I freed it again.

If we don't find a free block, we go back to the cursor. Here's where the other eight bytes in the first picture come from. The arena rounds the requested size up to a multiple of 16 and aligns the data pointer to at least 16 bytes. So a 24-byte request takes 32 bytes of space plus the 16-byte header.

Rust's [`Layout`](https://doc.rust-lang.org/std/alloc/struct.Layout.html) tells me both how much space the caller wants and how the address has to be aligned. Those turned out to be two quite different questions. I tried asking for 31 bytes with an alignment of 1,024 just after the sequence above. The cursor was at offset 160. The next suitable data address was at offset 1,024. The header went at 1,008, leaving 848 bytes between the cursor and the header. The new cursor was at 1,056.

I originally found the extra `align - 1` in the space calculation puzzling. In the worst case, the address just after the header is one byte past a suitable boundary. We'd have to skip 1,023 bytes to get to the next one. So kjmalloc checks that there's room for the rounded size, the header and that worst-case padding. It only advances the cursor by what it actually used.

If that check fails for lack of room, the arena maps the larger of 2 MiB and the space it calculated. It checks the additions for overflow first. The tail of the previous mapping is now out of reach of the cursor. Blocks we already handed out from that mapping can still come back through the free list.

For anyone who isn't familiar with pointer arithmetic, the reason we can return `block.add(1)` is that `block` is a pointer to a `Block`. Adding one advances the address by the size of one whole `Block`. I found the reverse operation much easier to remember once I'd seen the two addresses in a debugger.

If we just wanted a `malloc` without a `free`, we could have used our original, much simpler allocator. So let's write `free`!

The [C entry point](src/cffi.rs) checks for a null pointer first. It's valid to call `free(NULL)`. Otherwise, the arena casts the data pointer back to a pointer to a `Block` and backs up by one block. It sets the block's `next` to the old head of the list and makes the block the new head. That's all it takes. There's no search on the way in.

There's a catch. What happens if two threads both read the old head before either has written the new one? Whichever writes last can lose the other thread's block. And if two threads both take the same block off the list, things get considerably worse.

For now, every trip through the list and every change to the cursor takes the same spinlock. One thread changes an atomic flag from false to true. The others keep checking it until they can take the lock. Dropping the guard clears the flag. Even a thread that just wants to put a block back can end up waiting for another thread to walk the entire list.

Now that we've got `malloc` and `free`, we can write programs using our custom memory allocator! But before we can drop our allocator into existing code, we'll need to implement a couple more common functions, `realloc` and `calloc`. Calloc clears the memory before returning it, so let's look at `realloc` first.

Realloc's function prototype is `void *realloc(void *ptr, size_t size);`.

If we pass `realloc` a null pointer, it's supposed to act just like `malloc`. If we pass it a previously allocated pointer, we want to adjust the size of the block and keep as much of its contents as will fit.

![Rust realloc copies the first 24 bytes into a new 48-byte allocation. The old block has eight spare bytes that aren't part of the old layout.](images/realloc.svg)

I thought I'd have to work out whether the next block was free before I could make this work. It turns out I can just allocate a new block, copy the data and free the old one. The order matters. If I can't get the new block, I return a null pointer and the caller still has the original allocation.

The [Rust implementation](src/lib.rs) knows the old layout. When growing 24 bytes to 48, it copies 24 bytes. Going the other way, it also copies 24 bytes. The C version only knows the old capacity, so for a fresh 24-byte request rounded to 32, it can copy 32 bytes when growing to 48. Only the original 24 bytes have contents the caller can count on. Both paths currently move the allocation even when it would fit where it is.

Zero took a little more care. kjmalloc's C wrapper treats `malloc(0)` as a request for at least one byte. For a non-null pointer, its `realloc(p, 0)` frees the block and returns null. I learnt that [C23 makes that call undefined](https://www.man7.org/linux/man-pages/man3/malloc.3.html#HISTORY), so I use `free(p)` when that's what I mean. Rust's [`GlobalAlloc` contract](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html) requires a nonzero size for `alloc` and a nonzero new size for `realloc`.

And now for `calloc`, which takes a count and the size of each element. What happens if the multiplication overflows? If the product won't fit in a `usize`, wrapping around could give me a very small allocation for a very large array. `kj_calloc` checks the product, allocates the result and clears that many bytes if the allocation succeeded. Reusing B from the example above helped me see why I couldn't rely on getting zeroes from a fresh mapping every time.

Now that we have something that kinda works, we can use it with an existing program. In the case of a dynamically linked C program, we might not even have to recompile it!

First, I wanted a program small enough that I'd know what it was supposed to do. [The smoke example](examples/smoke.rs) allocates a 1 MiB vector, writes a repeating pattern of bytes and checks every byte. These are the two lines I used to tell Rust which allocator to use.

```rust
#[global_allocator]
static ALLOC: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
```

I ran it with `cargo run --example smoke`. It exits quietly if everything matches. To try the C interface, I built the shared library with `cargo build --release --features preload`. Cargo uses the `cdylib` setting in [Cargo.toml](Cargo.toml) to produce a library that a program written in another language can load.

On Linux, kjmalloc exports functions called `malloc`, `free` and so on. For a locally built test program called `probe`, the command is `LD_PRELOAD="$PWD/target/release/libkjmalloc.so" ./probe`.

On my Mac, the functions have names like `kj_malloc`. There's a table in the library's `__DATA,__interpose` section that pairs each replacement with the function I want it to replace. I used this little program to see what happens when I pass a null pointer to `free`. I compiled it with `-fno-builtin` so Clang would leave the call in.

```sh
printf '#include <stdlib.h>\nint main(void) { free(NULL); }\n' | clang -g -O0 -fno-builtin -x c - -o probe
DYLD_INSERT_LIBRARIES="$PWD/target/release/libkjmalloc.dylib" ./probe
```

It ran and printed nothing. So did the same program without kjmalloc. How could I tell which `free` it had called?

## Debugging

Let's talk about debugging! I wanted to answer two questions. Did my program actually get to `kj_free`? And when I did have a block to free, could I get back to the header from just the pointer?

First, I needed to figure out how to run the program under [LLDB](https://lldb.llvm.org/use/map.html) without also making LLDB use my allocator. I learnt that I could start the debugger normally and set the environment variable for the program it was about to run. I got the absolute path with `echo "$PWD/target/release/libkjmalloc.dylib"` and used it in place of the path below.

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

Now imagine what would happen if I just cast that to a pointer to a `Block` and backed up by one. There's no header there. That's why the null check lives right at the entrance to `kj_free`, before it calls the arena.

Now that we've figured that out, let's try a slightly harder one. Say I forget exactly how much space I set aside for the header. I know there are two eight-byte fields, so surely I can just subtract 16 from the address of the data?

I went back to the Rust example for this one. Cargo's default debug build let me see the local variables. I put the breakpoint on [the line that sets the block's next pointer](src/arena.rs#L130), just after we'd worked out where the header was.

```text
$ lldb target/debug/examples/smoke
(lldb) breakpoint set -f arena.rs -l 130
(lldb) run
(lldb) frame variable p block
(lldb) frame variable *block
(lldb) memory read -fx -s8 -c4 block
(lldb) bt 5
```

![LLDB found capacity, next, magic and padding in the 32 bytes between 0x1001a82d0 and the vector at 0x1001a82f0.](images/header.svg)

The pointer to the vector was `0x1001a82f0`. Subtracting 16 would have put me at `0x1001a82e0`. When I looked at the eight bytes there in hex I got `0x4b4a`. That's the magic number! If I'd treated it as the capacity I'd have concluded that my 1 MiB vector fit in 19,274 bytes.

The actual block started at `0x1001a82d0`. LLDB showed a capacity of 1,048,576, a null `next` pointer and the magic number. The backtrace went through Rust's deallocator to the code that drops the vector. So I was looking at the right allocation after all.

What happened to the other eight bytes? The three fields take 24 bytes. The struct has 16-byte alignment, so the compiler pads it out to 32. The last eight bytes I printed didn't belong to any field. In a release build, the magic field goes away and the other two fields fit in 16 bytes. Backing up by one `Block` works in both builds.

I also learnt the limits of that magic number. The debug check in `arena::capacity` can catch an unexpected value when the C interface looks up the capacity. Freeing the block doesn't change the marker. If I free the same block twice, the marker won't tell me I've just linked the block to itself.

Some of the hardest bugs to track down happened before `main`. My first attempt at protecting the arena used `std::sync::Mutex`. On the Mac build I was debugging, initialising the mutex itself needed heap memory. Getting that memory meant calling my allocator, which tried to take the same mutex again. The stack kept growing until the program crashed. It was the same problem we'd run into trying to allocate a list node with our own `malloc`.

The other surprise was a write to the arena that stopped with `SIGBUS`. I'd put the initial, all-zero arena in an immutable static. In that build it landed in read-only memory. The [`UnsafeCell`](https://doc.rust-lang.org/std/cell/struct.UnsafeCell.html) around the arena now tells Rust that the contents can change through a shared reference. I still need the lock to keep two threads from changing them at once.

## Exercises

Personally, this sort of thing never sticks with me unless I work through some exercises. These are the ones I tried and the ones I'm still working on.

1. **Alignment.** Does a block that has enough space always work? I tried the 31-byte allocation with 1,024-byte alignment in [the alignment test](src/lib.rs). I'd like to try freeing a block with plenty of room but the wrong alignment and checking that the next request skips it. I also found a loose end in `kj_valloc`. It hardcodes 4,096, which doesn't guarantee page alignment on this Mac.
2. **Splitting a block.** How much of B could I give back to the free list? In the release build, 32 bytes of its 64 would go to the new allocation. A second header would cost another 16, leaving room for a 16-byte allocation. In the debug build the second header would eat up the whole remainder. I hadn't expected debugging to change the answer.
3. **Merging blocks.** Suppose I free B and C and then ask for 96 bytes. Neither block can satisfy the request. Together they have 64 bytes, the 16 bytes currently occupied by C's header and another 16 bytes. How do I find those neighbours when I can free the blocks in any order? I'd also have to know that both came from the same mapping.
4. **Finding bugs.** I ran `cargo test` and `cargo test --release`. Both passed two unit tests, two [integration tests](tests/concurrent.rs) and a doctest. One integration test runs 10,000 allocation cycles. The other starts eight threads and runs 200 rounds apiece. It calculates checksums but only checks that each thread came back with a nonempty result. I'd like to keep several buffers alive, write a different pattern to each and check every pattern again after the other threads have freed their buffers.

## Benchmarks

So, did we manage to beat the system allocator on a benchmark?

The first set of numbers looked remarkably similar. I thought that might mean the programs spent most of their time doing something other than allocating memory. Then I tried looking up the address of `malloc` with `dladdr` in a small C program.

With `DYLD_INSERT_LIBRARIES` set **before** `/usr/bin/time`, I got `malloc` in `libsystem_malloc.dylib`. When I ran `/usr/bin/time` first and used `env` to set the variable for the program being timed, I got `kj_malloc` in `libkjmalloc.dylib`. I'd been timing the system allocator under kjmalloc's name. That also explained why the old numbers were so close.

### Current results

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

The result I liked best at first was `malloc-large`. It picks one of 20 slots, replaces the buffer in it with a new one between 5 and 25 MiB and does that 2,000 times. With only a handful of buffers in use at once there's a good chance of finding a big enough block on the free list.

![malloc-large took 0.29 seconds with kjmalloc and peaked at 1,480 MiB. System malloc took 1.65 seconds and peaked at 1,014 MiB.](images/large.svg)

Then I looked at the other half of the picture. kjmalloc finished quickly, but its median peak resident set was about 466 MiB higher than the system allocator's. Even mimalloc, which finished in 0.20 seconds, used only about 595 MiB at its peak. That measurement includes the whole process. It doesn't tell me exactly how many bytes were sitting on my free list.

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

I went back to the question I started with and sampled a separate run of `xmalloc-test` for two seconds. Of the 6,508 stack samples from the four threads doing the freeing, 4,952 showed them waiting on a condition variable for a batch of objects. That's about 76%. All that time I thought I was measuring how quickly those threads could free things, and for much of the sample they were waiting for something to free.

### Running the benchmark

I used the seven programs built from [mimalloc-bench](https://github.com/daanx/mimalloc-bench) in a sibling directory. [bench/setup.sh](bench/setup.sh) installs dependencies and builds the subset. On a Mac with Git, CMake, Rust and the comparison libraries already installed, these are the steps for a fresh checkout of the same revision.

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

The next experiment I'd like to try is to give 64-byte blocks their own list. I'd keep the same lock and run `xmalloc-test` again. If every request is already finding a block right at the head, shortening the list might do very little. I could check that by counting how many blocks I visit on each request.

Then I'd try giving each thread a small supply of blocks. Reading about [mimalloc's separate lists for local and concurrent frees](https://github.com/microsoft/mimalloc#readme) and [TCMalloc's per-CPU caches](https://google.github.io/tcmalloc/design.html) left me with a question I hadn't thought to ask when I started. If one thread does all the allocating and another does all the freeing, how do I get the blocks back to the thread that's going to need them?
