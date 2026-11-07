//! Compare selective B-tree traversal with the previous full-scan algorithm.
//! Run: cargo run --release --offline --example range_scan
use std::hint::black_box;
use std::time::Instant;

use nutdb::BTreeIndex;

fn main() {
    let mut tree = BTreeIndex::new();
    for i in 0..100_000 {
        tree.insert(format!("key-{i:06}"), "x".repeat(64));
    }
    println!("100,000 keys, 64-byte values, 10-row half-open range, 100 queries/sample");
    println!("In-memory microbenchmark; no disk or durability path is bypassed.");
    for name in ["pruned", "full-scan reference"] {
        let mut samples = Vec::new();
        for _ in 0..5 {
            let start = Instant::now();
            for _ in 0..100 {
                let lower = black_box("key-050000");
                let upper = black_box("key-050010");
                let rows = if name == "pruned" {
                    tree.range(lower, upper)
                } else {
                    tree.entries()
                        .into_iter()
                        .filter(|(key, _)| key.as_str() >= lower && key.as_str() < upper)
                        .collect()
                };
                assert_eq!(rows.len(), 10);
                black_box(rows);
            }
            samples.push(start.elapsed());
        }
        samples.sort_unstable();
        println!(
            "{name}: {:.3} microseconds/query (median of 5 samples)",
            samples[2].as_secs_f64() * 10_000.0
        );
    }
}
