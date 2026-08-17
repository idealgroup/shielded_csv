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
use shielded_csv::claim::sigil::{decode_bundle, encode_bundle};
use shielded_csv::da::memory::{MemoryDa, MemoryScanner};
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::{HistoryPoint, ValidatorKey};
use shielded_csv::publisher::{Publisher, PublisherConfig, PublisherKey, SubmitError};
use shielded_csv::resource::value::Value;
use shielded_csv::vrpc::{Vrpc, VrpcConfig};
use shielded_csv::wallet::{CoinCode, Wallet, WalletError};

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
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );

    // A funded wallet and a recipient.
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut wallet = Wallet::generate(&mut rng);
    wallet.mint(Value(10)).unwrap();
    let mut recipient_wallet = Wallet::generate(&mut rng);
    let recipient = recipient_wallet.address();

    // Anchoring comes first: a genesis account's first ephemeral key is
    // `H(seed, com(ledger))`, so it exists only once an accumulator is bound.
    wallet.anchor_ledger_state(vrpc.signed_root().root);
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

/// Lifetime uniqueness: consensus enforces uniqueness only within the window
/// `B`, so a wallet additionally proves its next nullifier unspent since that
/// key came into existence, over a range anchored at its own key history.
#[tokio::test]
async fn a_spend_proves_lifetime_uniqueness_anchored_at_its_key_origin() {
    const B: u32 = 2;
    let da = MemoryDa::default();
    let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = validator.public();
    // Retention well past B, so the vRPC alone can tile the whole range.
    let mut vrpc = Vrpc::new(
        VrpcConfig {
            window_blocks: B,
            retention_blocks: 64,
        },
        validator,
    );
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 1,
            window_blocks: B,
        },
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );
    let mut scanner = da.scanner(0);
    let mut rng: rand::rngs::StdRng = rand::make_rng();

    // One unrelated block first, so the ledger has history for a genesis key to
    // be anchored *after*.
    filler_block(&mut publisher, &mut vrpc, &mut scanner, &mut rng).await;

    // Alice's account is created against that root, so her ID, and with it her
    // genesis key, cannot predate leaf 1. She then spends it.
    let root = vrpc.non_inclusion([0u8; 32]);
    let mut alice = Wallet::generate_at(
        &mut rng,
        root.signed_root.root,
        HistoryPoint::at_leaf_count(root.history_leaves),
    );
    alice.mint(Value(10)).unwrap();
    let probe = vrpc.non_inclusion(alice.next_nullifier());
    alice
        .try_advance_anchor(
            probe.signed_root.root,
            HistoryPoint::at_leaf_count(probe.history_leaves),
            None,
        )
        .unwrap();
    let key_origin = alice.key_anchor();
    assert_eq!(
        key_origin,
        HistoryPoint::at_leaf_count(1),
        "the ID bound the ledger at leaf 1"
    );
    // A copy that keeps pointing at the genesis key after it is spent.
    let stale = alice.clone();
    let (_coin, tx) = alice
        .send(Wallet::generate(&mut rng).address(), Value(3))
        .unwrap();
    assert_eq!(publisher.submit(tx.sigil), Ok(()));
    publish_pending(&mut publisher, &mut vrpc, &mut scanner).await;

    // Two more blocks: the spend is now outside the window B entirely.
    for _ in 0..2 {
        filler_block(&mut publisher, &mut vrpc, &mut scanner, &mut rng).await;
    }
    let tip = HistoryPoint::at_leaf_count(vrpc.non_inclusion([0u8; 32]).history_leaves);

    // Alice's next key was committed by the sigil she just published, which
    // could not land before the root it was signed against, so its range starts
    // there regardless of the anchor moving on since.
    assert_eq!(alice.key_anchor(), key_origin);
    let nullifier = alice.next_nullifier();
    let range = vrpc
        .range_non_inclusion(nullifier, alice.key_anchor(), tip)
        .expect("the vRPC retains the whole span");
    assert_eq!(
        alice.verify_lifetime_uniqueness(&range, &vpub, tip, B),
        Ok(())
    );

    // The stale copy's next nullifier is the already-spent genesis one. The
    // window has forgotten that spend — a plain non-inclusion proof over B now
    // says "unspent" — but the lifetime range still catches it.
    let spent = stale.next_nullifier();
    assert!(vrpc.non_inclusion(spent).verify(&vpub, &spent));
    let range = vrpc
        .range_non_inclusion(spent, stale.key_anchor(), tip)
        .unwrap();
    assert_eq!(
        stale.verify_lifetime_uniqueness(&range, &vpub, tip, B),
        Err(WalletError::NotLifetimeUnique)
    );
}

/// Publish one throwaway spend, so the ledger gains a nullifier-bearing block.
async fn filler_block(
    publisher: &mut Publisher<MemoryDa>,
    vrpc: &mut Vrpc,
    scanner: &mut MemoryScanner,
    rng: &mut rand::rngs::StdRng,
) {
    let mut w = Wallet::generate(rng);
    w.mint(Value(2)).unwrap();
    w.anchor_ledger_state(vrpc.signed_root().root);
    let (_coin, tx) = w.send(Wallet::generate(rng).address(), Value(1)).unwrap();
    assert_eq!(publisher.submit(tx.sigil), Ok(()));
    publish_pending(publisher, vrpc, scanner).await;
}

