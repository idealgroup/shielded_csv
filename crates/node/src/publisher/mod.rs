//! The publisher node: accepts sigils from clients, bundles them, and
//! writes the bundles to the DA layer.
//!
//! In the first (permissioned) iteration of the protocol the publisher and
//! validator are the same party, so the publisher owns a pruned
//! [`Ledger<Pruned>`] view of the ledger (no sigil records — the consensus
//! window is all its checks need): submissions are pre-checked against the
//! current uniqueness window and the operator drives a single DA scan loop
//! for both roles via [`Publisher::ingest_block`].
//!
//! The flow is queue → bundle → publish:
//!
//! - [`Publisher::submit`] verifies the sigil signature, rejects
//!   nullifiers already spent within the window or already queued, and
//!   enqueues the rest.
//! - [`Publisher::flush`] serialises the queue into bundles of at most
//!   [`PublisherConfig::max_bundle_size`] wire-encoded sigils — the
//!   format [`Ledger`] ingestion parses — and publishes each bundle via
//!   the [`NullifierDa`] backend. Published sigils are drained from the
//!   queue per bundle, so a mid-flush error keeps the unpublished remainder
//!   queued.
//! - [`Publisher::ingest_block`] feeds a scanned DA block to the internal
//!   validator and prunes queued sigils whose nullifier has meanwhile
//!   been spent on-chain (e.g. by our own previous flush landing).
//!
//! Preconfirmations and fee-proof aggregation are future work.

use std::io;
use std::path::PathBuf;

use crate::da::NullifierDa;
use glass_core::claim::sigil::{Bundle, PublisherKey, Sigil, encode_bundle};
use glass_core::ledger::{
    BlockOutcome, Cursor, Ledger, LedgerConfig, Pruned, SharedLedger, SigilStore, share,
};
use glass_core::resource::id::PublicKey;

pub mod server;

/// The most sigils a bundle holds by default: as many as always fit one DA
/// payload. A sigil costs 128 bytes in its bundle plus a 33-byte anchor group
/// header when its anchor differs from its neighbour's, so the worst case is
/// 161 bytes each.
pub const MAX_BUNDLE_SIGILS: usize = 2000;

#[derive(Debug, Clone, Copy)]
pub struct PublisherConfig {
    /// Maximum number of sigils per DA publication.
    pub max_bundle_size: usize,
    /// Uniqueness window `B` of the internal validator view.
    pub window_blocks: u32,
}

/// Why a submission was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// The sigil's signature is invalid.
    InvalidSignature,
    /// The sigil's anchor is a root this publisher's ledger has never had:
    /// most likely a root newer than its scan, which it cannot judge yet.
    /// The client should resend once the publisher has caught up.
    UnknownAnchor,
    /// The sigil's anchor is an older root than the last `A` of this
    /// publisher's ledger, so no block will accept it.
    StaleAnchor,
    /// The nullifier was already spent within the uniqueness window.
    Spent,
    /// The nullifier is already waiting in the queue.
    AlreadyQueued,
}

/// A publisher backed by the DA layer `D`, over any ledger shape (its
/// `is_spent` checks only need the window SMT, which every shape carries).
/// The default shape is [`Pruned`]; a node sharing one ledger across services
/// hands in e.g. an [`Archival`](glass_core::ledger::Archival) handle via
/// [`Publisher::with_ledger`].
pub struct Publisher<D: NullifierDa, S: SigilStore = Pruned> {
    config: PublisherConfig,
    da: D,
    /// The identity this publisher signs its bundles with.
    key: PublisherKey,
    /// Sigils accepted but not yet published, in submission order.
    queue: Vec<Sigil>,
    /// The publisher's view of the ledger (publisher = validator in the
    /// permissioned iteration) — possibly shared with co-located services.
    validator: SharedLedger<S>,
}

