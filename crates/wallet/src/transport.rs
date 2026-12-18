//! The HTTP seam between the wallet and its platform: the wallet issues
//! requests through a [`Transport`], which each frontend supplies —
//! [`ReqwestTransport`] natively and in the browser, or a mock in tests.

#[cfg(not(target_arch = "wasm32"))]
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

    /// `POST` a body that must reach only the origin of `url`: a redirect
    /// that would resend it to another origin fails the request instead.
    /// The names client sends every call through this (escrow secrets,
    /// sign-in codes, signed calls). The default is [`post`](Self::post),
    /// right for a transport that follows no redirects (a test double); a
    /// transport that follows redirects must override it, and a wrapper
    /// around one must delegate it to the inner transport's.
    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.post(url, content_type, body, max_body)
    }
}

/// A shared transport handle, as the wallet's clients hold it.
pub type SharedTransport = Arc<dyn Transport>;

/// Overall deadline for a request.
#[cfg(not(target_arch = "wasm32"))]
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Deadline for establishing the TCP/TLS connection.
#[cfg(not(target_arch = "wasm32"))]
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`Transport`] over [`reqwest`] natively, and over the browser's `fetch`,
/// called directly, on wasm: reqwest's wasm client throws from inside the
/// module when a response carries no URL, as one a host's own `fetch` builds
/// can (`new Response(...)`), which ends a Node process and leaves the call
/// unanswered.
///
/// `get`, `post` and `put` follow redirects by reqwest's (in the browser,
/// `fetch`'s) defaults, so a courier, bridge or publisher may redirect an
/// upload or a read. [`Transport::post_unforwarded`], which only the names
/// client uses, never forwards its body to another origin: natively a 307
/// or 308 to another origin fails it ([`same_origin_bodies`]); in the
/// browser it is sent with `redirect: "error"`, so any redirect fails it,
/// one within the origin included.
#[derive(Debug, Clone)]
#[cfg_attr(target_arch = "wasm32", derive(Default))]
pub struct ReqwestTransport {
    #[cfg(not(target_arch = "wasm32"))]
    http: reqwest::Client,
    /// [`Transport::post_unforwarded`]'s client, with [`same_origin_bodies`].
    #[cfg(not(target_arch = "wasm32"))]
    unforwarded: reqwest::Client,
}

// On wasm this sets no deadline: the browser binding's `TimeoutTransport`
// (crates/wallet-wasm) gives each request 30 s.
#[cfg(not(target_arch = "wasm32"))]
impl Default for ReqwestTransport {
    fn default() -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client builds with valid timeouts"),
            unforwarded: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::custom(same_origin_bodies))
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

    /// For direct local delivery only. Neither proxy settings nor redirects
    /// may send a local upload outside the configured listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn direct() -> SharedTransport {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("reqwest client builds with valid timeouts");
        Arc::new(Self {
            unforwarded: http.clone(),
            http,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(Self::complete(
            self.unforwarded
                .post(url)
                .header("content-type", content_type)
                .body(body),
            max_body,
        ))
    }
}

#[cfg(target_arch = "wasm32")]
impl Transport for ReqwestTransport {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        let mut headers = Vec::new();
        if let Some(authorization) = authorization {
            headers.push(("authorization", authorization));
        }
        if !body.is_empty() {
            headers.push(("content-type", "application/octet-stream".into()));
        }
        Box::pin(browser::send(method, url, headers, body, max_body, false))
    }

    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(browser::send(
            "GET",
            url,
            Vec::new(),
            Vec::new(),
            max_body,
            false,
        ))
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        let headers = vec![("content-type", content_type.into())];
        Box::pin(browser::send("POST", url, headers, body, max_body, false))
    }

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        let headers = vec![("content-type", content_type.into())];
        Box::pin(browser::send("PUT", url, headers, body, max_body, false))
    }

    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        let headers = vec![("content-type", content_type.into())];
        Box::pin(browser::send("POST", url, headers, body, max_body, true))
    }
}

