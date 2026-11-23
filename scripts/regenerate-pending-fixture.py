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
    archive::Archive,
    ledger::{LedgerConfig, StateRoot},
    parameters::{CONSENSUS_VERSION, Consensus, NetworkId, Sequencing},
    resource::value::Value,
};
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
    let mut wallet = Wallet::generate_at_with_window(
        &mut rng,
        StateRoot::genesis_of(&network),
        consensus.uniqueness_window,
    ).on_network(network);
    wallet.mint(Value(5)).unwrap();
    let archive = Archive::with_config(LedgerConfig {
        consensus,
        unbound_for_testing: false,
        publisher: Some(publisher),
        validator: Some(validator),
        ..LedgerConfig::unbounded_retention(200)
    });
    let range = archive
        .range_non_inclusion(wallet.next_nullifier(), &wallet.anchor())
        .unwrap();
    assert!(range.verify(&wallet.next_nullifier(), &wallet.anchor(), 200));
    FINALISE
    assert!(wallet.history().is_empty());
    assert!(wallet.ratchet_pending());
    assert!(wallet.pending_receipt().is_none());
    let signed = wallet.pending_transaction().unwrap().to_bytes();
    let bytes = wallet.to_keyfile();
    let reloaded = Wallet::from_keyfile(&bytes).unwrap();
    assert!(reloaded.history().is_empty());
    assert!(reloaded.ratchet_pending());
    assert!(reloaded.pending_transaction().unwrap().to_bytes() == signed);
    let (format, _) = bincode::serde::decode_from_slice::<u32, _>(
        &bytes,
        bincode::config::standard(),
    ).unwrap();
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
    signature = re.search(r"pub fn finalise\((.*?)\)\s*->", wallet_source, re.S)
    if not format_match or not signature:
        raise SystemExit("Cannot identify the wallet fixture API on this branch")
    version = int(format_match[1])
    # PR165 prepares the former account-proof handoff; PR128 adds the explicit
    # verifier-owned uniqueness window to prepared-sigil finalisation.
    call = (
        "wallet.finalise(range, 200).unwrap();"
        if "uniqueness_window" in signature[1]
        else "wallet.finalise(range).unwrap();"
    )
    example_name = f"regenerate_pending_fixture_{os.getpid()}"
    example = ROOT / "crates/wallet/examples" / f"{example_name}.rs"
    example.parent.mkdir(parents=True, exist_ok=True)
    output = FIXTURES / f"pending-format{version}-no-sent.bin"
    manifest = FIXTURES / "pending-current.json"
    created = False
    try:
        with example.open("x") as source:
            created = True
            source.write(SOURCE.replace("FINALISE", call))
        subprocess.run(
            ["cargo", "run", "--locked", "-p", "glass-wallet", "--example", example_name,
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
