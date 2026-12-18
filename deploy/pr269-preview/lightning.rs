//! Long-running PR preview using the Lightning integration suite's simulated node.
use crate::simulated_lnd::Lnd;
use async_trait::async_trait;
use axum::{Router, response::Html, routing::get};
use bitcoin::hashes::{Hash, sha256};
use glass_cli::lightning::{AddressTerms, Addresses, Payouts, Policy};
use glass_core::{claim::withdrawal::L1Network, hash::Digest, lightning::parse_lightning_invoice};
use glass_morps::network::NetworkProver;
use glass_node::lnurl::AddressInvoice;
use glass_wallet::Network;
use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// How long past its expiry an issued invoice stays payable by the simulated
/// node: the service refuses an invoice once it expires, so this only covers
/// a payment already on its way.
const PAYABLE_PAST_EXPIRY: u64 = 3600;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The preview's payees: the invoices it has issued and can still be asked
/// to pay. Their preimages are kept in `file` (one `preimage expiry` line
/// each) so that an unexpired invoice is still payable after a restart, and
/// are forgotten once they can no longer be paid, so the public preview's
/// memory and file stay bounded by what it issued in the last day.
pub(crate) struct PreviewPay {
    lnd: Arc<Lnd>,
    file: PathBuf,
    /// Each issued preimage with the time the node forgets it.
    pub(crate) issued: StdMutex<Vec<(Digest, u64)>>,
}

impl PreviewPay {
    /// The invoices recorded in `dir` that are still payable, known to `lnd`.
    ///
    /// Only a missing file is a fresh store. One that cannot be read, or
    /// holds a line that is not a record, is an error: opened as if empty,
    /// the next issue would write the file over, and invoices already handed
    /// out would still be quoted but no longer paid.
    pub(crate) fn open(lnd: Arc<Lnd>, dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let file = dir.join("preview-invoices");
        let unreadable = |why: String| format!("{}: {why}", file.display());
        let recorded = match std::fs::read_to_string(&file) {
            Ok(recorded) => recorded,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(unreadable(e.to_string())),
        };
        let now = now();
        let mut issued = Vec::new();
        for (i, line) in recorded.lines().enumerate() {
            let record = line.split_once(' ').and_then(|(preimage, until)| {
                let preimage: Digest = hex::decode(preimage).ok()?.try_into().ok()?;
                Some((preimage, until.parse::<u64>().ok()?))
            });
            let record =
                record.ok_or_else(|| unreadable(format!("line {} is not a record", i + 1)))?;
            if record.1 > now {
                issued.push(record);
            }
        }
        for (preimage, _) in &issued {
            lnd.knows(*preimage);
        }
        Ok(Self {
            lnd,
            file,
            issued: StdMutex::new(issued),
        })
    }

    /// A new invoice, recorded before it is handed out. If the record cannot
    /// be written, nothing is issued and what was issued before stands, in
    /// memory and in the file: the next issue starts from the same list.
    pub(crate) fn issue(&self, amount_msat: Option<u64>, expiry: u64) -> Result<String, String> {
        let preimage = rand::random();
        let now = now();
        let mut issued = self.issued.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept: Vec<(Digest, u64)> = issued
            .iter()
            .filter(|(_, until)| *until > now)
            .copied()
            .collect();
        kept.push((preimage, now + expiry + PAYABLE_PAST_EXPIRY));
        // Replaced whole, by rename: a stop mid-write leaves the old list.
        let lines: String = kept
            .iter()
            .map(|(preimage, until)| format!("{} {until}\n", hex::encode(preimage)))
            .collect();
        let staged = self.file.with_extension("new");
        // Synced, file then directory entry, before the invoice is handed
        // out: a host crash must not lose the preimage of one a tester holds.
        let record = || {
            use std::io::Write;
            let mut file = std::fs::File::create(&staged)?;
            file.write_all(lines.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&staged, &self.file)?;
            match self.file.parent() {
                Some(dir) => std::fs::File::open(dir)?.sync_all(),
                None => Ok(()),
            }
        };
        record().map_err(|e: std::io::Error| format!("Could not record the test invoice: {e}"))?;
        for (old, until) in issued.iter() {
            if *until <= now {
                let hash = sha256::Hash::hash(old).to_byte_array();
                self.lnd.preimages.lock().unwrap().remove(&hash);
            }
        }
        *issued = kept;
        self.lnd.knows(preimage);
        drop(issued);
        Ok(invoice(preimage, now, expiry, amount_msat))
    }
}