/// The native redirect rule for [`Transport::post_unforwarded`]: a 307 or
/// 308, which resends the method and body, fails the request when it points
/// at another origin (scheme, host, port) than the request it answers, so
/// the body (a secret, a signed call) only ever reaches the origin it was
/// addressed to. Other redirects are reqwest's default: followed, up to its
/// hop limit.
#[cfg(not(target_arch = "wasm32"))]
fn same_origin_bodies(attempt: reqwest::redirect::Attempt) -> reqwest::redirect::Action {
    use reqwest::StatusCode;
    let keeps_body = matches!(
        attempt.status(),
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
    );
    let from = attempt.previous().last().map(|url| url.origin());
    if keeps_body && from != Some(attempt.url().origin()) {
        return attempt.error("refused a redirect that would resend the body to another origin");
    }
    reqwest::redirect::Policy::default().redirect(attempt)
}

/// [`ReqwestTransport`] in the browser: a request through `fetch` as
/// reqwest's wasm client calls it (method, headers, the body as a
/// `Uint8Array` unless empty, the default `cors` mode and `same-origin`
/// credentials, the global `fetch` or a service worker's), without reading
/// the response's URL; for [`Transport::post_unforwarded`] with
/// `redirect: "error"`, which reqwest does not expose: a redirect fails the
/// request before the body is sent anywhere else.
///
/// A URL that does not parse, or names no host (a relative one, `data:`,
/// `blob:`), fails the request before `fetch` is called (reqwest refused
/// these but for `blob:`, which it passed to `fetch`), and as in reqwest
/// a request dropped before it completes (a deadline passed) aborts its
/// `fetch`. Whatever a host's `fetch` answers or throws, the call settles
/// with an error rather than throwing out of the module: the answer, its
/// headers, its body stream and the stream's reader are read only through
/// this realm's own getters and methods of `Response`, `Headers`,
/// `ReadableStream` and its reader, applied with `Reflect`, which take a
/// genuine one of any realm and refuse a proxy or a look-alike, and every
/// promise of the host's is resolved into one of the module's own, so a
/// tampered promise or a host-built stream cannot throw past it either.
/// Only a body nothing
/// has read from is taken, and only `Uint8Array` chunks (of any realm), as
/// `fetch` itself requires, each refused before it is copied if it would
/// take the body past its limit.
#[cfg(target_arch = "wasm32")]
mod browser {
    use super::{Response, TransportError};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    /// `this[name](...args)`, with what it throws as an `Err`: a host's
    /// `fetch` or a stream it built may throw rather than reject.
    fn call(this: &JsValue, name: &str, args: &[&JsValue]) -> Result<JsValue, JsValue> {
        let function = js_sys::Reflect::get(this, &name.into())?;
        let args: js_sys::Array = args.iter().copied().collect();
        js_sys::Reflect::apply(
            function
                .dyn_ref::<js_sys::Function>()
                .ok_or(function.clone())?,
            this,
            &args,
        )
    }

    /// `this[name]`, with what its getter (or a proxy's trap) throws as an
    /// `Err`.
    fn get(this: &JsValue, name: &str) -> Result<JsValue, TransportError> {
        js_sys::Reflect::get(this, &name.into()).map_err(error)
    }

    /// `function` applied to `this` with `args`, with what it throws as an
    /// `Err`.
    fn apply(
        function: &js_sys::Function,
        this: &JsValue,
        args: &[&JsValue],
    ) -> Result<JsValue, JsValue> {
        let args: js_sys::Array = args.iter().copied().collect();
        js_sys::Reflect::apply(function, this, &args)
    }