impl<D: NullifierDa> Publisher<D, Pruned> {
    pub fn new(da: D, config: PublisherConfig, key: PublisherKey) -> Self {
        Self::with_ledger(
            da,
            config,
            key,
            share(Ledger::new(Self::validator_config(config))),
        )
    }

    /// A publisher whose validator persists to (and reloads from) `dir`, so it
    /// resumes with its accumulators, window, and scan cursor after a restart.
    pub fn open(
        da: D,
        config: PublisherConfig,
        key: PublisherKey,
        dir: PathBuf,
    ) -> io::Result<Self> {
        Ok(Self::with_ledger(
            da,
            config,
            key,
            share(Ledger::open(Self::validator_config(config), dir)?),
        ))
    }

    fn validator_config(config: PublisherConfig) -> LedgerConfig {
        LedgerConfig::new(config.window_blocks)
    }
}

impl<D: NullifierDa, S: SigilStore> Publisher<D, S> {
    /// A publisher over an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// the ledger's window matching `config.window_blocks`.
    pub fn with_ledger(
        da: D,
        config: PublisherConfig,
        key: PublisherKey,
        validator: SharedLedger<S>,
    ) -> Self {
        assert!(
            config.max_bundle_size > 0,
            "bundles must hold at least one sigil"
        );
        Self {
            config,
            da,
            key,
            queue: Vec::new(),
            validator,
        }
    }

    /// This publisher's identity — what its bundles are signed by and what
    /// ingest attributes its sigils to.
    pub fn publisher_pubkey(&self) -> PublicKey {
        self.key.public()
    }

