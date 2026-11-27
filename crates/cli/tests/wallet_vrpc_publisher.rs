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

use glass_core::archive::Archive;
use glass_core::claim::sigil::PublisherKey;
use glass_core::claim::sigil::{Nullifier, decode_bundle, encode_bundle};
use glass_core::ledger::{LedgerRef, StateRoot, accumulator::HistoryExtension};
use glass_core::resource::value::Value;
use glass_core::validator::{AttestedRoot, ValidatorKey};
use glass_core::vrpc::{Vrpc, VrpcConfig};
use glass_node::da::memory::{MemoryDa, MemoryScanner};
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publisher::{Publisher, PublisherConfig, SubmitError};
use glass_wallet::{CoinCode, Wallet, WalletError};

/// The smallest consensus window a network may configure: the maximum anchor
/// age `A`.
const WINDOW: u32 = glass_core::parameters::MAX_ANCHOR_AGE;

/// A ledger the exclusion ranges a wallet catches up over are drawn from.
trait Ranges {
    /// The range for `w`'s key from its anchor to `end`.
    fn range_to(&self, w: &Wallet, end: &StateRoot) -> glass_core::vrpc::RangeNonInclusionResponse;
    /// The consistency proof from `from` to `to`.
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension;
}

impl<S: glass_core::ledger::SigilStore> Ranges for glass_core::vrpc::VrpcService<S> {
    fn range_to(&self, w: &Wallet, end: &StateRoot) -> glass_core::vrpc::RangeNonInclusionResponse {
        self.range_non_inclusion_as_of(w.next_nullifier(), &w.anchor(), end)
            .expect("the wallet's anchor and the end are in the vRPC's history")
    }
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension {
        self.root_consistency_between(from, to).unwrap().proof
    }
}

impl Ranges for Archive {
    fn range_to(&self, w: &Wallet, end: &StateRoot) -> glass_core::vrpc::RangeNonInclusionResponse {
        self.range_non_inclusion_as_of(w.next_nullifier(), &w.anchor(), end)
            .expect("the wallet's anchor and the end are in the archive's history")
    }
    fn chain(&self, from: &StateRoot, to: &StateRoot) -> HistoryExtension {
        self.root_consistency_between(from, to).unwrap().proof
    }
}

/// Catch `w` up onto `to`: one Exclude step over the range `ranges` serves
/// for its key from its anchor to `to`, chained from its ledger state.
fn catch_up(w: &mut Wallet, ranges: &impl Ranges, to: StateRoot) {
    let range = ranges.range_to(w, &to);
    let ledger = range.range.tiles.last().unwrap().block.ledger();
    let chain = glass_core::relations::Chain::Extends(ranges.chain(&w.ledger_state(), &to));
    w.exclude(ledger, &range.range.tiles, chain).unwrap();
}

/// One payment on its own sigil: `send`, a catch-up over the range
/// `ranges` serves for the wallet's key from its anchor to the ledger state
/// it holds, then `finalise`.
fn pay(
    w: &mut Wallet,
    ranges: &impl Ranges,
    to: glass_core::resource::id::Address,
    amount: Value,
) -> (
    glass_core::claim::coin::Coin,
    glass_core::transaction::Transaction,
) {
    let coin = w.send(to, amount).unwrap();
    catch_up(w, ranges, w.ledger_state());
    (coin, w.finalise().unwrap())
}

/// `root` as the validator a wallet pins attests it.
fn attest(root: StateRoot) -> AttestedRoot {
    let key = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
    glass_core::testing::attested(&key, root)
}

/// The vRPC's current root and its history point — what a wallet anchors to.
fn tip(vrpc: &Vrpc) -> StateRoot {
    vrpc.non_inclusion(Nullifier::RESERVED).root
}

/// Catch a wallet up onto `root` ([`catch_up`]).
fn anchor(wallet: &mut Wallet, vrpc: &Vrpc, root: StateRoot) {
    catch_up(wallet, vrpc, root);
}

