//! Simulated LND shared by the gift preview and Lightning integration tests.
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use bitcoin::hashes::{Hash, sha256};
use glass_cli::lightning::Payments;
use glass_core::claim::withdrawal::L1Network;
use glass_core::hash::Digest;
use glass_node::lightning::{Listed, Listing, Payment, base64_std};

/// LND, as far as the service sees it: each hash's outcome is `script`'s
/// next answer to a send, or `Succeeded` with the preimage it knows.
#[derive(Default)]
pub(crate) struct Lnd {
    /// Its node identity.
    pub(crate) node: String,
    pub(crate) network: Option<L1Network>,
    /// Fee limits sends and lookups were made under.
    pub(crate) fee_limits: StdMutex<Vec<u64>>,
    pub(crate) preimages: StdMutex<HashMap<Digest, Digest>>,
    /// Answers to sends, in order; empty: success.
    pub(crate) script: StdMutex<Vec<Payment>>,
    pub(crate) outcomes: StdMutex<HashMap<Digest, Payment>>,
    /// The amount each hash was last sent at: LND keeps one payment per
    /// hash, which a new send replaces once the last one failed.
    pub(crate) amounts: StdMutex<HashMap<Digest, u64>>,
    /// Sends never reach LND (a stop between logging an attempt and
    /// sending it): an error, and nothing recorded.
    pub(crate) unreachable: std::sync::atomic::AtomicBool,
    /// Each payment sent, in LND's payment index order: its hash, invoice
    /// and payout tag (empty: none, a payment made outside the service).
    pub(crate) payments: StdMutex<Vec<(Digest, String, Vec<u8>)>>,
    pub(crate) sends: AtomicU64,
    /// Answers to sends are lost on the way back.
    pub(crate) lose_answers: std::sync::atomic::AtomicBool,
    /// The payment listing fails.
    pub(crate) unlisted: std::sync::atomic::AtomicBool,
    /// The routing fee a route estimate answers, in sats; `None`: no route
    /// can be estimated.
    pub(crate) estimate: StdMutex<Option<u64>>,
    /// What a route estimate to each of these nodes answers instead of
    /// `estimate`, in sats; `None`: no route to it.
    pub(crate) routes: StdMutex<HashMap<[u8; 33], Option<u64>>>,
}

impl Lnd {
    pub(crate) fn knows(&self, preimage: Digest) {
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        self.preimages.lock().unwrap().insert(hash, preimage);
    }
}

#[async_trait]
impl Payments for Lnd {
    fn network(&self) -> L1Network {
        self.network.unwrap_or(L1Network::Signet)
    }
    fn fee_limit_sats(&self) -> u64 {
        10
    }
    fn node_id(&self) -> &str {
        &self.node
    }
    async fn estimate_fee_msat(&self, dest: &[u8; 33], _: u64) -> anyhow::Result<u64> {
        let routed = self.routes.lock().unwrap().get(dest).copied();
        routed
            .unwrap_or(*self.estimate.lock().unwrap())
            .map(|sats| sats * 1_000)
            .ok_or_else(|| anyhow::anyhow!("no route to estimate"))
    }
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment> {
        anyhow::ensure!(
            !self.unreachable.load(Ordering::SeqCst),
            "the connection was refused"
        );
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.amounts.lock().unwrap().insert(*hash, amount);
        self.payments
            .lock()
            .unwrap()
            .push((*hash, invoice.to_owned(), tag.to_vec()));
        self.fee_limits.lock().unwrap().push(fee);
        let mut script = self.script.lock().unwrap();
        let outcome = if script.is_empty() {
            match self.preimages.lock().unwrap().get(hash) {
                Some(preimage) => Payment::Succeeded {
                    preimage: hex::encode(preimage),
                    fee_msat: fee.min(1) * 1000,
                },
                None => Payment::Failed("Unknown test invoice".into()),
            }
        } else {
            script.remove(0)
        };
        self.outcomes.lock().unwrap().insert(*hash, outcome.clone());
        if self.lose_answers.load(Ordering::SeqCst) {
            anyhow::bail!("the connection was reset");
        }
        Ok(outcome)
    }
    /// As LND's client answers: a payment sent at another amount is not
    /// the one looked up, and an error unless it failed, when LND knows
    /// none of this one.
    async fn lookup(&self, hash: &Digest, amount: u64, fee: u64) -> anyhow::Result<Payment> {
        self.fee_limits.lock().unwrap().push(fee);
        let outcome = self.outcomes.lock().unwrap().get(hash).cloned();
        let sent_at = self.amounts.lock().unwrap().get(hash).copied();
        Ok(match outcome {
            None => Payment::Missing,
            Some(outcome) if sent_at.is_none_or(|sent| sent == amount) => outcome,
            Some(Payment::Failed(_)) => Payment::Missing,
            Some(_) => anyhow::bail!("LND returned a different payment amount"),
        })
    }
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool> {
        Ok(matches!(
            self.outcomes.lock().unwrap().get(hash),
            Some(Payment::InFlight | Payment::Succeeded { .. })
        ))
    }
    async fn last_payment_index(&self) -> anyhow::Result<u64> {
        Ok(self.payments.lock().unwrap().len() as u64)
    }
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>> {
        let held = matches!(
            self.outcomes.lock().unwrap().get(hash),
            Some(Payment::InFlight | Payment::Succeeded { .. })
        );
        Ok(self
            .payments
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(sent, _, _)| sent == hash)
            .filter(|_| held)
            .and_then(|(_, _, tag)| (!tag.is_empty()).then(|| base64_std(tag))))
    }
    async fn payments_after(&self, index: u64, _: usize) -> anyhow::Result<Listing> {
        anyhow::ensure!(
            !self.unlisted.load(Ordering::SeqCst),
            "the payment listing failed"
        );
        let outcomes = self.outcomes.lock().unwrap();
        let payments: Vec<Listed> = self
            .payments
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .skip(index as usize)
            .map(|(i, (hash, invoice, tag))| Listed {
                index: i as u64 + 1,
                hash: *hash,
                invoice: invoice.clone(),
                status: match outcomes.get(hash) {
                    Some(Payment::Succeeded { .. }) => "SUCCEEDED",
                    Some(Payment::InFlight) => "IN_FLIGHT",
                    _ => "FAILED",
                }
                .into(),
                record: (!tag.is_empty()).then(|| base64_std(tag)),
            })
            .collect();
        Ok(Listing {
            next: payments.last().map_or(index, |p| p.index),
            payments,
            done: true,
        })
    }
}
