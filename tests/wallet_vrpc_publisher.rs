//! End-to-end wiring: a wallet consults a vRPC to advance its trusted anchor
//! and check its next nullifier is unspent, then publishes the bare sigil; the
//! publisher accepts it on its *own* consensus view (uniqueness is not a
//! transported proof — in the real protocol it is folded into the client PCD),
//! and a recipient verifies the sender's spend landed before crediting the coin.
//! A second test covers the long-range side: the vRPC window moves on and the
//! archive's never-expiring proof takes over.
//!
//! All nodes share one in-memory DA, so the loops run in-process and
//! deterministically (no HTTP, no background loops): the HTTP transports and the
//! consistency-proof anchor advance are covered by the `vrpc::client` /
//! `archive::client` round-trip tests.

use secp256k1::SecretKey;

use shielded_csv::archive::Archive;
use shielded_csv::claim::coin::Coin;
use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::ValidatorKey;
use shielded_csv::publisher::{Publisher, PublisherConfig, SubmitError};
use shielded_csv::resource::value::Value;
use shielded_csv::vrpc::{Vrpc, VrpcConfig};
use shielded_csv::wallet::{CoinCode, Wallet};

#[tokio::test]
async fn wallet_publishes_after_advancing_its_anchor_from_the_vrpc() {
    let da = MemoryDa::default();
    let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = validator.public();

    // The vRPC and the publisher run the SAME consensus window B=8 (as every
    // node must); the vRPC additionally retains B'=16 blocks of history.
    let mut vrpc = Vrpc::new(
        VrpcConfig {
            window_blocks: 8,
            retention_blocks: 16,
        },
        validator,
    );
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            window_blocks: 8,
        },
    );

    // A funded wallet and a recipient.
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut wallet = Wallet::generate(&mut rng);
    wallet.mint(Value(10)).unwrap();
    let mut recipient_wallet = Wallet::generate(&mut rng);
    let recipient = recipient_wallet.address();

    // The wallet consults the vRPC for its *upcoming* nullifier: it is unspent
    // (empty ledger), and the proof's signed root is what the new account state
    // anchors to. The proof is a client-side check + anchor source — it is NOT
    // attached to the transaction.
    let nullifier = wallet.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&vpub, &nullifier));
    wallet.anchor_ledger_state(proof.signed_root.root);
    let (coin, tx) = wallet.send(recipient, Value(3)).unwrap();
    assert_eq!(tx.sigil.nullifier(), nullifier);

    // The publisher accepts the bare sigil on its own consensus view.
    assert_eq!(publisher.submit(tx.sigil), Ok(()));

    // Publish and scan the block back into both nodes, as the operators' scan
    // loops would.
    publisher.flush().await.unwrap();
    let mut scanner = da.scanner(0);
    let block = scanner.next_block().await.unwrap();
    publisher
        .commit_block(block.height, [0u8; 32], block.payloads.clone())
        .unwrap();
    vrpc.commit_block(block.height, [0u8; 32], block.payloads)
        .unwrap();

    // The nullifier is now spent within the window: the vRPC no longer proves
    // its non-inclusion, and the publisher's own ledger rejects a re-spend (the
    // authoritative uniqueness gate).
    assert!(!vrpc.non_inclusion(nullifier).verify(&vpub, &nullifier));
    assert_eq!(publisher.submit(tx.sigil), Err(SubmitError::Spent));

    // Receive-side: before crediting the coin, the recipient asks the vRPC to
    // prove the sender's transition landed — a membership proof for the sender's
    // nullifier against the signed root.
    let landed = vrpc
        .inclusion(nullifier)
        .expect("the spend is in the window");
    assert!(landed.verify(&vpub, &nullifier));
    recipient_wallet.receive(&coin).unwrap();
    assert_eq!(recipient_wallet.balance(), Value(3));

    // A nullifier that never hit the ledger has no inclusion proof — the
    // recipient of a fabricated coin refuses to credit it.
    let (_c, phantom) = {
        let mut w = Wallet::generate(&mut rng);
        w.mint(Value(2)).unwrap();
        w.send(Wallet::generate(&mut rng).address(), Value(1))
            .unwrap()
    };
    assert!(vrpc.inclusion(phantom.sigil.nullifier()).is_none());
}