#[tokio::test]
async fn wallet_publishes_after_advancing_its_anchor_from_the_vrpc() {
    let da = MemoryDa::default();

    // The vRPC and the publisher run the SAME consensus window B=A+1 (as every
    // node must); the vRPC additionally retains B'=2B blocks of history.
    let mut vrpc = Vrpc::new(VrpcConfig {
        uniqueness_window: WINDOW,
        max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
        retention: 2 * WINDOW,
    });
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            max_queue: 10_000,
            uniqueness_window: WINDOW,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
        },
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );

    // A funded wallet and a recipient.
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut wallet = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), WINDOW);
    wallet.mint(Value(10)).unwrap();
    let mut recipient_wallet =
        Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), WINDOW);
    let recipient = recipient_wallet.address();

    // Anchoring comes first: the wallet moves its ledger state onto the vRPC's
    // current root by consistency proof. Its next nullifier, fixed at
    // generation, does not move.
    anchor(&mut wallet, &vrpc, tip(&vrpc));
    // The wallet consults the vRPC for its *upcoming* nullifier: it is unspent
    // (empty ledger), and the proof's signed root is what the new account state
    // anchors to. The proof is a client-side check + anchor source — it is NOT
    // attached to the transaction.
    let nullifier = wallet.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&nullifier));
    anchor(&mut wallet, &vrpc, proof.root);
    let (coin, tx) = pay(&mut wallet, &vrpc, recipient, Value(3));
    assert_eq!(tx.sigil.nullifier(), nullifier);

    // The publisher accepts the bare sigil on its own consensus view.
    assert!(publisher.submit(tx.sigil).is_ok());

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
    assert!(!vrpc.non_inclusion(nullifier).verify(&nullifier));
    assert_eq!(publisher.submit(tx.sigil), Err(SubmitError::Landed));

    // Receive-side: before crediting the coin, the recipient asks the vRPC to
    // prove the sender's transition landed — a membership proof for the sender's
    // nullifier against the signed root.
    let landed = vrpc
        .inclusion(nullifier)
        .expect("the spend is in the window");
    assert!(landed.verify(&nullifier));
    // The sender ratchets, which times the coin; only then is there a coin
    // proof to hand over, and only against that is the coin credited.
    let chain = vrpc
        .root_consistency_between(&wallet.ledger_state(), &landed.root)
        .unwrap()
        .proof;
    let finalised = wallet
        .ratchet(&landed, &attest(landed.root), &chain)
        .unwrap();
    assert_eq!(finalised, vec![coin.anchored(landed.root)]);
    let proof = wallet.coin_proof(&CoinCode::new(&coin)).unwrap();
    anchor(&mut recipient_wallet, &vrpc, landed.root);
    recipient_wallet
        .receive_proof(
            &proof,
            &glass_core::relations::Chain::Extends(HistoryExtension::default()),
        )
        .unwrap();
    assert_eq!(recipient_wallet.balance(), Value(3));

    // A nullifier that never hit the ledger has no inclusion proof — the
    // recipient of a fabricated coin refuses to credit it.
    let (_c, phantom) = {
        let mut w = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), WINDOW);
        w.mint(Value(2)).unwrap();
        pay(
            &mut w,
            &vrpc,
            Wallet::generate(&mut rng).address(),
            Value(1),
        )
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
    // Retention well past B, so the vRPC alone can tile the whole range.
    let mut vrpc = Vrpc::new(VrpcConfig {
        uniqueness_window: B,
        max_anchor_age: B,
        retention: 64,
    });
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 1,
            max_queue: 10_000,
            uniqueness_window: B,
            max_anchor_age: B,
        },
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );
    let mut scanner = da.scanner(0);
    let mut rng: rand::rngs::StdRng = rand::make_rng();

    // One unrelated block first, so the ledger has history for a genesis key to
    // be anchored *after*.
    filler_block(&mut publisher, &mut vrpc, &mut scanner, &mut rng).await;

    // Alice's account is created against that root, so her identity binds it
    // and her exclusion range starts at leaf 1. She then spends her genesis key.
    let root = vrpc.non_inclusion(Nullifier::RESERVED).root;
    let ledger = vrpc.ledger().lock().unwrap().ledger_ref_of(&root).unwrap();
    let mut alice = Wallet::generate_at_with_window(&mut rng, ledger, B);
    alice.mint(Value(10)).unwrap();
    assert_eq!(alice.anchor(), root, "the ID bound the root after block 1");
    // A copy that keeps pointing at the genesis key after it is spent.
    let stale = alice.clone();
    let (_coin, tx) = pay(
        &mut alice,
        &vrpc,
        Wallet::generate(&mut rng).address(),
        Value(3),
    );
    assert!(publisher.submit(tx.sigil).is_ok());
    publish_pending(&mut publisher, &mut vrpc, &mut scanner).await;
    // The publication landed: Alice ratchets on it, which rotates her key.
    let landed = vrpc.inclusion(tx.sigil.nullifier()).unwrap();
    let chain = vrpc
        .root_consistency_between(&alice.ledger_state(), &landed.root)
        .unwrap();
    alice
        .ratchet(&landed, &attest(landed.root), &chain.proof)
        .unwrap();

    // Two more blocks: the spend is now outside the window B entirely.
    for _ in 0..2 {
        filler_block(&mut publisher, &mut vrpc, &mut scanner, &mut rng).await;
    }
    // Alice's next key became spendable at the block the sigil she just
    // published landed in — block 2, the one after her key's origin — so its
    // range starts at that block's root regardless of the ledger moving on
    // since.
    assert_eq!(alice.anchor(), landed.root);
    assert_eq!(landed.inclusion.block.ordinal, 2);
    let nullifier = alice.next_nullifier();
    let range = vrpc
        .range_non_inclusion(nullifier, &alice.anchor())
        .expect("the vRPC retains the whole span");
    assert_eq!(range.range.anchor_block.ordinal, 2);
    assert_eq!(
        alice.verify_lifetime_uniqueness(&range, &attest(range.root), B),
        Ok(())
    );

    // The stale copy's next nullifier is the already-spent genesis one. The
    // window has forgotten that spend — a plain non-inclusion proof over B now
    // says "unspent" — but the lifetime range still catches it.
    let spent = stale.next_nullifier();
    assert!(vrpc.non_inclusion(spent).verify(&spent));
    let range = vrpc.range_non_inclusion(spent, &stale.anchor()).unwrap();
    assert_eq!(
        stale.verify_lifetime_uniqueness(&range, &attest(range.root), B),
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
    let mut w =
        Wallet::generate_at_with_window(rng, LedgerRef::genesis(), vrpc.uniqueness_window());
    w.mint(Value(2)).unwrap();
    anchor(&mut w, vrpc, tip(vrpc));
    let (_coin, tx) = pay(&mut w, &*vrpc, Wallet::generate(rng).address(), Value(1));
    assert!(publisher.submit(tx.sigil).is_ok());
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
    // A deliberately tiny consensus window B=2, with A = B, so history
    // expires from the window quickly; the vRPC retains B'=4 and the archive
    // keeps everything.
    const B: u32 = 2;
    let da = MemoryDa::default();

    let mut vrpc = Vrpc::new(VrpcConfig {
        uniqueness_window: B,
        max_anchor_age: B,
        retention: 4,
    });
    let mut archive = Archive::with_config(glass_core::ledger::LedgerConfig {
        consensus: glass_core::parameters::Consensus::new(B, B),
        ..glass_core::ledger::LedgerConfig::unbounded_retention(B)
    });
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            max_queue: 10_000,
            uniqueness_window: B,
            max_anchor_age: B,
        },
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
    );

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), B);
    alice.mint(Value(10)).unwrap();
    let mut bob = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), B);

    // Alice consults the vRPC (anchor + unspent check), pays Bob, and hands over
    // one coin code. Anchoring comes first: a genesis account's first ephemeral
    // key exists only once an accumulator is bound.
    anchor(&mut alice, &vrpc, tip(&vrpc));
    let nullifier = alice.next_nullifier();
    let proof = vrpc.non_inclusion(nullifier);
    assert!(proof.verify(&nullifier));
    anchor(&mut alice, &vrpc, proof.root);
    let (coin, tx) = pay(&mut alice, &vrpc, bob.address(), Value(3));
    assert_eq!(alice.last_nullifier(), Some(nullifier));
    assert!(publisher.submit(tx.sigil).is_ok());
    // The handoff string is what actually travels from Alice to Bob.
    let code: CoinCode = CoinCode::new(&coin).to_string().parse().unwrap();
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
    assert!(vrpc.inclusion(nullifier).unwrap().verify(&nullifier));
    assert!(archive.inclusion(nullifier).unwrap().verify(&nullifier));

    // Two more nullifier-bearing blocks push the spend out of the B=2 window.
    for _ in 0..2 {
        let mut w = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), B);
        w.mint(Value(2)).unwrap();
        // The range from the genesis root, which the pruned vRPC no longer
        // serves whole; the archive does.
        catch_up(&mut w, &archive, tip(&vrpc));
        let (_c, t) = pay(
            &mut w,
            &archive,
            Wallet::generate(&mut rng).address(),
            Value(1),
        );
        assert!(publisher.submit(t.sigil).is_ok());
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
    assert!(vrpc.non_inclusion(nullifier).verify(&nullifier));
    assert!(vrpc.inclusion(nullifier).unwrap().verify(&nullifier));

    // Push the spend past the vRPC's retention B': only now does its
    // inclusion reach end, and the archive is the fallback.
    for _ in 0..2 {
        let mut w = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), B);
        w.mint(Value(2)).unwrap();
        // The range from the genesis root, which the pruned vRPC no longer
        // serves whole; the archive does.
        catch_up(&mut w, &archive, tip(&vrpc));
        let (_c, t) = pay(
            &mut w,
            &archive,
            Wallet::generate(&mut rng).address(),
            Value(1),
        );
        assert!(publisher.submit(t.sigil).is_ok());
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
    // signed root, so Alice ratchets on it and hands Bob the proof.
    let landed = archive.inclusion(nullifier).unwrap();
    assert!(landed.verify(&nullifier));
    let chain = archive
        .root_consistency_between(&alice.ledger_state(), &landed.root)
        .unwrap();
    alice
        .ratchet(&landed, &attest(landed.root), &chain.proof)
        .unwrap();
    let proof = alice.coin_proof(&code).unwrap();
    // Bob credits the coin *as Alice recorded it*, moving onto its time by
    // the archive's chain from the root he holds — the proof names the
    // payee, so one for someone else would be refused here.
    let chain = archive.chain(&bob.ledger_state(), &landed.root);
    bob.receive_proof(&proof, &glass_core::relations::Chain::Extends(chain))
        .unwrap();
    assert_eq!(bob.balance(), Value(3));
}

