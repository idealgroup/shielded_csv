//! Server-side helpers shared by the vRPC and archive REST routers (the two
//! expose the same wire shape, so the content-type and nullifier-parsing live
//! once here).

use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use glass_core::claim::sigil::Nullifier;
use glass_core::claim::sigil::list::Entry;
use glass_core::ledger::serving::{ConsistencyRefusal, WithLedger};
use glass_core::ledger::{NoLanding, SigilStore, StateRoot};
use glass_core::vrpc::{self, MAX_CONSISTENCY_LEAVES, RootConsistencyResponse};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service as _, service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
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
    parse_hex(s, "nullifier")
}

#[allow(clippy::result_large_err)]
pub fn parse_root(s: &str) -> Result<[u8; 32], Response> {
    parse_hex(s, "root")
}

#[allow(clippy::result_large_err)]
pub fn parse_address(s: &str) -> Result<[u8; 32], Response> {
    parse_hex(s, "address")
}

#[allow(clippy::result_large_err)]
pub fn parse_hex<const N: usize>(s: &str, what: &str) -> Result<[u8; N], Response> {
    hex::decode(s)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("{what} must be {} hex chars ({N} bytes)", 2 * N),
            )
                .into_response()
        })
}

/// The body of `GET /consistency-roots/{from}/{to}` on the vRPC and the
/// archive: the proof, `404` when the roots do not name a range of this
/// history, and `422` when they are further apart than one proof spans, a
/// status of its own so a client can tell a gap no service will prove from
/// roots another service may have. Nothing is that far apart today:
/// [`MAX_CONSISTENCY_LEAVES`](glass_core::vrpc::MAX_CONSISTENCY_LEAVES) sets
/// no bound, for the reason given there.
/// `?max_leaves=` on `GET /consistency-roots/{from}/{to}`: the most blocks
/// the caller will take a proof across. A caller that would reject a longer
/// extension anyway (a wallet checking a candidate against its anchor-age
/// limit) is then refused with `422` rather than sent a proof it cannot use
/// and may not be able to receive.
#[derive(Debug, Default, serde::Deserialize)]
pub struct ConsistencyQuery {
    pub max_leaves: Option<u64>,
}

/// `?max_tiles=` on `GET /non-inclusion-range/{hex}/{anchor}`: the most
/// tiles the caller will take in one response. A range the tip is more
/// tiles away for ends at the ledger right after the block of its last
/// tile allowed, the root the response names, from which the caller asks
/// for the next page. `0` or a value that is not a number is refused with
/// `400`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct RangeQuery {
    pub max_tiles: Option<std::num::NonZeroUsize>,
}

impl ConsistencyQuery {
    /// The span a proof for this request may have: the caller's bound,
    /// within the service's own.
    // The service's bound is none today, which makes the `min` a no-op to
    // the lint; it is what keeps a caller from raising a bound set later.
    #[allow(clippy::unnecessary_min_or_max)]
    pub fn max_leaves(&self) -> u64 {
        self.max_leaves
            .unwrap_or(MAX_CONSISTENCY_LEAVES)
            .min(MAX_CONSISTENCY_LEAVES)
    }
}

