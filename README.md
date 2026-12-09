# kjmalloc

kjmalloc is an experimental Rust allocator for studying heap reuse on Apple Silicon and Linux. The first-fit baseline maps 2 MiB chunks, protects its free list with one mutex and copies live bytes when growing an allocation.

Run `cargo run --example smoke` to fill and verify a 1 MiB vector. To use the allocator in a Rust binary, declare a global allocator.

```rust
#[global_allocator]
static HEAP: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
```

Build the C allocation symbols with `cargo build --release --features preload`.

## Benchmarks

Measurements will follow the size-class and cross-thread experiments.
