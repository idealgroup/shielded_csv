//! Seeded request data for the k6 load scripts in `load/`: valid signed sigils
//! for `POST /tx`, signed backup uploads for `PUT /backup/{key}`, the shared
//! content they sign, and the courier's signed reads.
//!
//! ```sh
//! cargo run --release -p glass-cli --example load_data -- [--config node.toml] [--reuse] [--mailboxes N] <out-dir> [sigils] [cas-keys] [cas-steps] [fill-keys] [seed]
//! ```
//!
//! Writes `sigils.json` (`[[nullifier, transaction]]`), `cas.json` (`[[key,
//! step, previous, signature, length]]`, each key's chain of uploads in order),
//! `fill.json` (`[[key, signature, length]]`, a first upload each) and
//! `content.bin`, all hex. Each upload is signed for the courier at the
//! config's `[courier] url`. A backup is the first `length` bytes of
//! `content.bin`; its upload body is `previous ‖ signature ‖ backup`. The sigils are anchored at the genesis root, so a node accepts
//! them until `A` blocks have passed.
//!
//! Every run, `--reuse` or not, also writes `signed.json`: the courier's
//! signed reads, which k6 cannot make (BIP340), dated [`READ_AHEAD`] seconds
//! ahead so they verify from a minute before the run to nine minutes after.
//! `mailboxes`: `[mailbox, opening, list authorization]` then, for each of
//! [`SEEDED`] entries, `[offset, id, fetch authorization]` flattened: the
//! entry is the [`ENTRY_BYTES`] of `content.bin` at `offset`, which the
//! scripts post before reading. `hot`: one more mailbox with its list
//! authorization, new each run. `cas` and `fill`: the `GET /backup/{key}`
//! authorization of each CAS and fill key, in their files' order. `lists`:
//! `POST /list` bodies in hex, each the signed time and then [`LIST_BATCH`] of
//! the mailboxes in turn, as a wallet's background cycle lists its addresses.
//! `proofs` (`--proofs N`): `[mailbox index, id, fetch authorization, delete
//! authorization]` for N stand-in coin proofs of `--proof-bytes`, each the
//! bytes `0, 1, … 255, 0, …` with its number (u64 LE) over the first 8,
//! which k6 builds without holding `content.bin`. They are posted to that
//! mailbox and then fetched and deleted as their recipient would.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use clap::Parser;
use glass_cli::wallet::NetworkArgs;
use glass_core::backup::{backup_digest, sign_backup};
use glass_core::courier::{PublicUrl, authorization, mailbox_message, sign};
use glass_core::hash::{Untagged, ZERO_DIGEST, hash};
use glass_core::ledger::StateRoot;
use glass_core::resource::id::{IDSeed, MailboxOpening, PrivateKey};
use glass_core::testing::sigil_anchored;
use glass_core::transaction::{Transaction, TxProof};
use glass_node::config::Config;

#[path = "load_data/spike.rs"]
mod spike;

