//! The service's process and HTTP routes.

use super::*;

pub async fn run(args: LightningArgs) -> anyhow::Result<()> {
    let file = Config::load(args.config.as_deref())?;
    anyhow::ensure!(
        !(args.skip_lnd_history && file.lightning.provider.is_some()),
        "mainnet payouts require complete LND history"
    );
    let network = args.network.network(&file)?;
    let payouts = Arc::new(Payouts::open(network, &file).await?);
    if args.skip_lnd_history {
        payouts.skip_lnd_history().await?;
    }
    let receiving = payouts.clone();
    tokio::spawn(async move {
        let mut poll = tokio::time::interval(POLL);
        loop {
            poll.tick().await;
            receiving.receive().await;
        }
    });
    // Refunds are made on a loop of their own: the LND lookups before them
    // can be slow, and the mailboxes are pulled meanwhile.
    let returning = payouts.clone();
    tokio::spawn(async move {
        let mut poll = tokio::time::interval(POLL);
        loop {
            poll.tick().await;
            returning.make_refunds().await;
        }
    });
    // And carried on (published, delivered) on another, which asks LND
    // nothing: a refund already signed does not wait for those lookups.
    let carrying = payouts.clone();
    tokio::spawn(async move {
        let mut poll = tokio::time::interval(POLL);
        loop {
            poll.tick().await;
            carrying.carry_refunds().await;
        }
    });
    let paying = payouts.clone();
    tokio::spawn(async move {
        let mut poll = tokio::time::interval(POLL);
        loop {
            poll.tick().await;
            paying.reconcile().await;
            paying.pay_out();
        }
    });
    let addr = file.lightning.addr.as_deref().unwrap_or(LIGHTNING_ADDR);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding the Lightning payout service to {addr}"))?;
    println!("payout service listening on http://{addr}");
    serve(listener, payouts).await?;
    Ok(())
}

/// Serve [`router`] on `listener` until the process exits.
pub async fn serve(listener: TcpListener, payouts: Arc<Payouts>) -> std::io::Result<()> {
    glass_node::rpc::serve(listener, router(payouts)).await
}

pub fn router(payouts: Arc<Payouts>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(
            "/status",
            get(|State(s): State<Arc<Payouts>>| async move { (NO_STORE, Json(s.status())) }),
        )
        .route("/address/{address}", get(address))
        .route("/fee-quote", axum::routing::post(fee_quote))
        .route("/payouts/{id}", get(payout))
        .layer(glass_node::rpc::timeout())
        .layer(glass_node::rpc::cors())
        .with_state(payouts)
}

async fn health(State(payouts): State<Arc<Payouts>>) -> Response {
    if !payouts.healthy() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "the payout log could not be written",
        )
            .into_response();
    }
    match payouts.discovery_hold() {
        None => "OK".into_response(),
        Some(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("payouts and refunds are held: {reason}"),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct QuoteRequest {
    to: String,
    sats: u64,
}

/// The routing fee cap a payment of `sats` to `to` (an invoice, or a
/// Lightning address, whose invoice for the amount is fetched) is sent
/// under: the cheapest of the node's read-only graph estimates to the payee
/// and to each route hint's entry, plus that hint's fees
/// ([`quote::route_fee_cap`]); no payment or probe is sent. Refused outside
/// the payout limits, for an amount other than a fixed invoice's, for a cap
/// over the service's fee limit, or when no candidate has a route.
async fn fee_quote(State(s): State<Arc<Payouts>>, Json(q): Json<QuoteRequest>) -> Response {
    let Ok(_permit) = s.lookups.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Try again shortly").into_response();
    };
    let quote = async {
        if let Some(p) = &s.provider {
            p.check(s.policy.window, s.now())?;
            anyhow::ensure!(s.hold().is_none(), "provider is paused");
        }
        let net = s.payments.network();
        let now = s.now();
        anyhow::ensure!(
            q.sats > 0
                && q.sats
                    <= s.policy
                        .max_sats
                        .saturating_add(s.payments.fee_limit_sats()),
            "Amount outside payout limits"
        );
        let address = lnurl::parse_address(&q.to).is_some();
        let target = s
            .provider
            .as_ref()
            .and_then(|p| p.rehearsal_target.as_ref());
        anyhow::ensure!(
            !address || target.is_none(),
            "rehearsal requires a pinned invoice"
        );
        let mut probe = q.sats.min(s.policy.max_sats);
        let mut limits = s.policy.min_sats..=s.policy.max_sats;
        let invoice = if address {
            let terms = s.addresses.terms(&q.to).await.map_err(anyhow::Error::msg)?;
            limits = (*limits.start()).max(terms.min_msat.div_ceil(1000))
                ..=(*limits.end()).min(terms.max_msat / 1000);
            anyhow::ensure!(!limits.is_empty(), "Address has no supported payout amount");
            probe = probe.clamp(*limits.start(), *limits.end());
            s.addresses
                .invoice(&q.to, probe, net, now)
                .await
                .map_err(anyhow::Error::msg)?
                .invoice
        } else {
            q.to
        };
        let info = parse_lightning_invoice(&invoice, Some(net), now)?;
        anyhow::ensure!(
            target.is_none_or(|t| *t == hex::encode(info.payment_hash)),
            "wrong rehearsal invoice"
        );
        let fixed = !address && info.amount_msat.is_some();
        if fixed {
            info.check_amount(Value(q.sats))?;
        }
        let payments = &*s.payments;
        let cap = quote::route_fee_cap(
            &info,
            probe,
            payments.node_id(),
            |dest, amount| async move { payments.estimate_fee_msat(&dest, amount).await },
        )
        .await?;
        anyhow::ensure!(
            cap <= s.payments.fee_limit_sats(),
            "Estimated routing fee exceeds the service limit"
        );
        let recipient = if fixed {
            q.sats
        } else {
            q.sats.saturating_sub(cap)
        };
        anyhow::ensure!(
            limits.contains(&recipient),
            "Recipient amount outside payout limits after routing fee"
        );
        if let Some(p) = &s.provider {
            anyhow::ensure!(
                s.book.lock().unwrap().reserved() + u128::from(recipient) + u128::from(cap)
                    <= u128::from(p.budget_sats),
                "lifetime budget reserved"
            );
        }
        Ok::<_, anyhow::Error>(serde_json::json!({"fee_cap_sats":cap}))
    }
    .await;
    match quote {
        Ok(answer) => (NO_STORE, Json(answer)).into_response(),
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
}

async fn address(
    State(payouts): State<Arc<Payouts>>,
    RoutePath(address): RoutePath<String>,
) -> Response {
    match payouts.address_terms(&address).await {
        Ok(terms) => Json(terms).into_response(),
        Err(Refused::Terms(reason)) => (StatusCode::UNPROCESSABLE_ENTITY, reason).into_response(),
        Err(Refused::Busy) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the Lightning payout service is busy; try again in a moment",
        )
            .into_response(),
    }
}

/// What a payout or the service stands at changes from one answer to the
/// next, an unknown payout's 404 included (its coin may arrive a moment
/// later): no cache keeps one, so a wallet's next look is the service's.
const NO_STORE: [(axum::http::HeaderName, &str); 1] =
    [(axum::http::header::CACHE_CONTROL, "no-store")];

async fn payout(State(payouts): State<Arc<Payouts>>, RoutePath(id): RoutePath<String>) -> Response {
    match payouts.payout(&id) {
        Some(status) => (NO_STORE, Json(status)).into_response(),
        None => (StatusCode::NOT_FOUND, NO_STORE, "no such payout").into_response(),
    }
}
