//! The publisher node: accepts tachygrams from clients, bundles them, and
//! writes the bundles to the DA layer.
//!
//! In the first (permissioned) iteration of the protocol the publisher and
//! validator are the same party, so the publisher owns a
//! [`Validator<FullState>`] view of the ledger: submissions are pre-checked
//! against the current uniqueness window and the operator drives a single DA
//! scan loop for both roles via [`Publisher::ingest_block`].
//!
//! The flow is queue → bundle → publish:
//!
//! - [`Publisher::submit`] verifies the tachygram signature, rejects
//!   nullifiers already spent within the window or already queued, and
//!   enqueues the rest.
//! - [`Publisher::flush`] serialises the queue into bundles of at most
//!   [`PublisherConfig::max_bundle_size`] wire-encoded tachygrams — the
//!   format [`Validator`] ingestion parses — and publishes each bundle via
//!   the [`NullifierDa`] backend. Published tachygrams are drained from the
//!   queue per bundle, so a mid-flush error keeps the unpublished remainder
//!   queued.
//! - [`Publisher::ingest_block`] feeds a scanned DA block to the internal
//!   validator and prunes queued tachygrams whose nullifier has meanwhile
//!   been spent on-chain (e.g. by our own previous flush landing).
//!
//! Preconfirmations and fee-proof aggregation are future work.

use crate::claim::tachygram::Tachygram;
use crate::da::NullifierDa;
use crate::validator::{BlockOutcome, FullState, LedgerState, Mode, Validator, ValidatorConfig};

#[derive(Debug, Clone, Copy)]
pub struct PublisherConfig {
    /// Maximum number of tachygrams per DA publication.
    pub max_bundle_size: usize,
    /// Uniqueness window `B` of the internal validator view.
    pub window_blocks: u32,
}

/// Why a submission was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// The nullifier is invalid (the all-zero nullifier is reserved).
    InvalidNullifier,
    /// The tachygram's signature is invalid.
    InvalidSignature,
    /// The nullifier was already spent within the uniqueness window.
    Spent,
    /// The nullifier is already waiting in the queue.
    AlreadyQueued,
}

/// A publisher backed by the DA layer `D`.
pub struct Publisher<D: NullifierDa> {
    config: PublisherConfig,
    da: D,
    /// Tachygrams accepted but not yet published, in submission order.
    queue: Vec<Tachygram>,
    /// The publisher's own view of the ledger (publisher = validator in the
    /// permissioned iteration).
    validator: Validator<FullState>,
}

impl<D: NullifierDa> Publisher<D> {
    pub fn new(da: D, config: PublisherConfig) -> Self {
        assert!(
            config.max_bundle_size > 0,
            "bundles must hold at least one tachygram"
        );
        Self {
            config,
            da,
            queue: Vec::new(),
            validator: Validator::new(ValidatorConfig {
                mode: Mode::Full,
                window_blocks: config.window_blocks,
            }),
        }
    }

    pub fn config(&self) -> &PublisherConfig {
        &self.config
    }

    /// The internal ledger view, e.g. for serving proofs.
    pub fn validator(&self) -> &Validator<FullState> {
        &self.validator
    }

    /// Number of tachygrams waiting to be published.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Accept a client's tachygram into the publication queue.
    pub fn submit(&mut self, tachygram: Tachygram) -> Result<(), SubmitError> {
        if !tachygram.verify(&tachygram.sig) {
            return Err(SubmitError::InvalidSignature);
        }
        let nullifier = tachygram.nullifier();
        if nullifier == [0u8; 32] {
            return Err(SubmitError::InvalidNullifier);
        }
        if self.validator.state().is_spent(&nullifier) {
            return Err(SubmitError::Spent);
        }
        if self.queue.iter().any(|t| t.nullifier() == nullifier) {
            return Err(SubmitError::AlreadyQueued);
        }
        self.queue.push(tachygram);
        Ok(())
    }