/// The public fixture signing key identifies the simulated Signet payee.
fn invoice(preimage: Digest, timestamp: u64, expiry: u64, amount_msat: Option<u64>) -> String {
    use std::time::Duration;
    let mut builder = InvoiceBuilder::new(Currency::Signet)
        .description("Glass Coins withdrawal fixture".into())
        .payment_hash(sha256::Hash::hash(&preimage))
        .payment_secret(PaymentSecret([8; 32]))
        .duration_since_epoch(Duration::from_secs(timestamp))
        .expiry_time(Duration::from_secs(expiry))
        .min_final_cltv_expiry_delta(18);
    if let Some(amount) = amount_msat {
        builder = builder.amount_milli_satoshis(amount);
    }
    let key = secp256k1::SecretKey::from_slice(&[9; 32]).unwrap();
    builder
        .build_signed(|msg| secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &key))
        .unwrap()
        .to_string()
}

pub(crate) const METADATA: &str = r#"[["text/identifier","bob@pay.test"]]"#;

#[async_trait]
impl Addresses for PreviewPay {
    async fn terms(&self, address: &str) -> Result<AddressTerms, String> {
        if !address.eq_ignore_ascii_case("bob@pay.test") {
            return Err(format!("Could not reach {address}"));
        }
        Ok(AddressTerms {
            address: address.to_ascii_lowercase(),
            min_msat: 1000,
            max_msat: 1_000_000_000,
            metadata: METADATA.into(),
        })
    }
    async fn invoice(
        &self,
        address: &str,
        sats: u64,
        _: L1Network,
        _: u64,
    ) -> Result<AddressInvoice, String> {
        let terms = self.terms(address).await?;
        Ok(AddressInvoice {
            invoice: self.issue(Some(sats * 1000), 600)?,
            metadata: terms.metadata,
        })
    }
}

pub(crate) async fn app(
    network: Network,
    prover: NetworkProver,
    dir: &Path,
) -> (Router, Arc<Payouts>, Arc<Lnd>) {
    let payee = parse_lightning_invoice(&invoice([1; 32], now(), 3600, None), None, 0)
        .unwrap()
        .payee;
    // Lnd's route table is in sats; its Payments implementation returns msat.
    let lnd = Arc::new(Lnd {
        node: "local-demo".into(),
        routes: StdMutex::new(HashMap::from([(payee, Some(3))])),
        ..Default::default()
    });
    let pay = Arc::new(PreviewPay::open(lnd.clone(), dir).unwrap());
    let payouts = Arc::new(
        Payouts::open_in(
            network,
            prover,
            dir,
            lnd.clone(),
            pay.clone(),
            Policy {
                min_sats: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    );
    let examples = get(move || {
        let pay = pay.clone();
        async move {
            let unavailable = |e| (axum::http::StatusCode::SERVICE_UNAVAILABLE, e);
            Ok::<_, (axum::http::StatusCode, String)>(Html(format!(
                include_str!("lightning-examples.html"),
                pay.issue(Some(21_000), 86400).map_err(unavailable)?,
                pay.issue(None, 86400).map_err(unavailable)?
            )))
        }
    });
    (
        glass_cli::lightning::router(payouts.clone()).route("/examples", examples),
        payouts,
        lnd,
    )
}
