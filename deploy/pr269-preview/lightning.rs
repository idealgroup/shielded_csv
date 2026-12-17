//! Long-running PR preview using the Lightning integration suite's simulated node.
use super::*;
use axum::{Router, response::Html, routing::get};
use std::path::Path;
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
struct PreviewPay {
    lnd: Arc<Lnd>,
    file: PathBuf,
    /// Each issued preimage with the time the node forgets it.
    issued: StdMutex<Vec<(Digest, u64)>>,
}

impl PreviewPay {
    /// The invoices recorded in `dir` that are still payable, known to `lnd`.
    ///
    /// Only a missing file is a fresh store. One that cannot be read, or
    /// holds a line that is not a record, is an error: opened as if empty,
    /// the next issue would write the file over, and invoices already handed
    /// out would still be quoted but no longer paid.
    fn open(lnd: Arc<Lnd>, dir: &Path) -> Result<Self, String> {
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
    fn issue(&self, amount_msat: Option<u64>, expiry: u64) -> Result<String, String> {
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
        Ok(shielded_csv_core::testing::lightning_invoice(
            L1Network::Signet,
            preimage,
            now,
            expiry,
            amount_msat,
        ))
    }
}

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

async fn app(network: Network, dir: &Path) -> (Router, Arc<Payouts>, Arc<Lnd>) {
    let payee = parse_lightning_invoice(&invoice([1; 32], None, 3600), None, 0)
        .unwrap()
        .payee;
    // Lnd's route table is in sats; its Payments implementation returns msat.
    let lnd = Arc::new(Lnd {
        node: "local-demo".into(),
        routes: StdMutex::new(HashMap::from([(payee, Some(3))])),
        ..Default::default()
    });
    let pay = Arc::new(PreviewPay::open(lnd.clone(), dir).unwrap());
    let prover = NetworkProver::new(&network.consensus, None).unwrap();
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
        shielded_csv_cli::lightning::router(payouts.clone()).route("/examples", examples),
        payouts,
        lnd,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs the VPS preview until stopped"]
async fn local_fee_preview() {
    let cfg: serde_json::Value = serde_json::from_str(include_str!("network.json")).unwrap();
    let mut nonce = [0; 32];
    hex::decode_to_slice(cfg["nonce"].as_str().unwrap(), &mut nonce).unwrap();
    let network = Network {
        publisher: "http://127.0.0.1:17680".into(),
        vrpc: Some("http://127.0.0.1:17681".into()),
        archive: Some("http://127.0.0.1:17682".into()),
        backup: None,
        courier: Some(cfg["courier"].as_str().unwrap().into()),
        chain: Chain::Local,
        validator: Some(
            shielded_csv_core::xmss::PublicKey::from_bytes(
                &hex::decode(cfg["validator"].as_str().unwrap()).unwrap(),
            )
            .unwrap(),
        ),
        // Validator sequencing: the validator is the publisher.
        publisher_key: None,
        validator_url: Some("http://127.0.0.1:17683".into()),
        // The preview network's identity, as its node and wallet take it
        // from the same file: the nonce is part of it.
        consensus: Consensus::new(100, 200)
            .with_sequencing(shielded_csv_core::parameters::Sequencing::Validator)
            .with_nonce(nonce),
        marker: cfg["marker"].as_str().unwrap().into(),
        unbound_for_testing: false,
        explorer: None,
        withdraw: None,
        names: None,
    };
    let (app, service, _) = app(network, Path::new("/var/lib/shielded-csv-pr269-ln")).await;
    let listen = tokio::net::TcpListener::bind("127.0.0.1:17687")
        .await
        .unwrap();
    let worker = async {
        loop {
            service.receive().await;
            pay_out(&service).await;
            service.refund().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    tokio::select! { _ = worker => {}, result = axum::serve(listen,app).into_future() => result.unwrap() }
}

#[tokio::test]
async fn preview_quotes_three_sats() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-preview-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let nodes = Nodes::spawn(&dir).await;
    let (app, _service, _) = app(nodes.network.clone(), &dir.join("ln")).await;
    let url = spawn_router(app).await;
    let client = reqwest::Client::new();
    let page = client
        .get(format!("{url}/examples"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let invoices: Vec<_> = page
        .split("<textarea readonly>")
        .skip(1)
        .map(|s| s.split_once("</textarea>").unwrap().0)
        .collect();
    assert_eq!(invoices.len(), 2);
    for to in [invoices[0], invoices[1], "bob@pay.test"] {
        let reply: serde_json::Value = client
            .post(format!("{url}/fee-quote"))
            .json(&serde_json::json!({"to":to,"sats":21}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["fee_cap_sats"], 3);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

async fn example_invoice(app: Router) -> String {
    let url = spawn_router(app).await;
    let page = reqwest::get(format!("{url}/examples"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let invoice = page.split_once("<textarea readonly>").unwrap().1;
    invoice.split_once("</textarea>").unwrap().0.to_owned()
}

#[tokio::test]
async fn an_issued_invoice_is_paid_after_a_restart() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-preview-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let nodes = Nodes::spawn(&dir).await;
    let (app, service, lnd) = self::app(nodes.network.clone(), &dir.join("ln")).await;
    let invoice = example_invoice(app).await;
    let hash = parse_lightning_invoice(&invoice, None, 0)
        .unwrap()
        .payment_hash;
    // The served router keeps the first service, and its lock on the
    // directory, alive: the restarted fixture reads a copy of its state.
    drop((service, lnd));
    let reopened = dir.join("reopened");
    std::fs::create_dir(&reopened).unwrap();
    std::fs::copy(
        dir.join("ln/preview-invoices"),
        reopened.join("preview-invoices"),
    )
    .unwrap();
    let (_app, _service, lnd) = self::app(nodes.network.clone(), &reopened).await;
    let paid = lnd.send(&invoice, &hash, 21, 3, b"").await.unwrap();
    assert!(matches!(paid, Payment::Succeeded { .. }), "{paid:?}");
    // One it never issued is still unknown to it.
    let other = sha256::Hash::hash(&[7; 32]).to_byte_array();
    let unknown = lnd.send(&invoice, &other, 21, 3, b"").await.unwrap();
    assert!(matches!(unknown, Payment::Failed(_)), "{unknown:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn expired_invoices_are_forgotten() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-preview-{}", rand::random::<u64>()));
    let lnd = Arc::new(Lnd::default());
    let pay = PreviewPay::open(lnd.clone(), &dir).unwrap();
    pay.issue(None, 600).unwrap();
    pay.issue(None, 600).unwrap();
    // Both run out; the next issue drops them from the node and the file.
    for issued in pay.issued.lock().unwrap().iter_mut() {
        issued.1 = 0;
    }
    pay.issue(None, 600).unwrap();
    assert_eq!(lnd.preimages.lock().unwrap().len(), 1);
    assert_eq!(pay.issued.lock().unwrap().len(), 1);
    let file = std::fs::read_to_string(dir.join("preview-invoices")).unwrap();
    assert_eq!(file.lines().count(), 1);
    // A recorded invoice that ran out while stopped is not loaded.
    std::fs::write(
        dir.join("preview-invoices"),
        format!("{} 1\n{file}", hex::encode([3; 32])),
    )
    .unwrap();
    let lnd = Arc::new(Lnd::default());
    let pay = PreviewPay::open(lnd.clone(), &dir).unwrap();
    assert_eq!(pay.issued.lock().unwrap().len(), 1);
    assert_eq!(lnd.preimages.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_unreadable_record_file_is_not_opened_as_empty() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-preview-{}", rand::random::<u64>()));
    let file = dir.join("preview-invoices");
    let open = || PreviewPay::open(Arc::new(Lnd::default()), &dir).map(|_| ());
    open().expect("a missing file is a fresh store");
    let good = format!("{} {}\n", hex::encode([3; 32]), u64::MAX);
    for damaged in [
        "not a record\n",
        "abcd 5\n",
        &format!("{good}{}\n", &good[..40]),
    ] {
        std::fs::write(&file, damaged).unwrap();
        let refused = open().unwrap_err();
        assert!(refused.contains("is not a record"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            damaged,
            "left as found"
        );
    }
    // Something that is there but cannot be read as a file.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(open().is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_failed_record_issues_nothing_and_the_next_issue_works() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-preview-{}", rand::random::<u64>()));
    let lnd = Arc::new(Lnd::default());
    let pay = PreviewPay::open(lnd.clone(), &dir).unwrap();
    pay.issue(None, 600).unwrap();
    let recorded = std::fs::read_to_string(dir.join("preview-invoices")).unwrap();
    // The staged file cannot be written: a directory is in its place.
    let staged = dir.join("preview-invoices.new");
    std::fs::create_dir(&staged).unwrap();
    let refused = pay.issue(None, 600).unwrap_err();
    assert!(refused.contains("Could not record"), "{refused}");
    assert_eq!(pay.issued.lock().unwrap().len(), 1);
    assert_eq!(lnd.preimages.lock().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.join("preview-invoices")).unwrap(),
        recorded
    );
    // Once writing works again, so does issuing.
    std::fs::remove_dir(&staged).unwrap();
    pay.issue(None, 600).unwrap();
    assert_eq!(pay.issued.lock().unwrap().len(), 2);
    assert_eq!(lnd.preimages.lock().unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}