/// The long-range side, deterministic: Alice pays Bob; the window then moves on,
/// the vRPC forgets the spend (and would even attest its NON-inclusion — the
/// stale-window hazard), and the archive's never-expiring proof takes over so
/// Bob can still verify the old coin before crediting it.
#[tokio::test]
async fn archive_proves_history_after_the_vrpc_window_moves_on() {
    let da = MemoryDa::default();
    let key = || ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = key().public();

    // A deliberately tiny consensus window B=2 so history expires from the SMT
    // quickly; the vRPC retains B'=4 and the archive keeps everything.
    let mut vrpc = Vrpc::new(
        VrpcConfig {
            window_blocks: 2,
            retention_blocks: 4,
        },
        key(),
    );
    let mut archive = Archive::new(2, key());
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            window_blocks: 2,
        },
    );

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate(&mut rng);
    alice.mint(Value(10)).unwrap();
    let mut bob = Wallet::generate(&mut rng);

    // Alice consults the vRPC (anchor + unspent check), pays Bob, and hands over
    // one coin code.
    let nullifier = alice.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&vpub, &nullifier));
    alice.anchor_ledger_state(proof.signed_root.root);
    let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
    assert_eq!(alice.last_nullifier(), Some(nullifier));
    assert_eq!(publisher.submit(tx.sigil), Ok(()));
    let code: CoinCode = CoinCode {
        identifier: coin.identifier,
        amount: coin.amount.0,
        nullifier,
    }
    .to_string()
    .parse()
    .unwrap();

    // Publish and scan the block into all three nodes.
    publisher.flush().await.unwrap();
    let mut scanner = da.scanner(0);
    let block = scanner.next_block().await.unwrap();
    publisher
        .commit_block(block.height, [0u8; 32], block.payloads.clone())
        .unwrap();
    vrpc.commit_block(block.height, [0u8; 32], block.payloads.clone())
        .unwrap();
    archive
        .commit_block(block.height, [0u8; 32], block.payloads)
        .unwrap();

    // Fresh: the spend is provable against the vRPC window, and the archive
    // agrees.
    assert!(vrpc.inclusion(nullifier).unwrap().verify(&vpub, &nullifier));
    assert!(
        archive
            .inclusion(nullifier)
            .unwrap()
            .verify(&vpub, &nullifier)
    );

    // Two more nullifier-bearing blocks push the spend out of the B=2 window.
    for _ in 0..2 {
        let mut w = Wallet::generate(&mut rng);
        w.mint(Value(2)).unwrap();
        let (_c, t) = w
            .send(Wallet::generate(&mut rng).address(), Value(1))
            .unwrap();
        assert_eq!(publisher.submit(t.sigil), Ok(()));
        publisher.flush().await.unwrap();
        let block = scanner.next_block().await.unwrap();
        publisher
            .commit_block(block.height, [0u8; 32], block.payloads.clone())
            .unwrap();
        vrpc.commit_block(block.height, [0u8; 32], block.payloads.clone())
            .unwrap();
        archive
            .commit_block(block.height, [0u8; 32], block.payloads)
            .unwrap();
    }

    // The vRPC window moved on: no inclusion proof any more — worse, it now
    // truthfully attests the nullifier's NON-inclusion over its window, which
    // read alone would suggest the coin was never paid for.
    assert!(vrpc.inclusion(nullifier).is_none());
    assert!(vrpc.non_inclusion(nullifier).verify(&vpub, &nullifier));

    // The archive fallback: the spend is still provable against the *current*
    // signed root, so Bob verifies the old coin and credits it.
    let landed = archive.inclusion(code.nullifier).unwrap();
    assert!(landed.verify(&vpub, &code.nullifier));
    bob.anchor_ledger_state(landed.signed_root.root);
    bob.receive(&Coin {
        identifier: code.identifier,
        recipient: bob.address(),
        amount: Value(code.amount),
    })
    .unwrap();
    assert_eq!(bob.balance(), Value(3));
}