    /// Publish the queued tachygrams as bundles, returning one DA handle per
    /// bundle.
    ///
    /// Bundles are drained from the queue as they are published, so on error
    /// the queue still holds exactly the unpublished tachygrams.
    pub async fn flush(&mut self) -> Result<Vec<D::Handle>, D::Error> {
        let mut handles = Vec::new();
        while !self.queue.is_empty() {
            let take = self.queue.len().min(self.config.max_bundle_size);
            let bundle: Vec<u8> = self.queue[..take]
                .iter()
                .flat_map(|tachygram| tachygram.to_wire())
                .collect();
            handles.push(self.da.publish(&bundle).await?);
            self.queue.drain(..take);
        }
        Ok(handles)
    }

    /// Feed a scanned DA block to the internal validator and prune queued
    /// tachygrams whose nullifier is now spent on-chain.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        let outcome = self.validator.ingest_block(height, payloads);
        let validator = &self.validator;
        self.queue
            .retain(|tachygram| !validator.state().is_spent(&tachygram.nullifier()));
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::claim::tachygram::{AccountStateCommitment, TACHYGRAM_WIRE_LEN};
    use crate::da::{Handle, NullifierScanner};
    use crate::resource::id::{IDSeed, PrivateKey};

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

    fn tachygram(i: u128) -> Tachygram {
        let (tachygram, _) =
            PrivateKey(i).sign_account_state(IDSeed(i), &AccountStateCommitment(i));
        tachygram
    }

    fn publisher(max_bundle_size: usize) -> Publisher<MockDa> {
        Publisher::new(
            MockDa::default(),
            PublisherConfig {
                max_bundle_size,
                window_blocks: 2,
            },
        )
    }

    #[test]
    fn submit_rejects_queue_duplicates() {
        let mut publisher = publisher(8);
        assert_eq!(publisher.submit(tachygram(1)), Ok(()));
        assert_eq!(
            publisher.submit(tachygram(1)),
            Err(SubmitError::AlreadyQueued)
        );
        assert_eq!(publisher.pending(), 1);
    }

    #[test]
    fn submit_rejects_nullifiers_spent_in_window() {
        let mut publisher = publisher(8);
        publisher.ingest_block(1, [tachygram(1).to_wire()]);
        assert_eq!(publisher.submit(tachygram(1)), Err(SubmitError::Spent));

        // Outside the window (B = 2) the nullifier is submittable again.
        publisher.ingest_block(2, Vec::<Vec<u8>>::new());
        publisher.ingest_block(3, Vec::<Vec<u8>>::new());
        assert_eq!(publisher.submit(tachygram(1)), Ok(()));
    }

    #[test]
    fn submit_rejects_the_zero_nullifier() {
        let mut publisher = publisher(8);
        // PrivateKey(0) derives the zero pubkey → all-zero nullifier.
        assert_eq!(
            publisher.submit(tachygram(0)),
            Err(SubmitError::InvalidNullifier)
        );
    }

    #[tokio::test]
    async fn flush_chunks_bundles_and_drains_queue() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(tachygram(i)).unwrap();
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
            published.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![
                2 * TACHYGRAM_WIRE_LEN,
                2 * TACHYGRAM_WIRE_LEN,
                TACHYGRAM_WIRE_LEN
            ]
        );

        // Flushing an empty queue publishes nothing.
        assert!(publisher.flush().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn published_bundles_round_trip_through_the_validator() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(tachygram(i)).unwrap();
        }
        publisher.flush().await.unwrap();

        // Feed our own publications back, as the DA scanner would.
        let payloads = publisher.da.published.lock().unwrap().clone();
        let outcome = publisher.ingest_block(1, payloads);
        assert_eq!((outcome.accepted, outcome.rejected), (5, 0));
        assert!(outcome.root.inclusion.is_some());
        assert!(outcome.root.non_inclusion.is_some());

        // All five are now spent in the window.
        assert_eq!(publisher.submit(tachygram(3)), Err(SubmitError::Spent));
    }

    #[test]
    fn ingest_prunes_queued_tachygrams_published_elsewhere() {
        let mut publisher = publisher(8);
        publisher.submit(tachygram(1)).unwrap();
        publisher.submit(tachygram(2)).unwrap();

        // Another publisher lands tachygram 1 on the DA layer first.
        publisher.ingest_block(1, [tachygram(1).to_wire()]);

        assert_eq!(publisher.pending(), 1);
        assert_eq!(
            publisher.queue[0].nullifier(),
            tachygram(2).nullifier(),
            "only the unpublished tachygram remains queued"
        );
    }
}