pub fn consistency(
    proof: Result<RootConsistencyResponse, ConsistencyRefusal>,
    elsewhere: &str,
) -> Response {
    match proof {
        Ok(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        Err(refusal @ ConsistencyRefusal::NoSuchRoots) => {
            (StatusCode::NOT_FOUND, format!("{refusal}{elsewhere}")).into_response()
        }
        Err(refusal @ ConsistencyRefusal::TooLong { .. }) => {
            (StatusCode::UNPROCESSABLE_ENTITY, refusal.to_string()).into_response()
        }
    }
}

/// How many range and consistency proofs a node makes at once, across its
/// services. A proof from an old root reads and hashes as much as the
/// history is long, so making them without limit would let a handful of
/// requests take every core; the rest wait their turn, in order, and a
/// request that waits past the request timeout is answered `503` without
/// having cost anything.
const PROOFS_AT_ONCE: usize = 4;

static PROOFS: Semaphore = Semaphore::const_new(PROOFS_AT_ONCE);

/// Read from the node's ledger off the async runtime, on the blocking pool.
/// The ledger's lock is one the publisher and the scan hold while they write
/// to disk; waiting for it in a handler stops a runtime thread that every
/// service's connections share, and the request timeout cannot interrupt
/// code that never yields. Every handler that reads the ledger does it
/// here, a `/status` included. For work whose length does not grow with the
/// history, such as finding one sigil: it takes no turn among the proofs
/// that do, so a wallet asking whether its sigil has landed does not wait
/// behind them.
pub async fn reading<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(read).await {
        Ok(read) => read,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Work on a service behind an async lock without stopping a runtime
/// thread. For a handler whose service takes the ledger or writes to disk
/// itself, as the publisher does to admit a sigil.
///
/// The work runs in a task of its own, which waits for the service and,
/// once it has it, does `work` in the same poll, where it runs
/// ([`in_place`]: the runtime thread's other tasks are handed to another
/// thread first). So the service is never held by work that waits for a
/// thread, and the blocking pool that proofs and Bitcoin Core calls share
/// carries no queue of waiters. The request only awaits that task, so it
/// still yields and its deadline ([`timeout`]) still answers it.
///
/// A request dropped while the task is suspended waiting for the service (a
/// timeout while the service is busy) cancels the task: the service is not
/// taken and `work` never runs; so is one dropped during a poll that
/// returns still waiting, which Tokio then cancels before it is polled
/// again. An abort cannot interrupt a poll in progress, so a request
/// dropped during the poll that takes the service cannot stop it: `work`
/// begins in that poll, finishes with the service held, and its result is
/// discarded. Nor can one dropped once `work` has begun. Near the deadline a dropped request may
/// therefore have done its work or not, and the caller cannot tell which.
pub async fn holding<S, T>(
    service: &Arc<tokio::sync::Mutex<S>>,
    work: impl FnOnce(&mut S) -> T + Send + 'static,
) -> T
where
    S: Send + 'static,
    T: Send + 'static,
{
    /// Aborts the task when the request is dropped. An abort takes effect
    /// only where the task yields, and it yields only while it waits for
    /// the service: the poll that takes the service also does `work`, so
    /// an abort that arrives during that poll is seen only after `work` has
    /// finished, and begun work is never cut short.
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let service = service.clone();
    let mut task = AbortOnDrop(tokio::spawn(async move {
        let mut service = service.lock_owned().await;
        in_place(|| work(&mut service))
    }));
    match (&mut task.0).await {
        Ok(done) => done,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Run `work`, which may wait for the ledger or the disk, where it is, on a
/// multi-threaded runtime first handing the thread's other tasks to another
/// thread. For the node's own loops (scan, sequencing), whose state is
/// borrowed and cannot move to the blocking pool: each would otherwise stop
/// a runtime thread for as long as a block takes to reach disk. A
/// single-threaded runtime, as tests use, has no thread to hand over to.
pub fn in_place<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// Make a range or consistency proof off the async runtime ([`reading`]),
/// at most [`PROOFS_AT_ONCE`] at a time: besides waiting for the ledger,
/// such a proof may hash for as long as the history it spans. A request
/// dropped while it waits its turn makes nothing; one dropped while its
/// proof is being made leaves the proof to finish, still counted.
pub async fn proving<T: Send + 'static>(proof: impl FnOnce() -> T + Send + 'static) -> T {
    let turn = PROOFS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    reading(move || {
        let _turn = turn;
        proof()
    })
    .await
}

/// A proof router's state, as the routes the vRPC and the archive both
/// serve take it: the ledger a proof is made from off the runtime, and how
/// a proof that names a root is served.
pub(crate) trait ProofState: Clone + Send + Sync + 'static {
    type Store: SigilStore;
    type Ledger: WithLedger<Self::Store> + Send + 'static;

    /// The ledger, to make a proof from without holding the router's state.
    fn ledger(&self) -> impl Future<Output = Self::Ledger> + Send;

    /// `response`, which verifies under `root`, as a proof route's body
    /// ([`Attestations::serve`](crate::validator::Attestations::serve)).
    fn serve<T: Serialize + Sync>(
        &self,
        response: &T,
        root: &StateRoot,
    ) -> impl Future<Output = Response> + Send;
}

/// `GET /window/{hex}/{ordinal}/{end}`: [`vrpc::window_sighting`], `404`
/// where the ledger has no such block under `end` or cannot reach its
/// window.
pub(crate) async fn window_sighting<St: ProofState>(
    State(state): State<St>,
    Path((nullifier, ordinal, end)): Path<(String, u64, String)>,
) -> Response {
    let (nullifier, end) = match (parse_nullifier(&nullifier), parse_nullifier(&end)) {
        (Ok(nullifier), Ok(end)) => (Nullifier(nullifier), StateRoot(end)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response = proving(move || vrpc::window_sighting(&ledger, nullifier, ordinal, end)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "the root is not in this ledger's history, the block is not under it, or its window \
             is not retained",
        )
            .into_response(),
    }
}

/// `GET /list/{hex}/{first}`: [`vrpc::list`], `404` unless the ledger
/// retains every block from `first`.
pub(crate) async fn list<St: ProofState>(
    State(state): State<St>,
    Path((nullifier, first)): Path<(String, u64)>,
) -> Response {
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::list(&ledger, nullifier, first)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "a block from the first asked for is not retained",
        )
            .into_response(),
    }
}

/// `GET /landing/{hex}/{d}/{t}/{after}`: [`vrpc::landing`], where the
/// pair `(d, t)` first landed under the nullifier after the root `after`;
/// `404` while it has not (or the root is not one this ledger has had), and
/// `410` where a block after `after` has left this ledger (ask an archive).
pub(crate) async fn landing<St: ProofState>(
    State(state): State<St>,
    Path((nullifier, d, t, after)): Path<(String, String, String, String)>,
) -> Response {
    let parsed = (
        parse_nullifier(&nullifier),
        parse_hex(&d, "d"),
        parse_hex(&t, "t"),
        parse_root(&after),
    );
    let (nullifier, entry, after) = match parsed {
        (Ok(nullifier), Ok(d), Ok(t), Ok(after)) => {
            (Nullifier(nullifier), Entry { d, t }, StateRoot(after))
        }
        (Err(response), ..)
        | (_, Err(response), ..)
        | (.., Err(response), _)
        | (.., Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::landing(&ledger, nullifier, entry, after)).await;
    match response {
        Ok(response) => state.serve(&response, &response.root).await,
        Err(NoLanding::Absent) => (
            StatusCode::NOT_FOUND,
            "the pair has not landed after that root here",
        )
            .into_response(),
        Err(NoLanding::NotKept) => (
            StatusCode::GONE,
            "a block after that root is not retained here (try an archive)",
        )
            .into_response(),
    }
}

/// Browser wallets call the services directly from another origin, so every
/// router allows cross-origin requests with any method and headers, and
/// exposes every response header (a courier's `Date`, say). The headers a
/// preflight asks for are allowed by name, since the `*` wildcard does not
/// cover `Authorization`, which signed courier requests carry.
pub fn cors() -> CorsLayer {
    CorsLayer::permissive().allow_headers(tower_http::cors::AllowHeaders::mirror_request())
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

/// Who a request is counted against, where a service budgets by caller: the
/// address it came from, an IPv6 address by its `/64`, since one subscriber
/// holds all of that.
///
/// The address is the connection's peer, except behind the node's own
/// reverse proxy. The deployment's Caddy runs on the node's host and reaches
/// the services over loopback, so every request it passes on has a loopback
/// peer; it writes the address it accepted the request from last in
/// `X-Forwarded-For`, replacing whatever the client sent under that name. So
/// for a loopback peer, and only then, the caller is the last address of
/// that header. A peer that is not loopback is the caller itself, whatever
/// headers it sends, and a proxy on another host makes all its clients one
/// caller. A request served without a peer address ([`axum::serve`] on a
/// bare router, as tests do) has an unknown caller, and all such are one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Caller(Option<IpAddr>);

impl Caller {
    /// The caller of a request served without a peer address.
    pub const UNKNOWN: Self = Self(None);

    /// The caller at `address`.
    pub fn at(address: IpAddr) -> Self {
        Self(Some(match address.to_canonical() {
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
            v4 => v4,
        }))
    }

    /// The network this caller is in, as one caller: the `/24` of an IPv4
    /// address, the `/48` of an IPv6 one.
    pub(crate) fn network(self) -> Self {
        Self(self.0.map(|address| match address {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(u32::from(v4) & (u32::MAX << 8))),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 80))),
        }))
    }

    /// The caller of a request from `peer` with `headers`.
    pub fn of(peer: Option<SocketAddr>, headers: &HeaderMap) -> Self {
        peer.map_or(Self::UNKNOWN, |peer| Self::at(Self::address(peer, headers)))
    }

    /// The address a request from `peer` with `headers` came from, whole,
    /// for a service that records it rather than budgets by it.
    pub fn address(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
        let peer = peer.ip().to_canonical();
        let forwarded = || {
            let last = headers.get_all("x-forwarded-for").iter().next_back()?;
            last.to_str().ok()?.rsplit(',').next()?.trim().parse().ok()
        };
        match peer.is_loopback() {
            true => forwarded().map_or(peer, |a: IpAddr| a.to_canonical()),
            false => peer,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        Ok(Self::of(peer.map(|peer| peer.0), &parts.headers))
    }
}