const CONTENT_BYTES: usize = 1024 * 1024;
/// Backup sizes of the fill keys, cycled: 4 KiB, 32 KiB, 256 KiB, 1 MiB.
const FILL_SIZES: [usize; 4] = [4 << 10, 32 << 10, 256 << 10, CONTENT_BYTES];
/// Known entries per courier mailbox, which the scripts post and fetch.
const SEEDED: u64 = 2;
const ENTRY_BYTES: usize = 1024;
/// How far ahead of now the signed reads are dated; the courier takes a
/// time within 300 s of its clock.
const READ_AHEAD: u64 = 240;
/// Mailboxes in one `POST /list` body: about what a new wallet's cycle lists.
const LIST_BATCH: usize = 4;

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
    /// Reuse a complete dataset with the same genesis root, counts, seed and
    /// courier URL.
    #[arg(long)]
    reuse: bool,
    /// Serve fresh spike fixtures on this loopback port using the rendered test config.
    #[arg(long)]
    serve_spike: Option<u16>,
    /// Courier mailboxes in `signed.json`.
    #[arg(long, default_value_t = 500)]
    mailboxes: u64,
    /// Stand-in coin proofs in `signed.json`.
    #[arg(long, default_value_t = 0)]
    proofs: u64,
    /// The size of each, at least 8 bytes.
    #[arg(long, default_value_t = 200 * 1024)]
    proof_bytes: usize,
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
        serve_spike,
        mailboxes,
        proofs,
        proof_bytes,
    } = args;
    let file = Config::load(Some(&config))?;
    let courier = file.courier.url.clone().unwrap_or_else(|| {
        format!(
            "http://{}",
            file.courier.addr.as_deref().unwrap_or("127.0.0.1:8110")
        )
    });
    let courier = PublicUrl::parse(&courier).map_err(anyhow::Error::msg)?;
    let origin = &courier.origin;
    let network = NetworkArgs::default().network(&file)?;
    network.consensus.check_bounds()?;
    network.require_identity()?;
    if let Some(port) = serve_spike {
        let addr: std::net::SocketAddr = file
            .vrpc
            .addr
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing fixture vRPC address"))?
            .parse()?;
        anyhow::ensure!(
            addr.ip().is_loopback(),
            "spike fixtures require a loopback vRPC"
        );
        let vrpc = glass_wallet::vrpc::VrpcClient::new(format!("http://{addr}"), network.consensus);
        let publisher = network
            .pinned_publisher()
            .ok_or_else(|| anyhow::anyhow!("missing publisher verification key"))?;
        return tokio::runtime::Runtime::new()?.block_on(spike::serve(
            port, vrpc, publisher, courier, seed, mailboxes, &out,
        ));
    }
    let genesis = network.genesis();
    fs::create_dir_all(&out)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(out.join(".load_data.lock"))?;
    lock.lock()?;
    let stamp = out.join("genesis");
    let expected = format!(
        "genesis={}\nsigils={sigils}\ncas_keys={cas_keys}\ncas_steps={cas_steps}\nfill_keys={fill_keys}\nseed={seed}\norigin={origin}\n",
        hex::encode(StateRoot::of(&genesis).digest())
    );
    // A key's seed is its place under the run's seed.
    let key_of = |n| fixture_key(seed, n);
    if !(reuse
        && fs::read_to_string(&stamp).ok().as_deref() == Some(expected.as_str())
        && ["content.bin", "sigils.json", "cas.json", "fill.json"]
            .iter()
            .all(|name| out.join(name).is_file()))
    {
        fixtures(
            &out,
            &stamp,
            &expected,
            origin,
            genesis,
            seed,
            [sigils, cas_keys, cas_steps, fill_keys],
            key_of,
        )?;
    }
    signed_reads(
        &out,
        &courier,
        seed,
        [mailboxes, cas_keys, fill_keys],
        (proofs, proof_bytes),
        key_of,
    )
}

