//! Server-side helpers shared by the vRPC and archive REST routers (the two
//! expose the same wire shape, so the content-type and nullifier-parsing live
//! once here).

use std::io;
use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;
use tower_http::timeout::TimeoutLayer;

/// Bincode content-type for the binary proof/root endpoints.
pub const OCTET_STREAM: (header::HeaderName, &str) =
    (header::CONTENT_TYPE, "application/octet-stream");

/// Parse a 32-byte nullifier from its 64-char hex path segment, or a `400`
/// response stating the requirement.
// The `Err` is an axum `Response` (large by nature); a boxed error would
// just move the allocation and complicate the `return response` callers.
#[allow(clippy::result_large_err)]
pub fn parse_nullifier(s: &str) -> Result<[u8; 32], Response> {
    parse_hex32(s, "nullifier")
}

#[allow(clippy::result_large_err)]
pub fn parse_root(s: &str) -> Result<[u8; 32], Response> {
    parse_hex32(s, "root")
}

#[allow(clippy::result_large_err)]
pub fn parse_address(s: &str) -> Result<[u8; 32], Response> {
    parse_hex32(s, "address")
}

#[allow(clippy::result_large_err)]
pub fn parse_hex32(s: &str, what: &str) -> Result<[u8; 32], Response> {
    hex::decode(s)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("{what} must be 64 hex chars (32 bytes)"),
            )
                .into_response()
        })
}

/// Browser wallets call the services directly from another origin, so every
/// router allows cross-origin `GET`/`POST` with any headers.
pub fn cors() -> CorsLayer {
    CorsLayer::permissive()
}

/// The longest a request may take end to end before it is answered with
/// `503`. Every router applies it, so a client that trickles its request or
/// never reads its response cannot hold a connection open indefinitely.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub fn timeout() -> TimeoutLayer {
    timeout_after(REQUEST_TIMEOUT)
}

/// [`timeout`] with a limit of its own, for a route whose work is known to
/// take longer than [`REQUEST_TIMEOUT`].
pub fn timeout_after(limit: Duration) -> TimeoutLayer {
    TimeoutLayer::with_status_code(StatusCode::SERVICE_UNAVAILABLE, limit)
}

/// The longest a connection may take to send the head of a request, an idle
/// keep-alive connection waiting for its next one included. The services of a
/// node share its file descriptors, and [`timeout`] starts only once a request
/// has arrived, so without this a thousand connections that send nothing
/// would stop every service until they close.
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve `app` on `listener` until the process exits, like `axum::serve` but
/// closing connections that are slow to send a request ([`HEADER_TIMEOUT`]).
pub async fn serve(listener: TcpListener, app: Router) -> io::Result<()> {
    serve_with(listener, app, HEADER_TIMEOUT).await
}

/// [`serve`] with the header timeout given, for a service's own tests.
pub(crate) async fn serve_with(
    listener: TcpListener,
    app: Router,
    header_timeout: Duration,
) -> io::Result<()> {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            // Out of file descriptors, say: wait for some to close.
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let service = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_timeout)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use axum::routing::get;

    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(300);

    async fn spawn() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/health", get(|| async { "OK" }));
        tokio::spawn(serve_with(listener, app, TIMEOUT));
        addr
    }

    /// Whether the server closes `stream` within a few seconds: a read of
    /// zero bytes, not a timeout.
    fn closed_by_server(stream: &mut TcpStream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        matches!(stream.read(&mut [0u8; 64]), Ok(0))
    }

    #[tokio::test]
    async fn a_connection_that_sends_nothing_is_closed() {
        let addr = spawn().await;
        tokio::task::spawn_blocking(move || {
            let mut idle = TcpStream::connect(addr).unwrap();
            assert!(closed_by_server(&mut idle));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_is_closed_after_its_response() {
        let addr = spawn().await;
        tokio::task::spawn_blocking(move || {
            let mut conn = TcpStream::connect(addr).unwrap();
            conn.write_all(b"GET /health HTTP/1.1\r\nhost: x\r\n\r\n")
                .unwrap();
            let mut response = [0u8; 256];
            let n = conn.read(&mut response).unwrap();
            assert!(response[..n].starts_with(b"HTTP/1.1 200"));
            assert!(closed_by_server(&mut conn));
        })
        .await
        .unwrap();
    }
}
