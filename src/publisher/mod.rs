//! The publisher node: accepts sigils from clients, bundles them, and
//! writes the bundles to the DA layer.
//!
//! In the first (permissioned) iteration of the protocol the publisher and
//! validator are the same party, so the publisher owns a pruned
//! [`Ledger<NonInclusionOnly>`] view of the ledger (the consensus window is
//! all it needs for its checks): submissions are pre-checked
//! against the current uniqueness window and the operator drives a single DA
//! scan loop for both roles via [`Publisher::ingest_block`].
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

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;

use secp256k1::XOnlyPublicKey;

use crate::claim::sigil::{Sigil, encode_bundle};
use crate::da::NullifierDa;
use crate::ledger::{
    BlockOutcome, Cursor, Ledger, LedgerConfig, LedgerState, NonInclusionOnly, SharedLedger,
    WindowQueries, share,
};
use crate::poseidon::Digest;
use crate::transaction::Transaction;

pub mod server;

#[derive(Debug, Clone, Copy)]
pub struct PublisherConfig {
    /// Maximum number of sigils per DA publication.
    pub max_bundle_size: usize,
    /// Uniqueness window `B` of the internal validator view.
    pub window_blocks: u32,
    /// Validator public key to verify attached vRPC uniqueness proofs against.
    /// `Some` requires every submission to carry a non-inclusion proof signed
    /// by this validator (the light-client path); `None` disables the check,
    /// accepting submissions on the publisher's own ledger view alone.
    pub trusted_validator: Option<XOnlyPublicKey>,
}

/// Why a submission was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// The sigil's signature is invalid.
    InvalidSignature,
    /// The nullifier was already spent within the uniqueness window.
    Spent,
    /// The nullifier is already waiting in the queue.
    AlreadyQueued,
    /// A trusted validator is configured but the transaction carried no
    /// uniqueness proof.
    MissingUniquenessProof,
    /// The attached uniqueness proof is invalid: not signed by the trusted
    /// validator, does not verify, or is for a different nullifier.
    InvalidUniquenessProof,
    /// The uniqueness proof is against a root older than the consensus window
    /// `B` — the client must refresh its anchor to a recent root and re-prove.
    StaleUniquenessProof,
}

/// A publisher backed by the DA layer `D`, over any ledger shape carrying
/// the consensus window (its `is_spent` checks only need the SMT). The
/// default shape is the pruned [`NonInclusionOnly`]; a node sharing one
/// ledger across services hands in e.g. a [`FullState`](crate::ledger::FullState)
/// handle via [`Publisher::with_ledger`].
pub struct Publisher<D: NullifierDa, S: LedgerState = NonInclusionOnly> {
    config: PublisherConfig,
    da: D,
    /// Sigils accepted but not yet published, in submission order.
    queue: Vec<Sigil>,
    /// The publisher's view of the ledger (publisher = validator in the
    /// permissioned iteration) — possibly shared with co-located services.
    validator: SharedLedger<S>,
    /// The SMT roots of the last `B` committed blocks (plus the current one):
    /// a uniqueness proof is only fresh if it was made against one of these.
    recent_smt_roots: VecDeque<Digest>,
}

impl<D: NullifierDa> Publisher<D, NonInclusionOnly> {
    pub fn new(da: D, config: PublisherConfig) -> Self {
        Self::with_ledger(
            da,
            config,
            share(Ledger::new(Self::validator_config(config))),
        )
    }

    /// A publisher whose validator persists to (and reloads from) `dir`, so it
    /// resumes with its accumulators, window, and scan cursor after a restart.
    pub fn open(da: D, config: PublisherConfig, dir: PathBuf) -> io::Result<Self> {
        Ok(Self::with_ledger(
            da,
            config,
            share(Ledger::open(Self::validator_config(config), dir)?),
        ))
    }

    fn validator_config(config: PublisherConfig) -> LedgerConfig {
        LedgerConfig::new(config.window_blocks)
    }
}

