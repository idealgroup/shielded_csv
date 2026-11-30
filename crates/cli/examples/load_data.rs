//! Seeded request data for the k6 load scripts in `load/`: valid signed sigils
//! for `POST /tx`, signed backup uploads for `PUT /backup/{key}`, and the
//! shared backup content they sign.
//!
//! ```sh
//! cargo run --release -p glass-cli --example load_data -- [--config node.toml] [--reuse] [--origin URL] <out-dir> [sigils] [cas-keys] [cas-steps] [fill-keys] [seed]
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

use clap::Parser;
use glass_cli::wallet::NetworkArgs;
use glass_core::backup::{backup_digest, sign_backup};
use glass_core::hash::{Untagged, ZERO_DIGEST, hash};
use glass_core::ledger::StateRoot;
use glass_core::resource::id::IDSeed;
use glass_core::testing::sigil_anchored;
use glass_core::transaction::{Transaction, TxProof};
use glass_node::config::Config;

const CONTENT_BYTES: usize = 1024 * 1024;
/// Backup sizes of the fill keys, cycled: 4 KiB, 32 KiB, 256 KiB, 1 MiB.
const FILL_SIZES: [usize; 4] = [4 << 10, 32 << 10, 256 << 10, CONTENT_BYTES];

#[derive(Parser)]
struct Args {
    out: PathBuf,
    #[arg(default_value_t = 100_000)]
    sigils: u64,
    #[arg(default_value_t = 64)]
    cas_keys: u64,
    #[arg(default_value_t = 1000)]
    cas_steps: u64,
    #[arg(default_value_t = 1200)]
    fill_keys: u64,
    #[arg(default_value_t = 1)]
    seed: u64,
    #[arg(long, default_value = "load/node.toml")]
    config: PathBuf,
    /// Reuse a complete dataset with the same genesis root, counts, and seed.
    #[arg(long)]
    reuse: bool,
    /// The origin of the courier the backups are uploaded to, which each
    /// upload's signature covers.
    #[arg(long, default_value = "http://localhost:18080")]
    origin: String,
}

fn main() -> anyhow::Result<()> {
    generate(Args::parse())
}

fn generate(args: Args) -> anyhow::Result<()> {
    let Args {
        out,
        sigils,
        cas_keys,
        cas_steps,
        fill_keys,
        seed,
        config,
        reuse,
        origin,
    } = args;
    let network = NetworkArgs::default().network(&Config::load(Some(&config))?)?;
    network.consensus.check_bounds()?;
    network.require_identity()?;
    let genesis = StateRoot::of(&network.genesis());
    fs::create_dir_all(&out)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(out.join(".load_data.lock"))?;
    lock.lock()?;
    let stamp = out.join("genesis");
    let expected = format!(
        "genesis={}\nsigils={sigils}\ncas_keys={cas_keys}\ncas_steps={cas_steps}\nfill_keys={fill_keys}\nseed={seed}\n",
        hex::encode(genesis.digest())
    );
    if reuse
        && fs::read_to_string(&stamp).ok().as_deref() == Some(expected.as_str())
        && ["content.bin", "sigils.json", "cas.json", "fill.json"]
            .iter()
            .all(|name| out.join(name).is_file())
    {
        return Ok(());
    }
    if stamp.exists() {
        fs::remove_file(&stamp)?;
    }

    // Hash-expanded from the seed, so equal seeds give equal files.
    let content: Vec<u8> = (0u64..)
        .flat_map(|i| hash(Untagged, &[&[seed.to_le_bytes(), i.to_le_bytes()].concat()]))
        .take(CONTENT_BYTES)
        .collect();
    fs::write(out.join("content.bin"), &content)?;

    let mut json = String::from("[");
    for i in 0..sigils {
        let sigil = sigil_anchored(u128::from(seed) << 64 | u128::from(i), genesis);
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
    fs::write(out.join("sigils.json"), json + "]")?;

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
    fs::write(out.join("cas.json"), format!("[{}]", cas.join(",")))?;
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
    fs::write(out.join("fill.json"), format!("[{}]", fill.join(",")))?;
    fs::write(stamp, expected)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_requires_the_same_counts_and_seed() {
        let out = std::env::temp_dir().join(format!("glass-load-{}", rand::random::<u64>()));
        fs::create_dir(&out).unwrap();
        let config = out.join("node.toml");
        fs::write(&config, include_str!("../../../load/node.toml")).unwrap();
        let run = |sigils, cas_keys, cas_steps, fill_keys, seed| {
            generate(Args {
                out: out.clone(),
                sigils,
                cas_keys,
                cas_steps,
                fill_keys,
                seed,
                config: config.clone(),
                reuse: true,
                origin: "http://localhost:18080".into(),
            })
            .unwrap();
        };
        let rows = |file: &str| {
            serde_json::from_slice::<Vec<serde_json::Value>>(&fs::read(out.join(file)).unwrap())
                .unwrap()
                .len()
        };

        run(1, 1, 1, 1, 1);
        let content = fs::read(out.join("content.bin")).unwrap();
        run(2, 1, 1, 1, 1);
        assert_eq!(rows("sigils.json"), 2);
        run(2, 2, 1, 1, 1);
        assert_eq!(rows("cas.json"), 2);
        run(2, 2, 2, 1, 1);
        assert_eq!(rows("cas.json"), 4);
        run(2, 2, 2, 2, 1);
        assert_eq!(rows("fill.json"), 2);
        run(2, 2, 2, 2, 2);
        assert!(fs::read(out.join("content.bin")).unwrap() != content);

        // A hit leaves the files alone. A legacy stamp forces regeneration.
        fs::write(out.join("sigils.json"), "[]").unwrap();
        run(2, 2, 2, 2, 2);
        assert_eq!(rows("sigils.json"), 0);
        let genesis = NetworkArgs::default()
            .network(&Config::load(Some(&config)).unwrap())
            .unwrap()
            .genesis();
        fs::write(
            out.join("genesis"),
            hex::encode(StateRoot::of(&genesis).digest()),
        )
        .unwrap();
        run(2, 2, 2, 2, 2);
        assert_eq!(rows("sigils.json"), 2);
        fs::remove_dir_all(out).unwrap();
    }

    #[test]
    fn reuse_regenerates_sigils_after_a_marker_change() {
        let out = std::env::temp_dir().join(format!("glass-load-{}", rand::random::<u64>()));
        fs::create_dir(&out).unwrap();
        let config = out.join("node.toml");
        let template = include_str!("../../../load/node.toml");
        let generate_one = |marker: &str| {
            fs::write(&config, template.replace("5c07", marker)).unwrap();
            generate(Args {
                out: out.clone(),
                sigils: 1,
                cas_keys: 0,
                cas_steps: 0,
                fill_keys: 0,
                seed: 1,
                config: config.clone(),
                reuse: true,
                origin: "http://localhost:18080".into(),
            })
            .unwrap();
            let rows: Vec<[String; 2]> =
                serde_json::from_slice(&fs::read(out.join("sigils.json")).unwrap()).unwrap();
            let tx = Transaction::from_bytes(&hex::decode(&rows[0][1]).unwrap()).unwrap();
            let network = NetworkArgs::default()
                .network(&Config::load(Some(&config)).unwrap())
                .unwrap();
            assert_eq!(tx.sigil.anchor, StateRoot::of(&network.genesis()).digest());
            assert!(tx.sigil.verify(&tx.sigil.sig));
            tx.sigil.anchor
        };
        assert_ne!(generate_one("5c07"), generate_one("5c06"));
        fs::remove_dir_all(out).unwrap();
    }
}
