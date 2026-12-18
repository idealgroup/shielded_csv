//! Loopback-only fixture generator for the launch spike. The measured requests
//! still go from k6 to their normal service endpoints.
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{Path as Row, State},
    http::StatusCode,
    routing::{get, post},
};
use glass_core::{
    claim::sigil::{Nullifier, Receipt, ReceiptKey},
    courier::{PublicUrl, authorization, mailbox_message, sign},
    ledger::{LedgerRef, StateRoot},
    testing::sigil_anchored,
    transaction::{Transaction, TxProof},
};
use glass_wallet::vrpc::VrpcClient;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{fixture_mailbox, signed_lists};

struct Fixtures {
    vrpc: VrpcClient,
    publisher: ReceiptKey,
    courier: PublicUrl,
    seed: u64,
    mailboxes: u64,
    proofs: Vec<(u64, String)>,
    lists: Mutex<Option<(u64, Vec<String>)>>,
    tip: Mutex<Option<(Instant, LedgerRef)>>,
}

#[derive(Deserialize)]
struct SignedRows {
    proofs: Vec<(u64, String, String, String)>,
}

pub(super) async fn serve(
    port: u16,
    vrpc: VrpcClient,
    publisher: ReceiptKey,
    courier: PublicUrl,
    seed: u64,
    mailboxes: u64,
    out: &Path,
) -> anyhow::Result<()> {
    anyhow::ensure!(mailboxes > 0, "at least one fixture mailbox required");
    let signed: SignedRows =
        serde_json::from_reader(std::fs::File::open(out.join("signed.json"))?)?;
    let fixtures = Fixtures {
        vrpc,
        publisher,
        courier,
        seed,
        mailboxes,
        proofs: signed
            .proofs
            .into_iter()
            .map(|(n, id, _, _)| (n, id))
            .collect(),
        lists: Mutex::new(None),
        tip: Mutex::new(None),
    };
    let routes = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/lists/{i}", get(list))
        .route("/proof/{row}", get(proof))
        .route("/tx/{row}", get(transaction))
        .route("/receipt/{row}", post(verify_receipt))
        .with_state(Arc::new(fixtures));
    axum::serve(
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?,
        routes,
    )
    .await?;
    Ok(())
}

fn now() -> Result<u64, StatusCode> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// One list body, `i` modulo the number of bodies, so each poller holds only
/// its own. The bodies are re-signed when older than a minute; a poller keeps
/// its body for two, inside the courier's five-minute clock window.
async fn list(
    State(s): State<Arc<Fixtures>>,
    Row(i): Row<u64>,
) -> Result<Json<String>, StatusCode> {
    let t = now()?;
    let mut cached = s.lists.lock().await;
    if cached
        .as_ref()
        .is_none_or(|(signed_at, _)| t.abs_diff(*signed_at) >= 60)
    {
        *cached = Some((t, signed_lists(&s.courier, s.seed, s.mailboxes, t)));
    }
    let (_, rows) = cached.as_ref().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let count = u64::try_from(rows.len()).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let at = usize::try_from(i % count).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(rows[at].clone()))
}

async fn proof(
    State(s): State<Arc<Fixtures>>,
    Row(row): Row<usize>,
) -> Result<Json<[String; 2]>, StatusCode> {
    let (n, id) = s.proofs.get(row).ok_or(StatusCode::NOT_FOUND)?;
    let (key, opening) = fixture_mailbox(s.seed, *n);
    let route = format!(
        "{}/{}/{id}",
        s.courier.prefix,
        hex::encode(opening.mailbox().0)
    );
    let t = now()?;
    Ok(Json(["GET", "DELETE"].map(|method| {
        authorization(
            &opening.to_bytes(),
            t,
            &sign(&key, &mailbox_message(&s.courier.origin, method, &route, t)),
        )
    })))
}

impl Fixtures {
    async fn current_anchor(&self) -> Result<LedgerRef, StatusCode> {
        let mut cached = self.tip.lock().await;
        if let Some((when, anchor)) = *cached
            && when.elapsed() < Duration::from_secs(1)
        {
            return Ok(anchor);
        }
        // Use an interior key. The all-zero and all-ones keys bound the window.
        let unused = Nullifier(glass_core::hash::hash(
            glass_core::hash::Untagged,
            &[b"load spike anchor probe"],
        ));
        let response = self
            .vrpc
            .non_inclusion(&unused)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
            .response;
        let anchor = response.proof.block.ledger();
        if !response.verify(&unused) || StateRoot::of(&anchor) != response.root {
            return Err(StatusCode::BAD_GATEWAY);
        }
        *cached = Some((Instant::now(), anchor));
        Ok(anchor)
    }
}

#[derive(Serialize)]
struct TxFixture {
    transaction: String,
    anchor: LedgerRef,
}

fn row_sigil(seed: u64, n: u64, anchor: LedgerRef) -> glass_core::claim::sigil::Sigil {
    sigil_anchored(u128::from(seed) << 64 | u128::from(n), anchor)
}