impl<D: NullifierDa, S: LedgerState> Publisher<D, S>
where
    Ledger<S>: WindowQueries,
{
    /// A publisher over an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// the ledger's window matching `config.window_blocks`.
    pub fn with_ledger(da: D, config: PublisherConfig, validator: SharedLedger<S>) -> Self {
        assert!(
            config.max_bundle_size > 0,
            "bundles must hold at least one sigil"
        );
        // Seed with the ledger's current SMT root so a proof against the
        // present state is accepted before any block has been committed.
        let initial_root = validator.lock().unwrap().root().non_inclusion;
        Self {
            config,
            da,
            queue: Vec::new(),
            validator,
            recent_smt_roots: initial_root.into_iter().collect(),
        }
    }

    /// Record a freshly committed block's SMT root, capping the ring at the
    /// consensus window `B` (plus the current root).
    fn record_root(&mut self, outcome: &BlockOutcome) {
        if let Some(root) = outcome.root.non_inclusion {
            self.recent_smt_roots.push_back(root);
            while self.recent_smt_roots.len() > self.config.window_blocks as usize + 1 {
                self.recent_smt_roots.pop_front();
            }
        }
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

    /// Verify a transaction's attached vRPC uniqueness proof against the
    /// configured trusted validator, if any.
    ///
    /// With no `trusted_validator` configured this is a no-op (the publisher
    /// relies on its own ledger view). With one configured, the transaction
    /// must carry a non-inclusion proof that (a) verifies against that
    /// validator's signed root and (b) is for this sigil's own nullifier — so a
    /// proof for some other nullifier cannot be replayed here.
    ///
    /// The proof's root must be *recent*: within the last `B` committed blocks
    /// (the consensus window). A client whose anchor has aged past `B` cannot
    /// transact until it refreshes to a newer root — the publisher can only
    /// judge uniqueness over its window, so a proof older than that is
    /// meaningless. [`Publisher::submit`]'s own
    /// [`is_spent`](LedgerState::is_spent) check remains the authoritative,
    /// up-to-the-tip guard against a double spend.
    pub fn verify_uniqueness(&self, tx: &Transaction) -> Result<(), SubmitError> {
        let Some(validator) = self.config.trusted_validator else {
            return Ok(());
        };
        let Some(proof) = &tx.uniqueness else {
            return Err(SubmitError::MissingUniquenessProof);
        };
        // `verify` binds the proof to this sigil's own nullifier, so a proof
        // minted for some other nullifier cannot be replayed here.
        if !proof.verify(&validator, &tx.sigil.nullifier()) {
            return Err(SubmitError::InvalidUniquenessProof);
        }
        // Freshness: the proof must be against a root within the window `B`.
        let fresh = proof
            .signed_root
            .root
            .non_inclusion
            .is_some_and(|root| self.recent_smt_roots.contains(&root));
        if !fresh {
            return Err(SubmitError::StaleUniquenessProof);
        }
        Ok(())
    }

    /// Accept a client's sigil into the publication queue.
    pub fn submit(&mut self, sigil: Sigil) -> Result<(), SubmitError> {
        if !sigil.verify(&sigil.sig) {
            return Err(SubmitError::InvalidSignature);
        }
        let nullifier = sigil.nullifier();
        if self.validator.lock().unwrap().state().is_spent(&nullifier) {
            return Err(SubmitError::Spent);
        }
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
        while !self.queue.is_empty() {
            let take = self.queue.len().min(self.config.max_bundle_size);
            let bundle = encode_bundle(&self.queue[..take]);
            handles.push(self.da.publish(&bundle).await?);
            self.queue.drain(..take);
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
    pub fn next_bundle(&mut self) -> Option<Vec<Sigil>> {
        if self.queue.is_empty() {
            return None;
        }
        let take = self.queue.len().min(self.config.max_bundle_size);
        Some(self.queue.drain(..take).collect())
    }

    /// Return a drained-but-unpublished bundle to the front of the queue, in
    /// submission order.
    pub fn requeue(&mut self, sigils: Vec<Sigil>) {
        for (index, sigil) in sigils.into_iter().enumerate() {
            self.queue.insert(index, sigil);
        }
    }

    /// Encode a set of sigils as a DA bundle payload.
    pub fn encode_bundle(sigils: &[Sigil]) -> Vec<u8> {
        encode_bundle(sigils)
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
        self.record_root(&outcome);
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
        self.record_root(&outcome);
        self.prune_queue();
        Ok(outcome)
    }

    /// Drop queued sigils whose nullifier is now spent within the validator's
    /// window (e.g. landed on-chain by our own flush or another publisher).
    fn prune_queue(&mut self) {
        let validator = self.validator.lock().unwrap();
        self.queue
            .retain(|sigil| !validator.state().is_spent(&sigil.nullifier()));
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::claim::sigil::{AccountStateCommitment, decode_bundle};
    use crate::da::{Handle, NullifierScanner};
    use crate::resource::id::IDSeed;

    /// In-memory DA backend recording published payloads.
    #[derive(Clone, Default)]
    struct MockDa {
        published: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    #[derive(Clone, Debug)]
    struct MockHandle(usize);

    impl Handle for MockHandle {}

    struct MockScanner;

    impl NullifierScanner for MockScanner {
        type Error = Infallible;
        type Block = ();

        async fn next_block(&mut self) -> Result<(), Infallible> {
            std::future::pending().await
        }
    }

    impl NullifierDa for MockDa {
        type Handle = MockHandle;
        type Error = Infallible;
        type Scanner = MockScanner;

        async fn publish(&self, data: &[u8]) -> Result<MockHandle, Infallible> {
            let mut published = self.published.lock().unwrap();
            published.push(data.to_vec());
            Ok(MockHandle(published.len() - 1))
        }

        fn scanner(&self, _from_height: u32) -> MockScanner {
            MockScanner
        }
    }

    /// A distinct, validly-signed sigil per `i`.
    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    fn publisher(max_bundle_size: usize) -> Publisher<MockDa> {
        Publisher::new(
            MockDa::default(),
            PublisherConfig {
                max_bundle_size,
                window_blocks: 2,
                trusted_validator: None,
            },
        )
    }

    #[test]
    fn submit_rejects_queue_duplicates() {
        let mut publisher = publisher(8);
        assert_eq!(publisher.submit(sigil(1)), Ok(()));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::AlreadyQueued));
        assert_eq!(publisher.pending(), 1);
    }

    #[test]
    fn submit_rejects_nullifiers_spent_in_window() {
        let mut publisher = publisher(8);
        publisher.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Spent));

        // Empty blocks do not advance the window (it counts
        // nullifier-bearing blocks): still spent.
        publisher.ingest_block(2, Vec::<Vec<u8>>::new());
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Spent));

        // After two nullifier-bearing blocks (B = 2) it is submittable again.
        publisher.ingest_block(3, [encode_bundle(&[sigil(2)])]);
        publisher.ingest_block(4, [encode_bundle(&[sigil(3)])]);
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
                .map(|bundle| decode_bundle(bundle).unwrap().len())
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
        assert!(outcome.root.inclusion.is_none());
        assert!(outcome.root.non_inclusion.is_some());
        assert!(outcome.root.smt_history.is_some());

        // All five are now spent in the window.
        assert_eq!(publisher.submit(sigil(3)), Err(SubmitError::Spent));
    }

    #[test]
    fn ingest_prunes_queued_sigils_published_elsewhere() {
        let mut publisher = publisher(8);
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();

        // Another publisher lands sigil 1 on the DA layer first.
        publisher.ingest_block(1, [encode_bundle(&[sigil(1)])]);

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
        use crate::ledger::accumulator::NonInclusionAccumulator;
        use crate::ledger::smt::{SmtAccumulator, key_of};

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
                        trusted_validator: None,
                    },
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

            // The scanned publications landed in the window SMT (the pruned
            // publisher keeps no MMR): each nullifier's non-inclusion proof
            // must fail against the SMT root.
            let validator = publisher.validator().lock().unwrap();
            let (state, root) = (validator.state(), validator.root());
            assert!(root.inclusion.is_none(), "a pruned publisher has no MMR");
            let non_inclusion_root = root.non_inclusion.expect("window SMT root");
            for sigil in &sigils {
                let key = key_of(&sigil.nullifier());
                let proof = state.smt.get_non_inclusion_proof(&key);
                assert!(
                    !SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                    "spent nullifier must not have a valid non-inclusion proof"
                );
            }

            // A nullifier we never published still proves non-inclusion
            // against the same on-chain-derived root.
            let unseen = sigil(base + 999).nullifier();
            let key = key_of(&unseen);
            let proof = state.smt.get_non_inclusion_proof(&key);
            assert!(
                SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                "unseen nullifier must prove non-inclusion"
            );
        }
    }
}
