//! Seeded request data for the k6 load scripts in `load/`: valid signed sigils
//! for `POST /tx`, signed backup uploads for `PUT /backup/{key}`, and the
//! shared backup content they sign.
//!
//! ```sh
//! cargo run --release -p glass-cli --example load_data -- <out-dir> [sigils] [cas-keys] [cas-steps] [fill-keys] [seed] [origin]
//! ```
//!
//! Writes `sigils.json` (`[[nullifier, transaction]]`), `cas.json` (`[[key,
//! step, previous, signature, length]]`, each key's chain of uploads in order),
//! `fill.json` (`[[key, signature, length]]`, a first upload each) and
//! `content.bin`, all hex. Each upload is signed for the courier at `origin`
//! (default `http://localhost:18080`, `load/profile.sh`'s node). A backup is the first `length` bytes of
//! `content.bin`; its upload body is `previous ‖ signature ‖ backup`. The sigils are anchored at the genesis root, so a node accepts
//! them until `A` blocks have passed.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use glass_core::backup::{backup_digest, sign_backup};
use glass_core::hash::{ZERO_DIGEST, hash_bytes};
use glass_core::ledger::StateRoot;
use glass_core::resource::id::IDSeed;
use glass_core::testing::sigil_anchored;
use glass_core::transaction::{Transaction, TxProof};

const CONTENT_BYTES: usize = 1024 * 1024;
/// Backup sizes of the fill keys, cycled: 4 KiB, 32 KiB, 256 KiB, 1 MiB.
const FILL_SIZES: [usize; 4] = [4 << 10, 32 << 10, 256 << 10, CONTENT_BYTES];

fn main() {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().expect("usage: load_data <out-dir> ..."));
    let mut number = |default: u64| args.next().map_or(default, |s| s.parse().unwrap());
    let (sigils, cas_keys, cas_steps) = (number(100_000), number(64), number(1000));
    let (fill_keys, seed) = (number(1_200), number(1));
    let origin = args
        .next()
        .unwrap_or_else(|| "http://localhost:18080".into());
    fs::create_dir_all(&out).unwrap();

    // Hash-expanded from the seed, so equal seeds give equal files.
    let content: Vec<u8> = (0u64..)
        .flat_map(|i| hash_bytes(&[seed.to_le_bytes(), i.to_le_bytes()].concat()))
        .take(CONTENT_BYTES)
        .collect();
    fs::write(out.join("content.bin"), &content).unwrap();

    let mut json = String::from("[");
    for i in 0..sigils {
        let sigil = sigil_anchored(u128::from(seed) << 64 | u128::from(i), StateRoot::genesis());
        let tx = Transaction::new(sigil, TxProof).to_bytes();
        let sep = if i == 0 { "" } else { "," };
        write!(
            json,
            "{sep}[\"{}\",\"{}\"]",
            hex::encode(sigil.nullifier().0),
            hex::encode(tx)
        )
        .unwrap();
    }
    fs::write(out.join("sigils.json"), json + "]").unwrap();

    // A key's seed is its place under the run's seed.
    let key_of = |n: u64| {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        bytes[8..16].copy_from_slice(&n.to_le_bytes());
        IDSeed(bytes).backup_key()
    };
    // One row per upload, so a k6 script reads one at a time.
    let mut cas = Vec::new();
    for k in 0..cas_keys {
        let key = key_of(k);
        let mut previous = ZERO_DIGEST;
        for s in 0..cas_steps as usize {
            // Each step is a different length, so a different hash.
            let backup = &content[..8192 + s];
            let signature = sign_backup(&key, &origin, &previous, backup);
            cas.push(format!(
                "[\"{}\",{s},\"{}\",\"{}\",{}]",
                hex::encode(key.derive_pubkey().to_bytes()),
                hex::encode(previous),
                hex::encode(signature.0.as_ref()),
                backup.len()
            ));
            previous = backup_digest(backup);
        }
    }
    fs::write(out.join("cas.json"), format!("[{}]", cas.join(","))).unwrap();
    let fill: Vec<String> = (0..fill_keys)
        .map(|n| {
            let key = key_of(1 << 32 | n);
            let backup = &content[..FILL_SIZES[n as usize % FILL_SIZES.len()]];
            let signature = sign_backup(&key, &origin, &ZERO_DIGEST, backup);
            format!(
                "[\"{}\",\"{}\",{}]",
                hex::encode(key.derive_pubkey().to_bytes()),
                hex::encode(signature.0.as_ref()),
                backup.len()
            )
        })
        .collect();
    fs::write(out.join("fill.json"), format!("[{}]", fill.join(","))).unwrap();
}
