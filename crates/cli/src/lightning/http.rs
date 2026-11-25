//! The service's process and HTTP routes.

use super::*;

pub async fn run(args: LightningArgs) -> anyhow::Result<()> {
    let file = Config::load(args.config.as_deref())?;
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
    match payouts.hold() {
        None => "OK".into_response(),
        Some(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("payouts and refunds are held: {reason}"),
        )
            .into_response(),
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