/// Serve `app` on `listener` until the process exits, like `axum::serve` but
/// closing connections that are slow to send a request ([`HEADER_TIMEOUT`]).
/// Every request carries its connection's peer address, as
/// [`ConnectInfo`], which is what [`Caller`] reads.
pub async fn serve(listener: TcpListener, app: Router) -> io::Result<()> {
    serve_with(listener, app, HEADER_TIMEOUT).await
}

/// [`serve`] with the header timeout given, for a service's own tests.
pub(crate) async fn serve_with(
    listener: TcpListener,
    app: Router,
    header_timeout: Duration,
) -> io::Result<()> {
    let app = app.layer(axum::middleware::from_fn(crate::limit::limit));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file descriptors, say: wait for some to close.
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let app = TowerToHyperService::new(app.clone());
        let service = service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            app.call(request)
        });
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

    fn caller(peer: &str, forwarded: &[&str]) -> Caller {
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        Caller::of(Some(peer.parse().unwrap()), &headers)
    }

    fn at(address: &str) -> Caller {
        Caller::at(address.parse().unwrap())
    }

    #[test]
    fn the_caller_is_the_peer_or_what_the_local_proxy_saw() {
        // A direct peer is the caller, whatever it claims to forward.
        assert_eq!(caller("203.0.113.9:4000", &[]), at("203.0.113.9"));
        assert_eq!(
            caller("203.0.113.9:4000", &["198.51.100.1"]),
            at("203.0.113.9")
        );
        // Behind the proxy on this host, the last address it wrote.
        assert_eq!(
            caller("127.0.0.1:4000", &["198.51.100.1"]),
            at("198.51.100.1")
        );
        assert_eq!(
            caller("[::1]:4000", &["10.9.9.9", "10.1.1.1, 198.51.100.7"]),
            at("198.51.100.7")
        );
        // A local caller with no proxy, or a header that names no address.
        assert_eq!(caller("127.0.0.1:4000", &[]), at("127.0.0.1"));
        assert_eq!(caller("127.0.0.1:4000", &["unknown"]), at("127.0.0.1"));
        // An IPv6 caller is its /64; an IPv4 one written as IPv6 is itself.
        assert_eq!(at("2001:db8:1:2:3:4:5:6"), at("2001:db8:1:2::9"));
        assert_ne!(at("2001:db8:1:2::1"), at("2001:db8:1:3::1"));
        assert_eq!(at("::ffff:203.0.113.9"), at("203.0.113.9"));
        assert_eq!(
            caller("[::ffff:127.0.0.1]:1", &["192.0.2.1"]),
            at("192.0.2.1")
        );
        // No peer address: unknown, whatever the headers say.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.1".parse().unwrap());
        assert_eq!(Caller::of(None, &headers), Caller::UNKNOWN);
        assert_ne!(Caller::UNKNOWN, at("127.0.0.1"));
    }

    /// [`serve`] gives every request its peer address, so a handler's
    /// [`Caller`] is the proxy's client for a loopback connection.
    #[tokio::test]
    async fn served_requests_know_their_caller() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/caller",
            get(|caller: Caller| async move { format!("{caller:?}") }),
        );
        tokio::spawn(serve_with(listener, app, TIMEOUT));
        let seen = tokio::task::spawn_blocking(move || {
            let mut conn = TcpStream::connect(addr).unwrap();
            conn.write_all(
                b"GET /caller HTTP/1.1\r\nhost: x\r\nx-forwarded-for: 198.51.100.7\r\n\
                  connection: close\r\n\r\n",
            )
            .unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).unwrap();
            response
        })
        .await
        .unwrap();
        assert!(
            seen.ends_with(&format!("{:?}", at("198.51.100.7"))),
            "{seen}"
        );
    }

    /// A gap too long for one proof is `422` with both lengths in the text;
    /// roots the history lacks stay `404`.
    #[tokio::test]
    async fn a_consistency_proof_too_long_has_its_own_status() {
        let text = |response: Response| async move {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        };
        let too_long = ConsistencyRefusal::TooLong { leaves: 9, max: 4 };
        let (status, body) = text(consistency(Err(too_long), " (try an archive)")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("9 blocks apart") && body.contains("at most 4"));
        let (status, body) = text(consistency(
            Err(ConsistencyRefusal::NoSuchRoots),
            " (try an archive)",
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.ends_with("(try an archive)"), "{body}");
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

    /// Work [`holding`] has begun does not keep its request from being
    /// answered at the deadline, and still finishes. The work says when it
    /// has begun and then waits for the ledger, which the test holds until
    /// it has seen the request yield and time out. Work done in the
    /// request's own task would answer only once the ledger came free: the
    /// holder lets go after ten seconds regardless, so that fails rather
    /// than hangs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn begun_work_does_not_outlast_the_request_deadline() {
        let ledger = Arc::new(std::sync::Mutex::new(0u32));
        let service = Arc::new(tokio::sync::Mutex::new(ledger.clone()));
        let (held_tx, held) = tokio::sync::oneshot::channel();
        let (let_go, held_until) = std::sync::mpsc::channel::<()>();
        let holder = {
            let ledger = ledger.clone();
            std::thread::spawn(move || {
                let _ledger = ledger.lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = held_until.recv_timeout(Duration::from_secs(10));
            })
        };
        held.await.unwrap();

        let (begun_tx, begun) = tokio::sync::oneshot::channel();
        let mut request = Box::pin(holding(&service, move |ledger| {
            begun_tx.send(()).unwrap();
            *ledger.lock().unwrap() += 1;
        }));
        tokio::select! {
            biased;
            _ = begun => {}
            _ = &mut request => panic!("answered only once the ledger came free"),
        }
        let answered = tokio::time::timeout(Duration::from_millis(50), &mut request).await;
        assert!(
            answered.is_err(),
            "the request was not answered at its deadline"
        );
        drop(request);
        assert!(
            service.try_lock().is_err(),
            "the begun work holds the service"
        );

        let_go.send(()).unwrap();
        holder.join().unwrap();
        let _service = service.lock().await;
        assert_eq!(*ledger.lock().unwrap(), 1, "the begun work finished");
    }

    /// A request dropped before its work begins leaves nothing behind. On a
    /// single-threaded runtime nothing else runs until the test yields: the
    /// request is polled once, which spawns its task, and is dropped before
    /// the task has run. The task must neither take the service nor do the
    /// work. Then the same with the service busy, as a request that times
    /// out waiting for it finds it.
    #[tokio::test(flavor = "current_thread")]
    async fn work_not_begun_is_cancelled_with_its_request() {
        let count = Arc::new(std::sync::Mutex::new(0u32));
        let service = Arc::new(tokio::sync::Mutex::new(count.clone()));
        let mut request = Box::pin(holding(&service, |count| *count.lock().unwrap() += 1));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(request.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(polled, "the work had not begun at the first poll");
        drop(request);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(service.try_lock().is_ok(), "the service was not taken");
        assert_eq!(*count.lock().unwrap(), 0, "the work never ran");

        let busy = service.clone().lock_owned().await;
        let request = holding(&service, |count| *count.lock().unwrap() += 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), request)
                .await
                .is_err()
        );
        drop(busy);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(*count.lock().unwrap(), 0, "the work never ran");
    }
}