    /// What a call answered (or threw), awaited as a promise whatever it
    /// is. The answer is resolved into a promise of this module's making,
    /// not passed to `Promise.resolve` or awaited itself: a host's promise
    /// may carry a `constructor` getter or a `then` that throws, which a
    /// promise's resolve function turns into a rejection instead.
    async fn settle(answer: Result<JsValue, JsValue>) -> Result<JsValue, JsValue> {
        let answer = answer?;
        let settled = js_sys::Promise::new(&mut |resolve, _reject| {
            let _ = resolve.call1(&JsValue::UNDEFINED, &answer);
        });
        JsFuture::from(settled).await
    }

    /// What was thrown, as an error: its text if it is a string, else its
    /// `message` if that reads as a string, else a fixed message. Nothing
    /// of it is formatted, so no getter or `toString` of a host's runs
    /// outside `Reflect`, and no stack is carried.
    fn error(value: JsValue) -> TransportError {
        value
            .as_string()
            .or_else(|| {
                js_sys::Reflect::get(&value, &"message".into())
                    .ok()?
                    .as_string()
            })
            .unwrap_or_else(|| "request failed".into())
            .into()
    }

    /// `object`'s prototype chain, from `object` itself to the level
    /// before `null`.
    fn chain(object: &JsValue) -> Result<Vec<js_sys::Object>, TransportError> {
        let mut levels = Vec::new();
        let mut level = object.clone();
        while !level.is_null() {
            // A chain a host stretched without end is refused, not walked.
            if levels.len() == 64 {
                return Err("a prototype chain too long to read".into());
            }
            let object: js_sys::Object = level.unchecked_into();
            level = js_sys::Reflect::get_prototype_of(&object)
                .map_err(error)?
                .into();
            levels.push(object);
        }
        Ok(levels)
    }

    /// The definition of `key` deepest in `levels` (closest to
    /// `Object.prototype`), with its level: an accessor's getter, or a
    /// method. That is the built-in one, which a subclass a host installed
    /// as the global class (`class extends Response {}`) leaves in place
    /// under its own overrides, which are never taken.
    fn deepest(
        levels: &[js_sys::Object],
        key: &JsValue,
        getter: bool,
    ) -> Result<(js_sys::Function, usize), TransportError> {
        for (at, level) in levels.iter().enumerate().rev() {
            let descriptor =
                js_sys::Reflect::get_own_property_descriptor(level, key).map_err(error)?;
            if descriptor.is_undefined() {
                continue;
            }
            return get(&descriptor, if getter { "get" } else { "value" })?
                .dyn_into::<js_sys::Function>()
                .map(|function| (function, at))
                .map_err(|_| "the platform's classes lack their intrinsics".into());
        }
        Err("the platform's classes lack their intrinsics".into())
    }

    /// The built-in getter (`getter`) or method `key` of `object`'s class.
    fn intrinsic(
        object: &JsValue,
        key: &str,
        getter: bool,
    ) -> Result<js_sys::Function, TransportError> {
        Ok(deepest(&chain(object)?, &key.into(), getter)?.0)
    }

    /// This realm's typed-array intrinsics, read from a `Uint8Array` of
    /// this module's making: the getters of `%TypedArray%.prototype` that
    /// read a typed array's internal slots (whatever its realm), so a proxy
    /// or a subclass cannot fake them, and `%Uint8Array%` itself, the
    /// constructor of the prototype just above that one, whatever subclass
    /// a host installed as the global `Uint8Array`.
    struct Bytes {
        class: js_sys::Function,
        tag: js_sys::Function,
        length: js_sys::Function,
    }

    impl Bytes {
        fn new() -> Result<Self, TransportError> {
            let global = get(&js_sys::global(), "Uint8Array")?
                .dyn_into::<js_sys::Function>()
                .map_err(|_| "Uint8Array is not a constructor")?;
            let own = js_sys::Reflect::construct(&global, &js_sys::Array::new()).map_err(error)?;
            let levels = chain(&own)?;
            let (tag, at) = deepest(&levels, &js_sys::Symbol::to_string_tag().into(), true)?;
            let uint8_array = at
                .checked_sub(1)
                .and_then(|above| levels.get(above))
                .ok_or("the platform's classes lack their intrinsics")?;
            Ok(Self {
                class: deepest(
                    std::slice::from_ref(uint8_array),
                    &"constructor".into(),
                    false,
                )?
                .0,
                length: deepest(&levels, &"length".into(), true)?.0,
                tag,
            })
        }