/// The files `--reuse` keeps: content, sigils and backup uploads.
#[allow(clippy::too_many_arguments)]
fn fixtures(
    out: &std::path::Path,
    stamp: &std::path::Path,
    expected: &str,
    origin: &str,
    genesis: glass_core::ledger::LedgerRef,
    seed: u64,
    [sigils, cas_keys, cas_steps, fill_keys]: [u64; 4],
    key_of: impl Fn(u64) -> IDSeed,
) -> anyhow::Result<()> {
    if stamp.exists() {
        fs::remove_file(stamp)?;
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

    // One row per upload, so a k6 script reads one at a time.
    let mut cas = Vec::new();
    for k in 0..cas_keys {
        let key = key_of(k).backup_key();
        let mut previous = ZERO_DIGEST;
        for s in 0..cas_steps as usize {
            // Each step is a different length, so a different hash.
            let backup = &content[..8192 + s];
            let signature = sign_backup(&key, origin, &previous, backup);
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
            let key = key_of(1 << 32 | n).backup_key();
            let backup = &content[..FILL_SIZES[n as usize % FILL_SIZES.len()]];
            let signature = sign_backup(&key, origin, &ZERO_DIGEST, backup);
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

/// `signed.json`: the courier reads, signed now for the next minutes.
fn signed_reads(
    out: &std::path::Path,
    courier: &PublicUrl,
    seed: u64,
    [mailboxes, cas_keys, fill_keys]: [u64; 3],
    (proofs, proof_bytes): (u64, usize),
    key_of: impl Fn(u64) -> IDSeed,
) -> anyhow::Result<()> {
    let content = fs::read(out.join("content.bin"))?;
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + READ_AHEAD;
    let signed = |method: &str, key: &PrivateKey, subject: &[u8], route: &str| {
        let target = format!("{}{route}", courier.prefix);
        let message = mailbox_message(&courier.origin, method, &target, t);
        authorization(subject, t, &sign(key, &message))
    };
    let auth = |key: &PrivateKey, subject: &[u8], route: &str| signed("GET", key, subject, route);
    // A mailbox's key, and its row up to the list authorization.
    let mailbox = |key: &PrivateKey, binding| {
        let opening = MailboxOpening {
            key: key.derive_pubkey(),
            binding,
        };
        let id = hex::encode(opening.mailbox().0);
        let list = auth(key, &opening.to_bytes(), &format!("/{id}"));
        (
            opening,
            vec![id.clone(), hex::encode(opening.to_bytes()), list],
        )
    };
    let rows: Vec<Vec<String>> = (0..mailboxes)
        .map(|n| {
            let key = key_of(2 << 32 | n).mailbox_key(0);
            let (opening, mut row) = mailbox(
                &key,
                hash(Untagged, &[&[seed, n].map(u64::to_le_bytes).concat()]),
            );
            for e in 0..SEEDED {
                let offset =
                    ((n * SEEDED + e) as usize * ENTRY_BYTES) % (content.len() - ENTRY_BYTES);
                let id = hex::encode(hash(Untagged, &[&content[offset..offset + ENTRY_BYTES]]));
                let fetch = auth(&key, &opening.to_bytes(), &format!("/{}/{id}", row[0]));
                row.extend([offset.to_string(), id, fetch]);
            }
            row
        })
        .collect();
    let lists = signed_lists(courier, seed, mailboxes, t);
    // Proofs spread over the mailboxes, each numbered (so its own id), with
    // the reads its recipient signs.
    anyhow::ensure!(
        proofs == 0 || (proof_bytes >= 8 && mailboxes > 0),
        "proofs need --proof-bytes of at least 8, and mailboxes"
    );
    let mut proof: Vec<u8> = (0..proof_bytes).map(|i| i as u8).collect();
    let proof_rows: Vec<serde_json::Value> = (0..proofs)
        .map(|p| {
            let n = p % mailboxes;
            let key = key_of(2 << 32 | n).mailbox_key(0);
            let opening = MailboxOpening {
                key: key.derive_pubkey(),
                binding: hash(Untagged, &[&[seed, n].map(u64::to_le_bytes).concat()]),
            };
            proof[..8].copy_from_slice(&p.to_le_bytes());
            let id = hex::encode(hash(Untagged, &[&proof]));
            let route = format!("/{}/{id}", hex::encode(opening.mailbox().0));
            let subject = opening.to_bytes();
            serde_json::json!([
                n,
                id,
                signed("GET", &key, &subject, &route),
                signed("DELETE", &key, &subject, &route)
            ])
        })
        .collect();
    // A new hot mailbox each run, so a node can take the hot test again.
    let (_, hot) = mailbox(
        &key_of(3 << 32).mailbox_key(0),
        hash(Untagged, &[&t.to_le_bytes()]),
    );
    let backup_reads = |keys: &mut dyn Iterator<Item = u64>| -> Vec<String> {
        keys.map(|n| {
            let key = key_of(n).backup_key();
            let public = key.derive_pubkey().to_bytes();
            auth(&key, &public, &format!("/backup/{}", hex::encode(public)))
        })
        .collect()
    };
    let json = serde_json::json!({
        "mailboxes": rows,
        "hot": hot,
        "cas": backup_reads(&mut (0..cas_keys)),
        "fill": backup_reads(&mut (0..fill_keys).map(|n| 1 << 32 | n)),
        "lists": lists,
        "proofs": proof_rows,
    });
    fs::write(out.join("signed.json"), serde_json::to_vec(&json)?)?;
    Ok(())
}

fn fixture_key(seed: u64, n: u64) -> IDSeed {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes[8..16].copy_from_slice(&n.to_le_bytes());
    IDSeed(bytes)
}

fn fixture_mailbox(seed: u64, n: u64) -> (PrivateKey, MailboxOpening) {
    let key = fixture_key(seed, 2 << 32 | n).mailbox_key(0);
    let opening = MailboxOpening {
        key: key.derive_pubkey(),
        binding: hash(Untagged, &[&[seed, n].map(u64::to_le_bytes).concat()]),
    };
    (key, opening)
}

fn signed_lists(courier: &PublicUrl, seed: u64, mailboxes: u64, t: u64) -> Vec<String> {
    // The same mailboxes, LIST_BATCH to a body, signed over `POST /list`.
    let list_message = mailbox_message(
        &courier.origin,
        "POST",
        &format!("{}/list", courier.prefix),
        t,
    );
    (0..mailboxes)
        .collect::<Vec<_>>()
        .chunks(LIST_BATCH)
        .map(|chunk| {
            let mut body = t.to_be_bytes().to_vec();
            for &n in chunk {
                let (key, opening) = fixture_mailbox(seed, n);
                body.extend_from_slice(&opening.to_bytes());
                body.extend_from_slice(&sign(&key, &list_message).0.serialize());
            }
            hex::encode(body)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `load/node.toml` with a test key in place of its validator key
    /// placeholder; the L1-sequenced identity the data is made under does
    /// not cover it.
    fn node_toml() -> String {
        include_str!("../../../load/node.toml").replace(
            "\"VALIDATOR_SERVICE_KEY\"",
            &format!(
                "\"{}\"",
                hex::encode(
                    glass_core::testing::test_service_key(5)
                        .public_key()
                        .to_bytes()
                )
            ),
        )
    }

    #[test]
    fn reuse_requires_the_same_counts_and_seed() {
        let out = std::env::temp_dir().join(format!("glass-load-{}", rand::random::<u64>()));
        fs::create_dir(&out).unwrap();
        let config = out.join("node.toml");
        fs::write(&config, node_toml()).unwrap();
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
                serve_spike: None,
                mailboxes: 1,
                proofs: 0,
                proof_bytes: 1,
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
        let template = node_toml();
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
                serve_spike: None,
                mailboxes: 1,
                proofs: 0,
                proof_bytes: 1,
            })
            .unwrap();
            let rows: Vec<[String; 2]> =
                serde_json::from_slice(&fs::read(out.join("sigils.json")).unwrap()).unwrap();
            let tx = Transaction::from_bytes(&hex::decode(&rows[0][1]).unwrap()).unwrap();
            let network = NetworkArgs::default()
                .network(&Config::load(Some(&config)).unwrap())
                .unwrap();
            assert_eq!(tx.sigil.anchor, network.genesis().n);
            assert!(tx.sigil.verify(&StateRoot::of(&network.genesis())));
            rows[0][1].clone()
        };
        assert_ne!(generate_one("5c07"), generate_one("5c06"));
        fs::remove_dir_all(out).unwrap();
    }
}