    /// The validator's resume cursor (last ingested block), or `None` if it has
    /// ingested nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.validator.lock().unwrap().cursor()
    }

    pub fn config(&self) -> &PublisherConfig {
        &self.config
    }

    /// The shared handle to the internal ledger view.
    pub fn validator(&self) -> &SharedLedger<S> {
        &self.validator
    }

    /// Number of sigils waiting to be published.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Accept a client's sigil into the publication queue.
    ///
    /// Uniqueness is enforced from the publisher's own consensus view (the
    /// [`nullifier_is_spent`](glass_core::ledger::Ledger::nullifier_is_spent) check below, the rule the next block applies), not
    /// from a client-supplied proof: in the real protocol the nullifier's
    /// uniqueness is proven inside the client PCD, so nothing about it is
    /// transported alongside the sigil.
    pub fn submit(&mut self, sigil: Sigil) -> Result<(), SubmitError> {
        if !sigil.verify(&sigil.sig) {
            return Err(SubmitError::InvalidSignature);
        }
        let nullifier = sigil.nullifier();
        let validator = self.validator.lock().unwrap();
        // A root this ledger has never had cannot be judged: the block that
        // produced it may simply not have been scanned here yet.
        if validator.history_leaf_count_of(&sigil.anchor).is_none() {
            return Err(SubmitError::UnknownAnchor);
        }
        // Refused up front rather than at ingest: a stale-anchored sigil
        // would occupy a DA slot only to be dropped by every node, and its
        // wallet would wait on a publication that never comes.
        if !validator.anchor_is_fresh(&sigil.anchor) {
            return Err(SubmitError::StaleAnchor);
        }
        if validator.nullifier_is_spent(&nullifier) {
            return Err(SubmitError::Spent);
        }
        drop(validator);
        if self.queue.iter().any(|t| t.nullifier() == nullifier) {
            return Err(SubmitError::AlreadyQueued);
        }
        self.queue.push(sigil);
        Ok(())
    }

    /// Publish the queued sigils as bundles, returning one DA handle per
    /// bundle.
    ///
    /// Bundles are drained from the queue as they are published, so on error
    /// the queue still holds exactly the unpublished sigils.
    pub async fn flush(&mut self) -> Result<Vec<D::Handle>, D::Error> {
        let mut handles = Vec::new();
        while let Some(bundle) = self.next_bundle() {
            let payload = encode_bundle(&bundle);
            match self.da.publish(&payload).await {
                Ok(handle) => handles.push(handle),
                Err(e) => {
                    // The bundle was drained but never published; put it back
                    // so the queue still holds exactly the unpublished sigils.
                    self.requeue(bundle.sigils);
                    return Err(e);
                }
            }
        }
        Ok(handles)
    }

    /// Drain the next bundle (up to `max_bundle_size` sigils) for publication.
    /// Returns `None` when the queue is empty.
    ///
    /// This lets a caller publish to the (slow, awaiting) DA layer *without*
    /// holding a lock on the whole publisher: drain a bundle under the lock,
    /// release it, publish, and on failure return the bundle via
    /// [`Publisher::requeue`].
    pub fn next_bundle(&mut self) -> Option<Bundle> {
        // A sigil whose anchor went stale while it waited would be dropped
        // by every node at ingest; publishing it would only spend a DA slot.
        let ledger = self.validator.lock().unwrap();
        self.queue
            .retain(|sigil| ledger.anchor_is_fresh(&sigil.anchor));
        drop(ledger);
        if self.queue.is_empty() {
            return None;
        }
        let take = self.queue.len().min(self.config.max_bundle_size);
        Some(self.key.sign(self.queue.drain(..take).collect()))
    }

    /// Return a drained-but-unpublished bundle to the front of the queue. The
    /// queue holds one sigil per nullifier ([`Self::submit`] refuses a
    /// second), so a sigil whose nullifier was submitted again while the
    /// bundle was out is not returned.
    pub fn requeue(&mut self, sigils: Vec<Sigil>) {
        let sigils: Vec<Sigil> = sigils
            .into_iter()
            .filter(|sigil| {
                !self
                    .queue
                    .iter()
                    .any(|t| t.nullifier() == sigil.nullifier())
            })
            .collect();
        for (index, sigil) in sigils.into_iter().enumerate() {
            self.queue.insert(index, sigil);
        }
    }

    /// Feed a scanned DA block to the internal validator and prune queued
    /// sigils whose nullifier is now spent on-chain. Pure in-memory core; use
    /// [`Publisher::commit_block`] to also persist a disk-backed validator.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        let outcome = self
            .validator
            .lock()
            .unwrap()
            .ingest_block(height, payloads);
        self.prune_queue();
        outcome
    }

    /// Like [`Publisher::ingest_block`], but records the block hash and
    /// checkpoints the validator to disk (a no-op for an in-memory validator).
    /// Services driving a scan loop should use this.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        let outcome = self
            .validator
            .lock()
            .unwrap()
            .commit_block(height, block_hash, payloads)?;
        self.prune_queue();
        Ok(outcome)
    }

    /// Drop queued sigils whose nullifier the next block would refuse as
    /// spent (e.g. landed on-chain by our own flush or another publisher).
    fn prune_queue(&mut self) {
        let validator = self.validator.lock().unwrap();
        self.queue
            .retain(|sigil| !validator.nullifier_is_spent(&sigil.nullifier()));
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::da::NullifierScanner;
    use glass_core::claim::sigil::decode_bundle;
    use glass_core::testing::{bundle, sigil};

    /// In-memory DA backend recording published payloads.
    #[derive(Clone, Default)]
    struct MockDa {
        published: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    #[derive(Clone, Debug)]
    struct MockHandle(usize);

    struct MockScanner;

    impl NullifierScanner for MockScanner {
        type Error = Infallible;
        type Block = crate::da::memory::MemoryBlock;

        async fn next_block(&mut self) -> Result<Self::Block, Infallible> {
            std::future::pending().await
        }

        async fn try_next_block(&mut self) -> Result<Option<Self::Block>, Infallible> {
            Ok(None)
        }
    }

    impl NullifierDa for MockDa {
        type Handle = MockHandle;
        type Error = Infallible;
        type Scanner = MockScanner;

        const MAY_LAG: bool = false;

        async fn publish(&self, data: &[u8]) -> Result<MockHandle, Infallible> {
            let mut published = self.published.lock().unwrap();
            published.push(data.to_vec());
            Ok(MockHandle(published.len() - 1))
        }

        async fn tip_height(&self) -> Result<Option<u32>, Infallible> {
            Ok(None)
        }

        async fn block_hash(&self, _height: u32) -> Result<Option<[u8; 32]>, Infallible> {
            Ok(None)
        }

        fn scanner(&self, _from_height: u32) -> MockScanner {
            MockScanner
        }
    }

    fn publisher(max_bundle_size: usize) -> Publisher<MockDa> {
        Publisher::new(
            MockDa::default(),
            PublisherConfig {
                max_bundle_size,
                window_blocks: 2,
            },
            glass_core::testing::test_publisher(),
        )
    }

    /// A root the publisher's ledger has never had is neither fresh nor
    /// stale: the publisher may be behind the block that produced it, so the
    /// answer is to resend later, not to re-sign.
    #[test]
    fn submit_defers_an_anchor_it_has_not_seen() {
        let mut publisher = publisher(8);
        let unseen =
            glass_core::testing::sigil_anchored(9, glass_core::ledger::StateRoot([7u8; 32]));
        assert_eq!(publisher.submit(unseen), Err(SubmitError::UnknownAnchor));
        // A root the ledger has had is judged on freshness instead: the
        // genesis root is fresh on a new ledger.
        assert_eq!(publisher.submit(sigil(9)), Ok(()));
    }

    /// A sigil whose anchor has aged past `A` roots is refused at submit,
    /// the same rule ingest would apply to it; one that aged while queued
    /// is dropped rather than published.
    #[test]
    fn submit_rejects_a_stale_anchor() {
        use glass_core::parameters::A;
        let mut publisher = publisher(8);
        // Queued while fresh, at the genesis root.
        assert_eq!(publisher.submit(sigil(8)), Ok(()));
        let mut anchor = glass_core::ledger::StateRoot::genesis().digest();
        for i in 1..=u128::from(A) {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&i.to_le_bytes());
            let filler = glass_core::resource::id::IDSeed(bytes)
                .genesis_privkey(&glass_core::hash::ZERO_DIGEST)
                .sign_account_state(
                    &glass_core::claim::sigil::AccountStateCommitment::dummy(i),
                    anchor,
                );
            publisher
                .commit_block(
                    i as u32,
                    [i as u8; 32],
                    [glass_core::testing::bundle(&[filler])],
                )
                .unwrap();
            anchor = publisher.validator().lock().unwrap().root().digest();
        }
        // Anchored at the genesis root, now `A` roots back.
        assert_eq!(publisher.submit(sigil(7)), Err(SubmitError::StaleAnchor));
        // The one queued earlier aged the same way, and is not bundled.
        assert!(publisher.next_bundle().is_none());
        // Anchored at the tip, accepted.
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&7u128.to_le_bytes());
        let fresh = glass_core::resource::id::IDSeed(bytes)
            .genesis_privkey(&glass_core::hash::ZERO_DIGEST)
            .sign_account_state(
                &glass_core::claim::sigil::AccountStateCommitment::dummy(7),
                anchor,
            );
        assert_eq!(publisher.submit(fresh), Ok(()));
    }

    #[test]
    fn submit_rejects_queue_duplicates() {
        let mut publisher = publisher(8);
        assert_eq!(publisher.submit(sigil(1)), Ok(()));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::AlreadyQueued));
        assert_eq!(publisher.pending(), 1);
    }

    /// A wallet resending its sigil while the bundle carrying it is out to
    /// the DA layer queues it again; a failed publish must not return a
    /// second copy.
    #[test]
    fn requeue_skips_nullifiers_queued_meanwhile() {
        let mut publisher = publisher(8);
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();
        let bundle = publisher.next_bundle().unwrap();
        assert_eq!(publisher.submit(sigil(1)), Ok(()));
        publisher.requeue(bundle.sigils);
        assert_eq!(publisher.pending(), 2);
        let bundle = publisher.next_bundle().unwrap();
        assert!(decode_bundle(&encode_bundle(&bundle)).is_some());
    }

    #[test]
    fn submit_rejects_nullifiers_spent_in_window() {
        let mut publisher = publisher(8);
        publisher.ingest_block(1, [bundle(&[sigil(1)])]);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Spent));

        // Empty blocks do not advance the window (it counts
        // nullifier-bearing blocks): still spent.
        publisher.ingest_block(2, Vec::<Vec<u8>>::new());
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Spent));

        // After two nullifier-bearing blocks (B = 2) it is submittable again.
        publisher.ingest_block(3, [bundle(&[sigil(2)])]);
        publisher.ingest_block(4, [bundle(&[sigil(3)])]);
        assert_eq!(publisher.submit(sigil(1)), Ok(()));
    }

    #[tokio::test]
    async fn flush_chunks_bundles_and_drains_queue() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(sigil(i)).unwrap();
        }
        let handles = publisher.flush().await.unwrap();
        // 2 + 2 + 1 bundles, in publication order.
        assert_eq!(
            handles.iter().map(|h| h.0).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(publisher.pending(), 0);

        let published = publisher.da.published.lock().unwrap().clone();
        assert_eq!(
            published
                .iter()
                .map(|payload| decode_bundle(payload).unwrap().sigils.len())
                .collect::<Vec<_>>(),
            vec![2, 2, 1]
        );

        // Flushing an empty queue publishes nothing.
        assert!(publisher.flush().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn published_bundles_round_trip_through_the_validator() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(sigil(i)).unwrap();
        }
        publisher.flush().await.unwrap();

        // Feed our own publications back, as the DA scanner would.
        let payloads = publisher.da.published.lock().unwrap().clone();
        let outcome = publisher.ingest_block(1, payloads);
        assert_eq!((outcome.accepted, outcome.rejected), (5, 0));
        // The pruned shape maintains the full accumulator state.
        assert_ne!(outcome.root.digest(), glass_core::hash::ZERO_DIGEST);

        // All five are now spent in the window.
        assert_eq!(publisher.submit(sigil(3)), Err(SubmitError::Spent));
    }

    #[test]
    fn ingest_prunes_queued_sigils_published_elsewhere() {
        let mut publisher = publisher(8);
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();

        // Another publisher lands sigil 1 on the DA layer first.
        publisher.ingest_block(1, [bundle(&[sigil(1)])]);

        assert_eq!(publisher.pending(), 1);
        assert_eq!(
            publisher.queue[0].nullifier(),
            sigil(2).nullifier(),
            "only the unpublished sigil remains queued"
        );
    }
    /// Ignored network tests against Mutinynet. They share the DA-layer test
    /// wallet (see [`crate::da::annex::test_support`]); fund the address
    /// printed by `print_publisher_address` via
    /// <https://faucet.mutinynet.com/>.
    mod mutinynet {
        use std::collections::HashSet;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        use super::*;
        use crate::da::NullifierScanner;
        use crate::da::annex::test_support::shared_da;
        use glass_core::ledger::accumulator::{Accumulator, NonInclusionAccumulator};
        use glass_core::ledger::smt::{SmtAccumulator, key_of};

        /// Print the shared test wallet's funding address.
        ///
        /// Run with
        /// `cargo test print_publisher_address -- --ignored --nocapture`.
        #[test]
        #[ignore]
        fn print_publisher_address() {
            println!("Publisher address: {}", shared_da().address());
        }

        /// Full publisher round-trip against Mutinynet: submit three
        /// sigils, flush them as annex bundles (2 + 1 across two
        /// transactions), then scan the chain and feed our own publications
        /// back through the internal validator until both bundles confirm.
        ///
        /// `#[ignore]` — needs network access and a funded wallet. If it
        /// fails with `InsufficientFunds`, fund the printed address from
        /// <https://faucet.mutinynet.com/> and re-run:
        ///
        /// `cargo test publisher_flush_and_ingest_mutinynet -- --ignored --nocapture`
        ///
        /// Takes ~1-2 Mutinynet blocks (~30-60s).
        #[tokio::test]
        #[ignore]
        async fn publisher_flush_and_ingest_mutinynet() {
            let da = shared_da();
            println!(
                "Publisher address: {} (fund via https://faucet.mutinynet.com/ on InsufficientFunds)",
                da.address()
            );

            // Several Mutinynet blocks (~30s each), so the test fails fast
            // instead of hanging if the chain stalls.
            const TEST_TIMEOUT: Duration = Duration::from_secs(300);

            // Unique seeds per run so repeated runs spend fresh nullifiers.
            let base = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let sigils: Vec<Sigil> = (0..3).map(|i| sigil(base + i as u128)).collect();

            let mut publisher = tokio::time::timeout(TEST_TIMEOUT, async {
                let start_tip = da.backend().tip_height().await.expect("tip height");

                let mut publisher = Publisher::new(
                    da,
                    PublisherConfig {
                        max_bundle_size: 2,
                        window_blocks: 8,
                    },
                    glass_core::testing::test_publisher(),
                );
                for sigil in &sigils {
                    publisher.submit(*sigil).expect("submit");
                }
                assert_eq!(publisher.pending(), 3);

                let handles = publisher
                    .flush()
                    .await
                    .expect("flush (fund the address above if this is InsufficientFunds)");
                assert_eq!(
                    handles.len(),
                    2,
                    "3 sigils at bundle size 2 → 2 publications"
                );
                assert_eq!(publisher.pending(), 0);
                for handle in &handles {
                    println!("published bundle: https://mutinynet.com/tx/{}", handle.0);
                }

                // Scan our publications back, as any full node would, and feed
                // them to the internal validator until both bundles are seen.
                let mut waiting: HashSet<_> = handles.iter().map(|h| h.0).collect();
                let mut scanner = da.scanner(start_tip + 1);
                while !waiting.is_empty() {
                    let block = scanner.next_block().await.expect("scan");
                    for publication in &block.publications {
                        waiting.remove(&publication.handle.0);
                    }
                    let payloads: Vec<Vec<u8>> = block
                        .publications
                        .iter()
                        .map(|publication| publication.data.clone())
                        .collect();
                    let outcome = publisher.ingest_block(block.height, payloads);
                    println!(
                        "block {}: accepted {}, rejected {}",
                        block.height, outcome.accepted, outcome.rejected
                    );
                }
                publisher
            })
            .await
            .expect("bundles did not confirm within the timeout");

            // Every published nullifier is now spent within the window.
            for sigil in &sigils {
                assert_eq!(
                    publisher.submit(*sigil),
                    Err(SubmitError::Spent),
                    "confirmed nullifier must be spent in the window"
                );
            }

            // The scanned publications landed in the window SMT: each
            // nullifier's non-inclusion proof must fail against the live SMT
            // root, which the signed root's tip history leaf commits to.
            let validator = publisher.validator().lock().unwrap();
            let (window, root) = (validator.window(), validator.root());
            assert_ne!(root.digest(), glass_core::hash::ZERO_DIGEST);
            let non_inclusion_root = window.smt().get_root();
            for sigil in &sigils {
                let key = key_of(&sigil.nullifier().0);
                let proof = window.smt().get_non_inclusion_proof(&key);
                assert!(
                    !SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                    "spent nullifier must not have a valid non-inclusion proof"
                );
            }

            // A nullifier we never published still proves non-inclusion
            // against the same on-chain-derived root.
            let unseen = sigil(base + 999).nullifier();
            let key = key_of(&unseen.0);
            let proof = window.smt().get_non_inclusion_proof(&key);
            assert!(
                SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                "unseen nullifier must prove non-inclusion"
            );
        }
    }
}