        /// The intrinsic length of `value`, a typed array.
        fn length(&self, value: &JsValue) -> Option<f64> {
            js_sys::Reflect::apply(&self.length, value, &js_sys::Array::new())
                .ok()?
                .as_f64()
        }

        /// A copy of `value`, with its length, if it is a `Uint8Array` (of
        /// any realm, not a proxy of one) of at most `room` bytes: its
        /// length is read before anything is copied.
        fn copy(
            &self,
            value: &JsValue,
            room: usize,
        ) -> Result<(js_sys::Uint8Array, usize), TransportError> {
            let tag = js_sys::Reflect::apply(&self.tag, value, &js_sys::Array::new()).ok();
            if tag.and_then(|tag| tag.as_string()).as_deref() != Some("Uint8Array") {
                return Err("response body chunk is not a Uint8Array".into());
            }
            let len = self
                .length(value)
                .ok_or("response body chunk is not readable")?;
            if len > room as f64 {
                return Err("response body too large".into());
            }
            let copy = js_sys::Reflect::construct(&self.class, &js_sys::Array::of1(value))
                .ok()
                .filter(|copy| self.length(copy) == Some(len))
                .ok_or("response body chunk is not readable")?;
            Ok((copy.unchecked_into(), len as usize))
        }
    }

    /// This realm's `Response`, `Headers`, `ReadableStream` and reader
    /// intrinsics, read from a `Response` of this module's making: the
    /// getters and methods its classes' built-in prototypes define, under
    /// any subclass a host installed as the global class. Applied to an
    /// object, each checks that it is one of those platform objects (of
    /// any realm, as WebIDL's brand checks go) and reads its internal
    /// state, so a proxy, a subclass's override or a look-alike can neither
    /// fake an answer nor throw past the call.
    struct Fetched {
        status: js_sys::Function,
        headers: js_sys::Function,
        body: js_sys::Function,
        body_used: js_sys::Function,
        header: js_sys::Function,
        get_reader: js_sys::Function,
        read: js_sys::Function,
        cancel: js_sys::Function,
    }

    impl Fetched {
        fn new() -> Result<Self, TransportError> {
            let own = web_sys::Response::new_with_opt_str(Some("")).map_err(error)?;
            let response = chain(&own)?;
            let getter = |key: &str| -> Result<js_sys::Function, TransportError> {
                Ok(deepest(&response, &key.into(), true)?.0)
            };
            let (headers, body) = (getter("headers")?, getter("body")?);
            let stream = apply(&body, &own, &[]).map_err(error)?;
            let get_reader = intrinsic(&stream, "getReader", false)?;
            let reader = apply(&get_reader, &stream, &[]).map_err(error)?;
            let own_headers = apply(&headers, &own, &[]).map_err(error)?;
            Ok(Self {
                status: getter("status")?,
                body_used: getter("bodyUsed")?,
                header: intrinsic(&own_headers, "get", false)?,
                read: intrinsic(&reader, "read", false)?,
                cancel: intrinsic(&reader, "cancel", false)?,
                headers,
                body,
                get_reader,
            })
        }
    }

    /// The request's lifetime: dropped, as when the caller's deadline
    /// passes or the read ends, it aborts the `fetch` (harmless once the
    /// body is read) and cancels the body's reader, if one was taken, since
    /// a stream a host built need not heed the abort signal.
    struct Pending {
        controller: JsValue,
        /// The body's reader, with this realm's `cancel`.
        reader: Option<(JsValue, js_sys::Function)>,
    }