/// Flush the publisher's queue to DA and scan it back into both nodes, as the
/// operators' scan loops would.
async fn publish_pending(
    publisher: &mut Publisher<MemoryDa>,
    vrpc: &mut Vrpc,
    scanner: &mut MemoryScanner,
) {
    let bundles = publisher.flush().await.unwrap().len();
    for _ in 0..bundles {
        let block = scanner.next_block().await.unwrap();
        publisher
            .commit_block(block.height, [0u8; 32], block.payloads.clone())
            .unwrap();
        vrpc.commit_block(block.height, [0u8; 32], block.payloads)
            .unwrap();
    }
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
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate(&mut rng);
    alice.mint(Value(10)).unwrap();
    let mut bob = Wallet::generate(&mut rng);

    // Alice consults the vRPC (anchor + unspent check), pays Bob, and hands over
    // one coin code. Anchoring comes first: a genesis account's first ephemeral
    // key exists only once an accumulator is bound.
    alice.anchor_ledger_state(vrpc.signed_root().root);
    let nullifier = alice.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&vpub, &nullifier));
    alice.anchor_ledger_state(proof.signed_root.root);
    let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
    assert_eq!(alice.last_nullifier(), Some(nullifier));
    assert_eq!(publisher.submit(tx.sigil), Ok(()));
    // The handoff string is what actually travels from Alice to Bob.
    let code: CoinCode = CoinCode::new(&coin, nullifier).to_string().parse().unwrap();
    assert_eq!(code.recipient, bob.address().to_bytes());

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

    // The vRPC window moved on: it now truthfully attests the nullifier's
    // NON-inclusion over its window (uniqueness), while the retained blocks
    // still prove the spend's inclusion (finality) — the two answers coexist.
    assert!(vrpc.non_inclusion(nullifier).verify(&vpub, &nullifier));
    assert!(vrpc.inclusion(nullifier).unwrap().verify(&vpub, &nullifier));

    // Push the spend past the vRPC's retained blocks (B' + B): only now does
    // its inclusion reach end, and the archive is the fallback.
    for _ in 0..5 {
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
    assert!(vrpc.inclusion(nullifier).is_none());

    // The archive fallback: the spend is still provable against the *current*
    // signed root, so Bob verifies the old coin and credits it.
    let landed = archive.inclusion(code.nullifier).unwrap();
    assert!(landed.verify(&vpub, &code.nullifier));
    bob.anchor_ledger_state(landed.signed_root.root);
    // Bob credits the coin *as Alice addressed it* — he does not stamp his own
    // address in, so a code naming someone else would be refused here.
    bob.receive(&code.coin()).unwrap();
    assert_eq!(bob.balance(), Value(3));
}

/// Publisher identity end to end: what the publisher signs on the DA layer is
/// what consensus attributes the sigil to, and an inclusion proof carries that
/// attribution all the way back to a client.
#[tokio::test]
async fn publish_scan_ingest_attributes_the_configured_publisher() {
    let da = MemoryDa::default();
    let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    let vpub = validator.public();
    let publisher_key = PublisherKey::new(SecretKey::from_slice(&[0x33; 32]).unwrap());
    let identity = publisher_key.public();

    let mut archive = Archive::new(8, validator);
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            window_blocks: 8,
        },
        publisher_key,
    );
    assert_eq!(publisher.publisher_pubkey(), identity);

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate(&mut rng);
    alice.mint(Value(10)).unwrap();
    alice.anchor_ledger_state(archive.signed_root().root);
    let nullifier = alice.next_nullifier();
    let (_coin, tx) = alice
        .send(Wallet::generate(&mut rng).address(), Value(3))
        .unwrap();
    assert_eq!(publisher.submit(tx.sigil), Ok(()));

    // Flush to DA and scan the block back, as an operator's loop would.
    publisher.flush().await.unwrap();
    let mut scanner = da.scanner(0);
    let block = scanner.next_block().await.unwrap();

    // The payload on the wire is a signed bundle naming this publisher.
    let bundle = decode_bundle(&block.payloads[0]).expect("a signed bundle");
    assert_eq!(bundle.publisher, identity);
    assert!(bundle.verify());

    // Consensus attributes the accepted sigil to it...
    let outcome = archive
        .commit_block(block.height, [0u8; 32], block.payloads.clone())
        .unwrap();
    assert_eq!(outcome.accepted, 1);
    assert_eq!(outcome.publishers, vec![identity]);

    // ...and an inclusion proof carries that attribution to the client, bound
    // into the MMR leaf: re-labelling it breaks verification.
    let response = archive.inclusion(nullifier).unwrap();
    assert!(response.verify(&vpub, &nullifier));
    assert_eq!(response.publisher, identity);
    let mut relabelled = response.clone();
    relabelled.publisher = PublisherKey::new(SecretKey::from_slice(&[0x44; 32]).unwrap()).public();
    assert!(!relabelled.verify(&vpub, &nullifier));

    // A bundle nobody signed for is dropped whole — its sigils never land.
    let mut forged = bundle.clone();
    forged.sigils[0].msg.0[0] ^= 1;
    let outcome = archive
        .commit_block(block.height + 1, [1u8; 32], [encode_bundle(&forged)])
        .unwrap();
    assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
    assert!(outcome.publishers.is_empty());
}