async fn transaction(
    State(s): State<Arc<Fixtures>>,
    Row(n): Row<u64>,
) -> Result<Json<TxFixture>, StatusCode> {
    let anchor = s.current_anchor().await?;
    let sigil = row_sigil(s.seed, n, anchor);
    Ok(Json(TxFixture {
        transaction: hex::encode(Transaction::new(sigil, TxProof).to_bytes()),
        anchor,
    }))
}

#[derive(Deserialize)]
struct ReceiptCheck {
    anchor: LedgerRef,
    receipt: String,
}

async fn verify_receipt(
    State(s): State<Arc<Fixtures>>,
    Row(n): Row<u64>,
    Json(check): Json<ReceiptCheck>,
) -> StatusCode {
    let Some(receipt) = hex::decode(check.receipt)
        .ok()
        .and_then(|bytes| Receipt::from_bytes(&bytes))
    else {
        return StatusCode::BAD_REQUEST;
    };
    let sigil = row_sigil(s.seed, n, check.anchor);
    if s.publisher.verify(&sigil, &check.anchor, &receipt) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::{
        courier::{fresh, parse_authorization, verify},
        parameters::Consensus,
    };

    fn state(vrpc: VrpcClient) -> Arc<Fixtures> {
        let courier = PublicUrl::parse("http://127.0.0.1:18400/courier").unwrap();
        Arc::new(Fixtures {
            vrpc,
            publisher: ReceiptKey::L1(glass_core::testing::test_publisher().public()),
            seed: 1,
            mailboxes: 1,
            proofs: vec![(0, "01".repeat(32))],
            lists: Mutex::new(Some((1, signed_lists(&courier, 1, 1, 1)))),
            courier,
            tip: Mutex::new(None),
        })
    }

    #[tokio::test]
    async fn expired_lists_refresh_and_proof_reads_bind_the_same_mailbox() {
        let s = state(VrpcClient::new(
            "http://127.0.0.1:18090",
            Consensus::new(100, 200),
        ));
        let courier = &s.courier;
        let id = &s.proofs[0].1;
        let Json(row) = list(State(s.clone()), Row(7)).await.unwrap();
        let body = hex::decode(&row).unwrap();
        let t = u64::from_be_bytes(body[..8].try_into().unwrap());
        assert!(fresh(t, now().unwrap()));
        let (_, opening) = fixture_mailbox(1, 0);
        assert_eq!(body[8..72], opening.to_bytes());
        let sig = glass_core::claim::sigil::Signature(
            secp256k1::schnorr::Signature::from_slice(&body[72..]).unwrap(),
        );
        assert!(verify(
            &opening.key,
            &mailbox_message(&courier.origin, "POST", "/courier/list", t),
            &sig
        ));
        let Json(headers) = proof(State(s.clone()), Row(0)).await.unwrap();
        let path = format!("/courier/{}/{id}", hex::encode(opening.mailbox().0));
        for (method, header) in ["GET", "DELETE"].into_iter().zip(headers) {
            let (subject, t, sig) = parse_authorization(&header, 64).unwrap();
            assert_eq!(subject, opening.to_bytes());
            assert!(fresh(t, now().unwrap()));
            assert!(verify(
                &opening.key,
                &mailbox_message(&courier.origin, method, &path, t),
                &sig
            ));
        }
        assert!(matches!(
            proof(State(s), Row(1)).await,
            Err(StatusCode::NOT_FOUND)
        ));
    }
    #[tokio::test]
    async fn publisher_rows_follow_the_current_vrpc_anchor() {
        use glass_core::{
            testing::{bundle, sigil},
            vrpc::{Vrpc, VrpcConfig},
        };
        let cfg = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 8,
        };
        let consensus = Consensus::new(cfg.max_anchor_age, cfg.uniqueness_window);
        let vrpc = Arc::new(Mutex::new(Vrpc::new_for_testing(cfg)));
        vrpc.lock().await.ingest_block(1, [bundle(&[sigil(1)])]);
        let url = glass_node::testing::spawn_router(glass_node::vrpc::router(
            vrpc.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let s = state(VrpcClient::new(url, consensus));
        let old = s.current_anchor().await.unwrap();
        vrpc.lock().await.ingest_block(2, [bundle(&[sigil(2)])]);
        s.tip.lock().await.as_mut().unwrap().0 -= Duration::from_secs(2);
        let row = transaction(State(s.clone()), Row(42)).await.unwrap();
        let tx = Transaction::from_bytes(&hex::decode(row.0.transaction).unwrap()).unwrap();
        let tip = vrpc.lock().await.ledger().lock().unwrap().tip();
        assert!(tip.n > old.n);
        assert_eq!(tx.sigil.anchor, tip.n);
        assert!(tx.sigil.verify(&StateRoot::of(&tip)));
        assert!(!tx.sigil.verify(&StateRoot::of(&old)));
        let receipt = Receipt::L1(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let check = || {
            Json(ReceiptCheck {
                anchor: tip,
                receipt: hex::encode(receipt.to_bytes()),
            })
        };
        assert_eq!(
            verify_receipt(State(s.clone()), Row(42), check()).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            verify_receipt(State(s), Row(43), check()).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
