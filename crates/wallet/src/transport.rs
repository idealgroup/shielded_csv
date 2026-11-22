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

/// An HTTP response: status, raw body, and the server's clock.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    /// The server's time from the `Date` header, in Unix seconds, if it
    /// sent a readable one.
    pub date: Option<u64>,
}

impl Response {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// HTTP as the wallet uses it: `GET` a URL, `POST` or `PUT` a body to one, or
/// send any method with an `Authorization` header. A response
/// body longer than `max_body` bytes fails the request instead of being
/// buffered, so a misbehaving service cannot exhaust the wallet's memory.
pub trait Transport: MaybeSendSync {
    /// `method` (uppercase) on `url` with `authorization` as the
    /// `Authorization` header, if any, and `body`, sent as octet-stream when
    /// not empty: what a courier's signed requests use.
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>>;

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
        let date = res
            .headers()
            .get("date")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_http_date);
        let mut chunks = std::pin::pin!(res.bytes_stream());
        let mut body = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            if chunk.len() > max_body - body.len() {
                return Err("response body too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response { status, body, date })
    }
}

/// Unix seconds of an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), the form
/// servers send in `Date`.
fn parse_http_date(date: &str) -> Option<u64> {
    let mut parts = date.split(' ');
    let (_weekday, day, month, year, time, zone) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    if zone != "GMT" || parts.next().is_some() {
        return None;
    }
    let month = 1 + [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == month)? as i64;
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let mut clock = time.split(':').map(|n| n.parse::<i64>().ok());
    let (h, m, s) = (clock.next()??, clock.next()??, clock.next()??);
    // A courier the wallet did not choose sends this: out-of-range fields
    // are refused rather than overflowing the arithmetic below.
    if !(1970..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&h)
        || !(0..60).contains(&m)
        || !(0..=60).contains(&s)
        || clock.next().is_some()
    {
        return None;
    }
    // Days since 1970-01-01 of a proleptic Gregorian date.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + m * 60 + s).ok()
}

impl Transport for ReqwestTransport {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("an HTTP method");
        let mut builder = self.http.request(method, url);
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization);
        }
        if !body.is_empty() {
            builder = builder
                .header("content-type", "application/octet-stream")
                .body(body);
        }
        Box::pin(Self::complete(builder, max_body))
    }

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

    #[test]
    fn a_date_header_is_read_as_unix_seconds() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2028 12:00:00 GMT"),
            Some(1_835_438_400)
        );
        for bad in [
            "",
            "yesterday",
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            // Hostile fields are refused, never overflowed.
            "Sun, 06 Nov 9223372036854775807 08:49:37 GMT",
            "Sun, 06 Nov 1994 99999999999999:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37:00 GMT",
            "Sun, 32 Nov 1994 08:49:37 GMT",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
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
