//! End-to-end wiring: a wallet fetches a non-inclusion proof from a vRPC,
//! attaches it to its transaction, and a publisher that trusts the vRPC's
//! validator verifies the proof before accepting. A second test covers the
//! long-range side: confirm via the vRPC window, then the archive fallback
//! once the window has moved on.
//!
//! All nodes share one in-memory DA, so the loops run in-process and
//! deterministically (no HTTP, no background loops): the HTTP transports are
//! covered by the `vrpc::client` / `archive::client` round-trip tests.

use secp256k1::SecretKey;

use shielded_csv::archive::Archive;
use shielded_csv::claim::coin::Coin;
use shielded_csv::claim::sigil::encode_bundle;
use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::ValidatorKey;
use shielded_csv::publisher::{Publisher, PublisherConfig, SubmitError};
use shielded_csv::resource::value::Value;
use shielded_csv::vrpc::{Vrpc, VrpcConfig};
use shielded_csv::wallet::{CoinCode, Wallet};

#[tokio::test]
async fn wallet_fetches_proof_from_vrpc_and_publisher_verifies_it() {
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

    // The publisher REQUIRES every submission to carry a non-inclusion proof
    // signed by the vRPC's validator.
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            window_blocks: 8,
            trusted_validator: Some(vpub),
        },
    );

    // A funded wallet and a recipient.
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut wallet = Wallet::generate(&mut rng);
    wallet.mint(Value(10)).unwrap();
    let mut recipient_wallet = Wallet::generate(&mut rng);
    let recipient = recipient_wallet.address();

    // Fetch the proof for the *upcoming* nullifier first (empty ledger → it is
    // unspent), verify it against the pinned validator key, and anchor the new
    // account state to the verified root — then build the payment, so the
    // sigil's commitment binds the anchor.
    let nullifier = wallet.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&vpub, &nullifier));
    wallet.anchor_ledger_state(proof.signed_root.root);
    let (coin, tx) = wallet.send(recipient, Value(3)).unwrap();
    assert_eq!(tx.sigil.nullifier(), nullifier);
    assert!(tx.uniqueness.is_none());
    let tx = tx.with_uniqueness(proof);

    // The proof-requiring publisher rejects a bare tx...
    let mut bare = tx.clone();
    bare.uniqueness = None;
    assert_eq!(
        publisher.verify_uniqueness(&bare),
        Err(SubmitError::MissingUniquenessProof),
    );

    // ...and a proof minted for a *different* nullifier (replay guard).
    let (_c2, other_tx) = {
        let mut w2 = Wallet::generate(&mut rng);
        w2.mint(Value(5)).unwrap();
        let r2 = Wallet::generate(&mut rng).address();
        w2.send(r2, Value(1)).unwrap()
    };
    let mut swapped = tx.clone();
    swapped.uniqueness = Some(vrpc.non_inclusion(other_tx.sigil.nullifier()));
    assert_eq!(
        publisher.verify_uniqueness(&swapped),
        Err(SubmitError::InvalidUniquenessProof),
    );

    // The genuine tx passes verification and is queued.
    assert_eq!(publisher.verify_uniqueness(&tx), Ok(()));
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
    // its non-inclusion, and the publisher's own ledger rejects a re-spend.
    assert!(!vrpc.non_inclusion(nullifier).verify(&vpub, &nullifier));
    assert_eq!(publisher.submit(tx.sigil), Err(SubmitError::Spent));

    // Receive-side: before crediting the coin, the recipient asks the vRPC to
    // prove the sender's transition landed — a membership proof for the
    // sender's nullifier against the signed root.
    let landed = vrpc
        .inclusion(nullifier)
        .expect("the spend is in the window");
    assert!(landed.verify(&vpub, &nullifier));
    recipient_wallet.receive(&coin).unwrap();
    assert_eq!(recipient_wallet.balance(), Value(3));

    // A nullifier that never hit the ledger has no inclusion proof — the
    // recipient of a fabricated coin refuses to credit it.
    let (_c3, phantom_tx) = {
        let mut w3 = Wallet::generate(&mut rng);
        w3.mint(Value(2)).unwrap();
        let r3 = Wallet::generate(&mut rng).address();
        w3.send(r3, Value(1)).unwrap()
    };
    assert!(vrpc.inclusion(phantom_tx.sigil.nullifier()).is_none());
}

/// The live four-process choreography, deterministic: Alice pays Bob and
/// `confirm`s via the vRPC; the window then moves on, the vRPC forgets the
/// spend (and would even attest its NON-inclusion — the stale-window hazard),
/// and the archive's never-expiring proof takes over so Bob can still verify
/// the old coin before crediting it.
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
            trusted_validator: Some(vpub),
        },
    );

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate(&mut rng);
    alice.mint(Value(10)).unwrap();
    let mut bob = Wallet::generate(&mut rng);

    // Alice pays Bob, anchored to the verified root, and hands over one code.
    let nullifier = alice.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&vpub, &nullifier));
    alice.anchor_ledger_state(proof.signed_root.root);
    let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
    assert_eq!(alice.last_nullifier(), Some(nullifier));
    let tx = tx.with_uniqueness(proof);
    assert_eq!(publisher.verify_uniqueness(&tx), Ok(()));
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

    // Fresh: Alice's `confirm` succeeds against the vRPC window, and the
    // archive agrees.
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

/// The publisher rejects a uniqueness proof whose root has aged past the
/// consensus window B: the client must refresh its anchor to a recent root.
#[tokio::test]
async fn publisher_rejects_a_stale_uniqueness_proof() {
    let da = MemoryDa::default();
    let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = validator.public();
    // Consensus window B = 2 (both nodes; the vRPC additionally retains more).
    let vrpc = Vrpc::new(
        VrpcConfig {
            window_blocks: 2,
            retention_blocks: 8,
        },
        validator,
    );
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            window_blocks: 2,
            trusted_validator: Some(vpub),
        },
    );

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate(&mut rng);
    alice.mint(Value(10)).unwrap();

    // A proof fetched against the CURRENT (empty) root.
    let nullifier = alice.next_nullifier();
    let (_coin, tx) = alice
        .send(Wallet::generate(&mut rng).address(), Value(1))
        .unwrap();
    let tx = tx.with_uniqueness(vrpc.non_inclusion(nullifier));
    // Fresh now: accepted.
    assert_eq!(publisher.verify_uniqueness(&tx), Ok(()));

    // Push B+1 = 3 nullifier-bearing blocks into the publisher, advancing its
    // SMT root past the one the proof was made against.
    for h in 1..=3u32 {
        let mut w = Wallet::generate(&mut rng);
        w.mint(Value(1)).unwrap();
        let (_c, t) = w
            .send(Wallet::generate(&mut rng).address(), Value(1))
            .unwrap();
        publisher
            .commit_block(h, [0u8; 32], [encode_bundle(&[t.sigil])])
            .unwrap();
    }

    // The old proof's root is now older than B: rejected as stale.
    assert_eq!(
        publisher.verify_uniqueness(&tx),
        Err(SubmitError::StaleUniquenessProof),
    );
}
