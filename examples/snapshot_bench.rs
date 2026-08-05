//! Throwaway benchmark: how long does materializing a window snapshot take,
//! and what does serving a proof from a materialized SMT cost?
//! Run: cargo run --release --example snapshot_bench

use std::time::Instant;

use shielded_csv::ledger::accumulator::{Accumulator, NonInclusionAccumulator};
use shielded_csv::ledger::smt::{SmtAccumulator, key_of};
use shielded_csv::poseidon::hash_bytes;

fn main() {
    // Raw Poseidon throughput, the primitive everything else is built from.
    let n_hashes = 10_000u64;
    let start = Instant::now();
    let mut acc = [0u8; 32];
    for i in 0..n_hashes {
        acc = hash_bytes(&i.to_le_bytes());
    }
    let per_hash = start.elapsed() / n_hashes as u32;
    println!("poseidon hash_bytes: {per_hash:?}/hash ({acc:02x?}...)\n");

    for &n in &[100usize, 1_000, 10_000, 100_000] {
        let items: Vec<[u8; 32]> = (0..n as u64)
            .map(|i| hash_bytes(&i.to_le_bytes()))
            .collect();

        // Rebuild: what a snapshot-cache miss costs.
        let start = Instant::now();
        let mut smt = SmtAccumulator::new();
        smt.batch_append(items.iter().copied());
        let build = start.elapsed();

        // Proof generation from a materialized snapshot: what a cache hit costs.
        let absent = key_of(&hash_bytes(b"absent"));
        let start = Instant::now();
        let reps = 100u32;
        for _ in 0..reps {
            let proof = smt.get_non_inclusion_proof(&absent);
            std::hint::black_box(proof);
        }
        let prove = start.elapsed() / reps;

        println!(
            "n={n:>6} nullifiers: rebuild {build:>12?} ({:>10?}/insert), non-incl proof {prove:?}",
            build / n as u32,
        );
    }
}
