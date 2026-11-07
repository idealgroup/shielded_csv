//! Server-side helpers shared by the vRPC and archive REST routers (the two
//! expose the same wire shape, so the content-type and nullifier-parsing live
//! once here).

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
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
fn parse_hex32(s: &str, what: &str) -> Result<[u8; 32], Response> {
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
    TimeoutLayer::with_status_code(StatusCode::SERVICE_UNAVAILABLE, REQUEST_TIMEOUT)
}