    impl Drop for Pending {
        fn drop(&mut self) {
            let _ = call(&self.controller, "abort", &[]);
            if let Some((reader, cancel)) = self.reader.take() {
                // Awaited apart, so a cancel that rejects is not unhandled.
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = settle(apply(&cancel, &reader, &[])).await;
                });
            }
        }
    }

    pub(super) async fn send(
        method: &str,
        url: &str,
        headers: Vec<(&str, String)>,
        body: Vec<u8>,
        max_body: usize,
        unforwarded: bool,
    ) -> Result<Response, TransportError> {
        // Checked as reqwest checks it, so `fetch` never resolves a relative
        // URL against the page or reads a `data:` or `blob:` one.
        let url = reqwest::Url::parse(url).map_err(|e| format!("builder error: {e}"))?;
        if !url.has_host() {
            return Err("builder error: URL scheme is not allowed".into());
        }
        let fetched = Fetched::new()?;
        let bytes = Bytes::new()?;
        let controller = web_sys::AbortController::new().map_err(error)?;
        let signal = get(&controller, "signal")?;
        let mut pending = Pending {
            controller: controller.into(),
            reader: None,
        };
        let init = web_sys::RequestInit::new();
        init.set_method(method);
        let sent = web_sys::Headers::new().map_err(error)?;
        for (name, value) in headers {
            sent.append(name, &value).map_err(error)?;
        }
        init.set_headers(&sent);
        if !body.is_empty() {
            init.set_body(&js_sys::Uint8Array::from(&body[..]));
        }
        if unforwarded {
            init.set_redirect(web_sys::RequestRedirect::Error);
        }
        init.set_signal(Some(signal.unchecked_ref()));
        let request =
            web_sys::Request::new_with_str_and_init(url.as_str(), &init).map_err(error)?;
        // The global `fetch`, which in a service worker is the worker's own;
        // a host's may answer with something other than a promise.
        let response = settle(call(&js_sys::global(), "fetch", &[&request]))
            .await
            .map_err(|_| "error sending request")?;
        // Read through this realm's getters, which refuse anything but a
        // `Response` (a proxy of one included) and read its own state.
        let answered = |getter: &js_sys::Function| {
            apply(getter, &response, &[])
                .map_err(|_| "fetch answered with something other than a Response")
        };
        let status = answered(&fetched.status)?
            .as_f64()
            .filter(|status| status.fract() == 0.0 && (100.0..=999.0).contains(status))
            .ok_or("fetch answered with an invalid status")? as u16;
        // `Date`, as the native transport reads it: absent where the
        // browser does not expose it to the page.
        let date = apply(
            &fetched.header,
            &answered(&fetched.headers)?,
            &[&"date".into()],
        )
        .map_err(error)?
        .as_string()
        .as_deref()
        .and_then(super::parse_http_date);
        let mut out = Vec::new();
        let stream = answered(&fetched.body)?;
        if stream.is_null() {
            return Ok(Response {
                status,
                body: out,
                date,
            });
        }
        // A body read from, wholly or in part, even by a reader since
        // released, is not the whole body: refused, as `fetch` refuses it.
        if answered(&fetched.body_used)?.is_truthy() {
            return Err("response body already read".into());
        }
        // A body another reader holds throws here.
        let reader = apply(&fetched.get_reader, &stream, &[]).map_err(error)?;
        pending.reader = Some((reader.clone(), fetched.cancel.clone()));
        loop {
            let read = settle(apply(&fetched.read, &reader, &[]))
                .await
                .map_err(error)?;
            if get(&read, "done")?.is_truthy() {
                // Read to its end: nothing to cancel.
                pending.reader = None;
                return Ok(Response {
                    status,
                    body: out,
                    date,
                });
            }
            // A host's stream may enqueue anything; `fetch` takes only a
            // `Uint8Array`, and so does this, copied into one of this
            // module's making once its length fits. A chunk refused, or too
            // large, leaves `pending` to cancel the rest as it is dropped.
            let (chunk, len) = bytes.copy(&get(&read, "value")?, max_body - out.len())?;
            let start = out.len();
            out.resize(start + len, 0);
            chunk.copy_to(&mut out[start..]);
        }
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

    /// A request as a test server saw it: method, path and body.
    type Seen = (String, String, Vec<u8>);

    /// Serve every connection with `answer(path)`, a whole HTTP response,
    /// reporting each request seen; the URL is the server's origin.
    fn listen(
        answer: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<Seen>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut seen = Vec::new();
                let mut buf = [0; 4096];
                let head_end = loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break None;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(at + 4);
                    }
                };
                let Some(head_end) = head_end else { continue };
                let head = String::from_utf8_lossy(&seen[..head_end]).to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse().unwrap());
                while seen.len() < head_end + length {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                }
                let mut words = head.split_whitespace();
                let method = words.next().unwrap_or_default().to_uppercase();
                let path = words.next().unwrap_or_default().to_owned();
                let _ = stream.write_all(answer(&path).as_bytes());
                let _ = tx.send((method, path, seen[head_end..].to_vec()));
            }
        });
        (url, rx)
    }

    fn redirect(status: &str, location: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nlocation: {location}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
        )
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

    #[tokio::test]
    async fn direct_delivery_refuses_redirects() {
        let (url, seen) = listen(|path| match path {
            "/moved" => OK.to_owned(),
            _ => redirect("307 Temporary Redirect", "/moved"),
        });
        let response = ReqwestTransport::direct()
            .post(&url, "application/octet-stream", b"sealed".to_vec(), 1024)
            .await
            .unwrap();
        assert_eq!(response.status, 307);
        assert_eq!(seen.recv().unwrap().2, b"sealed");
        assert!(seen.try_recv().is_err());
    }

    /// For `post_unforwarded`, a 307 or 308 to another origin would resend
    /// the body there: the request fails instead, and the other origin sees
    /// nothing at all.
    #[tokio::test]
    async fn bodies_are_not_resent_to_another_origin() {
        let transport = ReqwestTransport::new();
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let (b, b_seen) = listen(|_| OK.to_owned());
            let target = format!("{b}/escrow");
            let (a, a_seen) = listen(move |_| redirect(status, &target));
            let result = transport
                .post_unforwarded(
                    &format!("{a}/escrow"),
                    "application/json",
                    b"secret".to_vec(),
                    1024,
                )
                .await;
            assert!(result.is_err(), "{status} to another origin was followed");
            assert_eq!(a_seen.recv().unwrap().2, b"secret");
            assert!(
                b_seen
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .is_err(),
                "{status}: the other origin was sent a request"
            );
        }
    }

    /// For `post_unforwarded`, redirects within the origin are followed,
    /// body and all; a 302 to another origin is followed as a `GET` without
    /// the body.
    #[tokio::test]
    async fn other_redirects_are_followed() {
        let transport = ReqwestTransport::new();
        let (a, a_seen) = listen(|path| match path {
            "/moved" => OK.to_owned(),
            _ => redirect("307 Temporary Redirect", "/moved"),
        });
        let ok = transport
            .post_unforwarded(
                &format!("{a}/escrow"),
                "application/json",
                b"body".to_vec(),
                1024,
            )
            .await
            .unwrap();
        assert_eq!((ok.status, ok.body.as_slice()), (200, &b"ok"[..]));
        assert_eq!(a_seen.recv().unwrap().1, "/escrow");
        assert_eq!(
            a_seen.recv().unwrap(),
            ("POST".into(), "/moved".into(), b"body".to_vec())
        );

        let (b, b_seen) = listen(|_| OK.to_owned());
        let target = format!("{b}/found");
        let (a, _) = listen(move |_| redirect("302 Found", &target));
        let ok = transport
            .post_unforwarded(
                &format!("{a}/escrow"),
                "application/json",
                b"body".to_vec(),
                1024,
            )
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(
            b_seen.recv().unwrap(),
            ("GET".into(), "/found".into(), Vec::new())
        );
    }

    /// A bodyless read keeps reqwest's default redirects: a 307 or 308 to
    /// another origin (a courier handing a backup to object storage) is
    /// followed, and the call returns the target's body.
    #[tokio::test]
    async fn reads_follow_redirects_to_another_origin() {
        let transport = ReqwestTransport::new();
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let (b, b_seen) = listen(|_| OK.to_owned());
            let target = format!("{b}/stored");
            let (a, _) = listen(move |_| redirect(status, &target));
            let ok = transport.get(&format!("{a}/backup"), 1024).await;
            let ok = ok.unwrap_or_else(|e| panic!("{status} on a GET: {e}"));
            assert_eq!((ok.status, ok.body.as_slice()), (200, &b"ok"[..]));
            assert_eq!(
                b_seen.recv().unwrap(),
                ("GET".into(), "/stored".into(), Vec::new())
            );
        }
    }

    /// Restoring from recovery words reads the backup through such a
    /// redirect.
    #[tokio::test]
    async fn courier_backup_follows_a_redirect_to_another_origin() {
        let (b, _) = listen(|_| OK.to_owned());
        let target = format!("{b}/stored");
        let (a, _) = listen(move |_| redirect("307 Temporary Redirect", &target));
        let mnemonic = bip39::Mnemonic::parse_in(
            bip39::Language::English,
            "abandon abandon abandon abandon abandon abandon \
             abandon abandon abandon abandon abandon about",
        )
        .unwrap();
        let key = crate::wallet::Wallet::backup_key_for(&mnemonic).unwrap();
        let backup =
            crate::courier::CourierClient::with_transport(&a, ReqwestTransport::shared(), "rscsv")
                .unwrap()
                .backup(&key)
                .await
                .unwrap();
        assert_eq!(backup.as_deref(), Some(&b"ok"[..]));
    }

    /// Plain `post` and `put` follow redirects by reqwest's defaults: a 307
    /// to another origin (a courier handing an upload to object storage)
    /// resends the method and body there, as does one within the origin.
    #[tokio::test]
    async fn plain_uploads_follow_redirects() {
        let transport = ReqwestTransport::new();
        for method in ["POST", "PUT"] {
            let (b, b_seen) = listen(|_| OK.to_owned());
            let target = format!("{b}/stored");
            let (a, _) = listen(move |_| redirect("307 Temporary Redirect", &target));
            let url = format!("{a}/backup");
            let body = b"backup".to_vec();
            let ok = match method {
                "POST" => transport.post(&url, "application/octet-stream", body, 1024),
                _ => transport.put(&url, "application/octet-stream", body, 1024),
            };
            let ok = ok.await.unwrap_or_else(|e| panic!("{method}: {e}"));
            assert_eq!((ok.status, ok.body.as_slice()), (200, &b"ok"[..]));
            assert_eq!(
                b_seen.recv().unwrap(),
                (method.into(), "/stored".into(), b"backup".to_vec())
            );

            let (a, a_seen) = listen(|path| match path {
                "/moved" => OK.to_owned(),
                _ => redirect("307 Temporary Redirect", "/moved"),
            });
            let url = format!("{a}/backup");
            let body = b"backup".to_vec();
            let ok = match method {
                "POST" => transport.post(&url, "application/octet-stream", body, 1024),
                _ => transport.put(&url, "application/octet-stream", body, 1024),
            };
            assert_eq!(ok.await.unwrap().status, 200);
            assert_eq!(a_seen.recv().unwrap().1, "/backup");
            assert_eq!(
                a_seen.recv().unwrap(),
                (method.into(), "/moved".into(), b"backup".to_vec())
            );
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
