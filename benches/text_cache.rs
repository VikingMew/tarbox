use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use uuid::Uuid;
fn lookup(c: &mut Criterion) {
    let cache = tarbox::cache::text_cache();
    let key = (Uuid::new_v4(), Uuid::new_v4());
    cache.insert(key, "x".repeat(4096).into());
    c.bench_function("text block hit 4KiB", |b| b.iter(|| cache.get(black_box(&key)).unwrap()));
    let miss = (key.0, Uuid::new_v4());
    c.bench_function("text block miss", |b| b.iter(|| cache.get(black_box(&miss))));
}
criterion_group!(benches, lookup);
criterion_main!(benches);
