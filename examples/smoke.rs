#[global_allocator]
static ALLOC: kjmalloc::Kjmalloc = kjmalloc::Kjmalloc;
fn main() {
    let mut data = vec![0u8; 1 << 20];
    for (i, b) in data.iter_mut().enumerate() {
        *b = i as u8;
    }
    assert!(data.iter().enumerate().all(|(i, b)| *b == i as u8));
}
