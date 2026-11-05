//! The HTTP seam between the wallet and its platform: the wallet issues
//! requests through a [`Transport`], which each frontend supplies —
//! [`ReqwestTransport`] natively and in the browser, or a mock in tests.

use futures_util::StreamExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// A boxed future; `Send` everywhere but on wasm, where futures never are.
#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// `Send + Sync` everywhere but on wasm.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSendSync: Send + Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + Sync + ?Sized> MaybeSendSync for T {}
#[cfg(target_arch = "wasm32")]
pub trait MaybeSendSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSendSync for T {}

/// A request that could not be completed (no response at all).
pub type TransportError = Box<dyn std::error::Error + Send + Sync>;

/// An HTTP response: status and raw body.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// HTTP as the wallet uses it: `GET` a URL, `POST` or `PUT` a body to one. A response
/// body longer than `max_body` bytes fails the request instead of being
/// buffered; [`UNBOUNDED`] is for the services the wallet is configured with,
/// whose proofs grow with the history they cover.
pub trait Transport: MaybeSendSync {
    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>>;

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>>;

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>>;
}

/// No limit on a response body.
pub const UNBOUNDED: usize = usize::MAX;

/// A shared transport handle, as the wallet's clients hold it.
pub type SharedTransport = Arc<dyn Transport>;

/// Overall deadline for a request.
#[cfg(not(target_arch = "wasm32"))]
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Deadline for establishing the TCP/TLS connection.
#[cfg(not(target_arch = "wasm32"))]
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`Transport`] over [`reqwest`]: native sockets, or the browser's `fetch`
/// on wasm.
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    http: reqwest::Client,
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        let builder = reqwest::Client::builder();
        // Timeouts are a native reqwest feature; on wasm the browser's fetch
        // governs them.
        #[cfg(not(target_arch = "wasm32"))]
        let builder = builder
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT);
        Self {
            http: builder
                .build()
                .expect("reqwest client builds with valid timeouts"),
        }
    }
}

impl ReqwestTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shared() -> SharedTransport {
        Arc::new(Self::default())
    }

    async fn complete(
        builder: reqwest::RequestBuilder,
        max_body: usize,
    ) -> Result<Response, TransportError> {
        let res = builder.send().await?;
        let status = res.status().as_u16();
        let mut chunks = std::pin::pin!(res.bytes_stream());
        let mut body = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            if chunk.len() > max_body - body.len() {
                return Err("response body too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response { status, body })
    }
}

impl Transport for ReqwestTransport {
    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(Self::complete(self.http.get(url), max_body))
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(Self::complete(
            self.http
                .post(url)
                .header("content-type", content_type)
                .body(body),
            max_body,
        ))
    }

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(Self::complete(
            self.http
                .put(url)
                .header("content-type", content_type)
                .body(body),
            max_body,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Serve one response of `len` body bytes, sent without a length so only
    /// reading it can find the end.
    fn serve(len: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
            let _ = stream.write_all(&vec![0; len]);
        });
        url
    }

    #[tokio::test]
    async fn response_body_is_capped() {
        let transport = ReqwestTransport::new();
        let ok = transport.get(&serve(70_000), 70_000).await.unwrap();
        assert_eq!(ok.body.len(), 70_000);
        let err = transport.get(&serve(70_001), 70_000).await;
        assert_eq!(err.unwrap_err().to_string(), "response body too large");
    }
}