/// Publisher identity end to end: what the publisher signs on the DA layer is
/// what consensus attributes the sigil to, and an inclusion proof carries that
/// attribution all the way back to a client.
#[tokio::test]
async fn publish_scan_ingest_attributes_the_configured_publisher() {
    let da = MemoryDa::default();
    let publisher_key = PublisherKey::new(SecretKey::from_slice(&[0x33; 32]).unwrap());
    let identity = publisher_key.public();

    let mut archive = Archive::new(WINDOW);
    let mut publisher = Publisher::new(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 4,
            max_queue: 10_000,
            uniqueness_window: WINDOW,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
        },
        publisher_key,
    );
    assert_eq!(publisher.publisher_pubkey(), identity);

    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), WINDOW);
    alice.mint(Value(10)).unwrap();
    // A fresh archive is at the genesis root, which the wallet already holds.
    assert_eq!(alice.ledger_state(), archive.ledger().root());
    let nullifier = alice.next_nullifier();
    let (_coin, tx) = pay(
        &mut alice,
        &archive,
        Wallet::generate(&mut rng).address(),
        Value(3),
    );
    assert!(publisher.submit(tx.sigil).is_ok());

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
    // into the history leaf: re-labelling it breaks verification.
    let response = archive.inclusion(nullifier).unwrap();
    assert!(response.verify(&nullifier));
    assert_eq!(response.inclusion.record.publisher, identity);
    let mut relabelled = response.clone();
    relabelled.inclusion.record.publisher =
        PublisherKey::new(SecretKey::from_slice(&[0x44; 32]).unwrap()).public();
    assert!(!relabelled.verify(&nullifier));

    // A bundle nobody signed for is dropped whole — its sigils never land.
    let mut forged = bundle.clone();
    forged.sigils[0].msg.0[0] ^= 1;
    let outcome = archive
        .commit_block(block.height + 1, [1u8; 32], [encode_bundle(&forged)])
        .unwrap();
    assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
    assert!(outcome.publishers.is_empty());
}
