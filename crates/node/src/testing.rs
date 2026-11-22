//! Shared test fixtures for downstream crates' tests.

/// Serve `router` on an ephemeral local port and return its base URL. Spawns a
/// background task for the lifetime of the test process.
pub async fn spawn_router(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// A courier router for `store` on an ephemeral local port, not yet serving:
/// the bound listener, the router (which verifies signatures against the
/// URL the listener will be reached at, so wrap it in layers here), and
/// that URL. Serve it with [`axum::serve`].
pub async fn courier_router(
    store: std::sync::Arc<crate::courier::CourierStore>,
) -> (tokio::net::TcpListener, axum::Router, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let public = glass_core::courier::PublicUrl::parse(&url).unwrap();
    (
        listener,
        crate::courier::router(store, public, "rscsv"),
        url,
    )
}

/// Serve a courier over `store` on an ephemeral local port and return its
/// base URL.
pub async fn spawn_courier(store: std::sync::Arc<crate::courier::CourierStore>) -> String {
    let (listener, router, url) = courier_router(store).await;
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

/// Like [`spawn_courier`], serving the courier router as `wrap` changes it:
/// with a layer that fails or records requests, say.
pub async fn spawn_courier_with(
    store: std::sync::Arc<crate::courier::CourierStore>,
    wrap: impl FnOnce(axum::Router) -> axum::Router,
) -> String {
    let (listener, router, url) = courier_router(store).await;
    let router = wrap(router);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}
