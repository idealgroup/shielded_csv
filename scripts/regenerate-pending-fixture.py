#!/usr/bin/env python3
"""Regenerate the public, deterministic pending-wallet WASM fixture.

The fixture is an unencrypted test wallet: never fund it or broadcast its sigil.
The manifest records the current compiled consensus/keyfile versions so the
browser import regression exercises the encoding built on this branch.
"""

import os
from pathlib import Path
import re
import subprocess


ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "crates/wallet/tests/fixtures"
WALLET = ROOT / "crates/wallet/src/wallet.rs"

SOURCE = r'''
use glass_core::{
    ledger::LedgerRef,
    parameters::{CONSENSUS_VERSION, Consensus, NetworkId, Sequencing},
    resource::value::Value,
};
use glass_morps::network::NetworkProver;
use glass_wallet::Wallet;
use rand::SeedableRng;

fn main() {
    let mut args = std::env::args().skip(1);
    let output = std::path::PathBuf::from(args.next().expect("fixture output"));
    let manifest = std::path::PathBuf::from(args.next().expect("manifest output"));
    assert!(args.next().is_none());

    let mut rng = rand::rngs::StdRng::seed_from_u64(165);
    // The network of web/client/src/pending-import-wasm.test.mjs, which
    // imports this keyfile: validator sequencing, A = 100, B = 200, an
    // empty DA marker and the test's validator key, which is also the
    // publisher under validator sequencing.
    let key = |hex: &str| {
        let bytes: [u8; 32] = hex::decode(hex).unwrap().try_into().unwrap();
        glass_core::resource::id::PublicKey::from_bytes(bytes).unwrap()
    };
    let publisher = key("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798");
    let validator = publisher.0;
    let consensus = Consensus::new(100, 200).with_sequencing(Sequencing::Validator);
    let network = NetworkId::derive(&consensus, "", Some(&publisher), Some(&validator));
    // Saved as the browser wallet saves it: under the network's prover.
    let prover = NetworkProver::new(&consensus, None).unwrap();
    let mut wallet = Wallet::generate_at_with_prover(
        &mut rng,
        LedgerRef::genesis_of(&network),
        prover.clone(),
    ).unwrap().on_network(network);
    wallet.mint(Value(5)).unwrap();
    // A wallet at genesis is caught up: it prepares its sigil at once.
    wallet.finalise().unwrap();
    assert!(wallet.history().is_empty());
    assert!(wallet.ratchet_pending());
    assert!(wallet.pending_receipt().is_none());
    let signed = wallet.pending_transaction().unwrap().to_bytes();
    let bytes = wallet.to_keyfile();
    let reloaded = Wallet::from_keyfile_with_prover(&bytes, prover).unwrap();
    assert!(reloaded.history().is_empty());
    assert!(reloaded.ratchet_pending());
    assert!(reloaded.pending_transaction().unwrap().to_bytes() == signed);
    // The leading format, one byte as a bincode varint below 251.
    assert!(bytes[0] < 251);
    let format = bytes[0];
    let metadata = serde_json::json!({
        "keyfile": output.file_name().unwrap().to_str().unwrap(),
        "keyfile_format": format,
        "consensus_version": CONSENSUS_VERSION,
    });
    std::fs::write(output, bytes).unwrap();
    std::fs::write(manifest, serde_json::to_string_pretty(&metadata).unwrap() + "\n").unwrap();
}
'''


def main():
    wallet_source = WALLET.read_text()
    format_match = re.search(r"const KEYFILE_FORMAT: u32 = (\d+);", wallet_source)
    if not format_match or "pub fn finalise(&mut self)" not in wallet_source:
        raise SystemExit("Cannot identify the wallet fixture API on this branch")
    version = int(format_match[1])
    example_name = f"regenerate_pending_fixture_{os.getpid()}"
    # In glass-cli, which builds wallets with the network's prover.
    example = ROOT / "crates/cli/examples" / f"{example_name}.rs"
    example.parent.mkdir(parents=True, exist_ok=True)
    output = FIXTURES / f"pending-format{version}-no-sent.bin"
    manifest = FIXTURES / "pending-current.json"
    created = False
    try:
        with example.open("x") as source:
            created = True
            source.write(SOURCE)
        subprocess.run(
            ["cargo", "run", "--locked", "-p", "glass-cli", "--example", example_name,
             "--", str(output), str(manifest)],
            cwd=ROOT,
            check=True,
        )
    finally:
        if created:
            example.unlink(missing_ok=True)
    print(f"Regenerated public test fixture {output.name} and {manifest.name}")


if __name__ == "__main__":
    main()
