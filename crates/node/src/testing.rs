//! Shared test fixtures for downstream crates' tests.

/// Serve `router` on an ephemeral local port and return its base URL. Spawns a
/// background task for the lifetime of the test process.
pub async fn spawn_router(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}
