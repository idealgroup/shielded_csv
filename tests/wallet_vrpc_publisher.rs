//! End-to-end wiring: a wallet fetches a non-inclusion proof from a vRPC,
//! attaches it to its transaction, and a publisher that trusts the vRPC's
//! validator verifies the proof before accepting.
//!
//! All three share one in-memory DA, so the whole loop runs in-process and
//! deterministically (no HTTP, no background loops): the vRPC transport itself
//! is covered by `vrpc::client`'s HTTP round-trip test.

use secp256k1::SecretKey;

use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::ValidatorKey;
use shielded_csv::publisher::{Publisher, PublisherConfig, SubmitError};
use shielded_csv::resource::value::Value;
use shielded_csv::vrpc::{Vrpc, VrpcConfig};
use shielded_csv::wallet::Wallet;

#[tokio::test]
async fn wallet_fetches_proof_from_vrpc_and_publisher_verifies_it() {
    let da = MemoryDa::default();
    let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = validator.public();

    // The vRPC: a pruned non-inclusion ledger over a wide window (B'=16),
    // signing roots with `validator`.
    let mut vrpc = Vrpc::new(VrpcConfig { window_blocks: 16 }, validator);

    // The publisher: consensus window B=8, and it REQUIRES every submission to
    // carry a non-inclusion proof signed by the vRPC's validator.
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
    assert!(proof.verify(&vpub));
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
    assert!(!vrpc.non_inclusion(nullifier).verify(&vpub));
    assert_eq!(publisher.submit(tx.sigil), Err(SubmitError::Spent));

    // Receive-side: before crediting the coin, the recipient asks the vRPC to
    // prove the sender's transition landed — a membership proof for the
    // sender's nullifier against the signed root.
    let landed = vrpc
        .inclusion(nullifier)
        .expect("the spend is in the window");
    assert!(landed.verify(&vpub));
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
