use super::*;
use crate::preview_service::{PreviewPay, app};
use axum::Router;

#[tokio::test]
async fn preview_quotes_three_sats() {
    let dir = std::env::temp_dir().join(format!("glass-preview-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let nodes = Nodes::spawn(&dir).await;
    let (app, _service, _) = app(nodes.network.clone(), PROVER, &dir.join("ln")).await;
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
    let dir = std::env::temp_dir().join(format!("glass-preview-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let nodes = Nodes::spawn(&dir).await;
    let (app, service, lnd) = self::app(nodes.network.clone(), PROVER, &dir.join("ln")).await;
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
    let (_app, _service, lnd) = self::app(nodes.network.clone(), PROVER, &reopened).await;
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
    let dir = std::env::temp_dir().join(format!("glass-preview-{}", rand::random::<u64>()));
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
    let dir = std::env::temp_dir().join(format!("glass-preview-{}", rand::random::<u64>()));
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
    let dir = std::env::temp_dir().join(format!("glass-preview-{}", rand::random::<u64>()));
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
