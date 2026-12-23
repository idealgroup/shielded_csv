//! Per-caller rate limits in front of every service ([`crate::rpc::serve`]).
//!
//! Each [`Caller`] (an address, an IPv6 address by its `/64`) has a budget
//! for each kind of work a request costs, kept by `governor`'s keyed GCRA
//! limiters, and a request that would overdraw one is answered `429` with
//! `Retry-After` before its handler runs: before a signature check, an fsync,
//! a proof or a place in the publisher's queue. The budgets are set several
//! times above what one wallet does, so that a household or a carrier-grade
//! NAT behind one address is not refused, and far below what the attacks in
//! `load/attacks.sh` need. They bound what one address can do, not what many
//! can: an attacker with many addresses is not stopped here.
//!
//! Submissions are the exception, since each accepted sigil can cost the
//! publisher Bitcoin fees: `POST /tx` also has a slow budget per caller, 20
//! refilled at one every two minutes, and one per network
//! ([`Caller::network`]), 60 refilled at three every two minutes. A script
//! that keeps paying is held to about one payment every two minutes once
//! its burst is spent. They are closer to what people do, so wallets
//! sharing an address or a network can reach them. The answer is a delay:
//! the wallet keeps the refused sigil and sends it again.
//!
//! Not limited: requests with no peer address (a router served without
//! [`crate::rpc::serve`], as tests do), requests from a loopback peer without
//! `X-Forwarded-For` (processes on this host reaching a service directly, or
//! through a local proxy that does not name its client), and requests from
//! this host's own outbound address, exactly (its own processes reaching a
//! service through the public proxy). A host
//! behind NAT reaches the proxy from its NAT's address, which is limited.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::num::NonZeroU32;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::courier::{BACKUP_HEADER, MAX_BACKUP_BYTES, MAX_PROOF_BYTES};
use crate::rpc::Caller;

/// A kind of work a caller has a budget for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Budget {
    /// Unsigned reads: status, lookups, inclusion and non-inclusion.
    Reads,
    /// Range, window and consistency proofs, whose cost grows with history.
    Proofs,
    /// Signed courier reads and deletes, each a signature check.
    SignedReads,
    /// Mailboxes in `POST /list`, each a signature check and a sealed list.
    Listed,
    /// `POST /tx`, over seconds.
    Submits,
    /// `POST /tx` over minutes, from one caller and from one network.
    SubmitsSustained,
    SubmitsNetwork,
    /// Every other write: courier posts, backups, bridge and faucet calls.
    Writes,
    /// KiB a caller stores at the courier, posts and backups.
    Stored,
    /// Posts to one mailbox, over minutes and over a day.
    Mailbox,
    MailboxDay,
}

impl Budget {
    /// Every budget, in declaration order: [`LIMITERS`]' order.
    const ALL: [Budget; 11] = [
        Budget::Reads,
        Budget::Proofs,
        Budget::SignedReads,
        Budget::Listed,
        Budget::Submits,
        Budget::SubmitsSustained,
        Budget::SubmitsNetwork,
        Budget::Writes,
        Budget::Stored,
        Budget::Mailbox,
        Budget::MailboxDay,
    ];

    /// Its burst, refilled at a rate per second.
    fn rate(self) -> (u32, f64) {
        match self {
            Budget::Reads => (400, 100.0),
            Budget::Proofs => (20, 4.0),
            Budget::SignedReads => (200, 30.0),
            Budget::Listed => (512, 64.0),
            Budget::Submits => (20, 2.0),
            Budget::SubmitsSustained => (20, 1.0 / 120.0),
            Budget::SubmitsNetwork => (60, 3.0 / 120.0),
            Budget::Writes => (30, 2.0),
            // 32 MiB, refilled in an hour.
            Budget::Stored => (32 * 1024, 32.0 * 1024.0 / 3600.0),
            Budget::Mailbox => (8, 1.0 / 5.0),
            Budget::MailboxDay => (32, 32.0 / 86400.0),
        }
    }

    /// [`Self::rate`] as `governor` takes it.
    fn quota(self) -> Quota {
        let (burst, per_second) = self.rate();
        Quota::with_period(Duration::from_secs_f64(1.0 / per_second))
            .expect("a positive period")
            .allow_burst(NonZeroU32::new(burst).expect("a positive burst"))
    }

    /// Who `caller`'s requests are counted against.
    fn payer(self, caller: Caller) -> Caller {
        match self {
            Budget::SubmitsNetwork => caller.network(),
            _ => caller,
        }
    }
}

/// What a request spends: an amount of a budget, kept per caller, per
/// caller and mailbox for the mailbox budgets, or per network for
/// [`Budget::SubmitsNetwork`].
type Cost = (Budget, Option<[u8; 32]>, u32);

type Limiter = DefaultKeyedRateLimiter<(Caller, Option<[u8; 32]>)>;

/// A limiter per budget, indexed by it.
static LIMITERS: LazyLock<[Limiter; 11]> =
    LazyLock::new(|| Budget::ALL.map(|budget| RateLimiter::keyed(budget.quota())));

/// Spend `cost` for `caller`; the seconds to wait if its budget is spent. An
/// amount above the budget's burst is charged the burst: it goes through
/// once the budget is full.
fn spend(caller: Caller, (budget, mailbox, amount): Cost) -> Result<(), u64> {
    let amount = NonZeroU32::new(amount.max(1)).expect("at least 1");
    match LIMITERS[budget as usize].check_key_n(&(budget.payer(caller), mailbox), amount) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(not_until)) => Err(not_until
            .wait_time_from(DefaultClock::default().now())
            .as_secs()
            + 1),
        Err(capacity) => spend(caller, (budget, mailbox, capacity.0)),
    }
}

/// The largest request body a refusal reads, to keep its connection, and
/// the longest it waits for it.
const DRAIN_BYTES: usize = 64 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(5);
/// Requests limited so far, to sweep the limiters every so often.
static SEEN: AtomicU64 = AtomicU64::new(0);

/// This host's outbound addresses: what its own processes appear as when
/// they reach a service through the public proxy. Found by routing a UDP
/// socket, which sends nothing.
static OWN: LazyLock<Vec<IpAddr>> = LazyLock::new(|| {
    [
        ("0.0.0.0:0", "198.51.100.1:9"),
        ("[::]:0", "[2001:db8::1]:9"),
    ]
    .into_iter()
    .filter_map(|(local, remote)| {
        let socket = UdpSocket::bind(local).ok()?;
        socket.connect(remote).ok()?;
        Some(socket.local_addr().ok()?.ip().to_canonical())
    })
    .collect()
});

/// Who a request is counted against, or `None` if it is not limited.
fn caller(peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<Caller> {
    let peer = peer?;
    if peer.ip().to_canonical().is_loopback() && !headers.contains_key("x-forwarded-for") {
        return None;
    }
    let address = Caller::address(peer, headers);
    (!OWN.contains(&address)).then(|| Caller::at(address))
}

/// The mailbox a path segment names, percent-decoded as the courier's route
/// decodes it.
fn mailbox(segment: &str) -> Option<[u8; 32]> {
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .ok()?;
    let mut id = [0u8; 32];
    hex::decode_to_slice(decoded.as_bytes(), &mut id).ok()?;
    Some(id)
}

/// A request body's length, `None` if unknown: hyper reads a chunked body
/// even when a `Content-Length` comes before its `Transfer-Encoding`, so
/// `costs` charges such a body as the largest its endpoint accepts.
fn length(headers: &HeaderMap) -> Option<u64> {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return None;
    }
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
}

/// What a request costs, by its method, path (as the service receives it)
/// and headers. A body of unknown length is charged as the largest its
/// endpoint accepts.
fn costs(method: &Method, path: &str, headers: &HeaderMap) -> Vec<Cost> {
    let length = length(headers);
    // In KiB, at least the 4 KiB the courier charges an entry. A body of
    // unknown length is charged as the largest the endpoint takes, which
    // the courier's body limit holds it to.
    let stored = |largest: usize| {
        let bytes = length.unwrap_or(largest as u64);
        bytes.div_ceil(1024).clamp(4, u32::MAX.into()) as u32
    };
    let signed = headers
        .get(header::AUTHORIZATION)
        .is_some_and(|v| v.as_bytes().starts_with(b"Mailbox "));
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let proof = segments
        .iter()
        .any(|s| matches!(*s, "non-inclusion-range" | "consistency-roots" | "window"));
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    match (method, segments.as_slice()) {
        // The slow budgets first, so that `Retry-After` is their wait even
        // for a caller that is also over the short one. The caller's before
        // its network's: a caller past its own spends nothing its
        // neighbours could use.
        (&Method::POST, ["tx"]) => vec![
            (Budget::SubmitsSustained, None, 1),
            (Budget::SubmitsNetwork, None, 1),
            (Budget::Submits, None, 1),
        ],
        // The faucet's names service: a key is read from memory, and a tip
        // to 25 handles asks one for each besides a lookup, a write since
        // it hands out one of the handle's addresses.
        (&Method::POST, ["names", "key"]) => vec![(Budget::Reads, None, 1)],
        // The faucet's sign-ins: each starts or finishes a login, which the
        // faucet holds (10,000 at most, the oldest dropped). Its `GET`
        // routes serve `HEAD` too, which runs the same handler.
        (&Method::GET | &Method::HEAD, ["login" | "callback", _] | ["names", "login", _]) => {
            vec![(Budget::Writes, None, 1)]
        }
        // A time, then 128 bytes per mailbox.
        (&Method::POST, ["list"]) => {
            let listed = length.map_or(256, |l| l.saturating_sub(8) / 128);
            vec![(Budget::Listed, None, listed.clamp(1, 256) as u32)]
        }
        (&Method::PUT, ["backup", _]) => {
            vec![
                (Budget::Writes, None, 1),
                (
                    Budget::Stored,
                    None,
                    stored(BACKUP_HEADER + MAX_BACKUP_BYTES),
                ),
            ]
        }
        // The caller's own budgets first, so that a refused post makes no
        // entry for its mailbox: one per mailbox would let a caller fill
        // the limiters' memory by naming new mailboxes.
        (&Method::POST, [segment]) => match mailbox(segment) {
            Some(id) => vec![
                (Budget::Writes, None, 1),
                (Budget::Stored, None, stored(MAX_PROOF_BYTES)),
                (Budget::Mailbox, Some(id), 1),
                (Budget::MailboxDay, Some(id), 1),
            ],
            None => vec![(Budget::Writes, None, 1)],
        },
        _ if proof => vec![(Budget::Proofs, None, 1)],
        // Signed courier reads and deletes; the header moves nothing else.
        (&Method::GET | &Method::DELETE, _) if signed => vec![(Budget::SignedReads, None, 1)],
        _ if read => vec![(Budget::Reads, None, 1)],
        _ => vec![(Budget::Writes, None, 1)],
    }
}

/// The middleware: charge the request to its caller or answer `429`. The
/// budgets are spent in turn, so a request refused by a later one has spent
/// the earlier: a refused request is not free either.
pub async fn limit(request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let Some(caller) = caller(peer, request.headers()) else {
        return next.run(request).await;
    };
    // Forget callers whose budgets are full again, every so often.
    if SEEN.fetch_add(1, Ordering::Relaxed).is_multiple_of(10_000) {
        LIMITERS.iter().for_each(Limiter::retain_recent);
    }
    let costs = costs(request.method(), request.uri().path(), request.headers());
    let Some(wait) = costs.into_iter().find_map(|cost| spend(caller, cost).err()) else {
        return next.run(request).await;
    };
    // Answered here, outside the routers' CORS layers, so a browser could
    // not read the refusal without these.
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (header::RETRY_AFTER, wait.to_string()),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".into()),
            (header::ACCESS_CONTROL_EXPOSE_HEADERS, "retry-after".into()),
        ],
        format!("rate limited: too many requests from this address or network; retry in {wait} s"),
    )
        .into_response();
    // A connection whose request body is left unread cannot serve another
    // request, and a proxy that is not told so hands it to the next request,
    // someone else's, which then fails. Closing every one instead makes the
    // proxy open a connection per refusal, which at thousands a second runs
    // it out of ports. So a small body is read and dropped, and the
    // connection is closed only for a large or unknown one, or one that does
    // not arrive in time (the routers' own timeouts are inside this).
    let headers = request.headers();
    let drained = match length(headers) {
        Some(length) if length <= DRAIN_BYTES as u64 => tokio::time::timeout(
            DRAIN_TIME,
            axum::body::to_bytes(request.into_body(), DRAIN_BYTES),
        )
        .await
        .is_ok_and(|read| read.is_ok()),
        None => !headers.contains_key(header::TRANSFER_ENCODING),
        Some(_) => false,
    };
    if !drained {
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;

    fn caller(n: u8) -> Caller {
        Caller::at(IpAddr::from([203, 0, 113, n]))
    }

    #[test]
    fn a_budget_refuses_past_its_burst_per_caller() {
        for _ in 0..20 {
            spend(caller(1), (Budget::Submits, None, 1)).unwrap();
        }
        assert!(spend(caller(1), (Budget::Submits, None, 1)).is_err());
        // Another caller has its own budget.
        spend(caller(2), (Budget::Submits, None, 1)).unwrap();
        // An amount above the burst is charged the burst.
        spend(caller(3), (Budget::Listed, None, 10_000)).unwrap();
        assert!(spend(caller(3), (Budget::Listed, None, 1)).is_err());
    }

    /// `POST /tx` from `address`, charged as the middleware does.
    fn submit(address: &str) -> Result<(), u64> {
        let caller = Caller::at(address.parse().unwrap());
        costs(&Method::POST, "/tx", &HeaderMap::new())
            .into_iter()
            .try_for_each(|cost| spend(caller, cost))
    }

    #[test]
    fn submissions_are_held_to_a_slow_budget_per_caller() {
        for _ in 0..20 {
            submit("192.0.2.1").unwrap();
        }
        // Refused with the slow budget's wait however often it asks, past
        // the short budget too.
        for _ in 0..30 {
            let wait = submit("192.0.2.1").unwrap_err();
            assert!((110..=121).contains(&wait), "{wait}");
        }
        // Its refused requests spent nothing of its network's 60.
        for address in ["192.0.2.2", "192.0.2.3"] {
            for _ in 0..20 {
                submit(address).unwrap();
            }
        }
    }

    #[test]
    fn submissions_from_one_network_share_a_slow_budget() {
        for (network, elsewhere) in [
            (
                ["100.64.1.1", "100.64.1.2", "100.64.1.3", "100.64.1.4"],
                "100.64.2.1",
            ),
            (
                [
                    "2001:db8:1:1::1",
                    "2001:db8:1:2::1",
                    "2001:db8:1:3::1",
                    "2001:db8:1:4::1",
                ],
                "2001:db8:2:1::1",
            ),
        ] {
            for address in &network[..3] {
                for _ in 0..20 {
                    submit(address).unwrap();
                }
            }
            let wait = submit(network[3]).unwrap_err();
            assert!((30..=41).contains(&wait), "{wait}");
            submit(elsewhere).unwrap();
        }
    }

    /// The faucet and other services on this host pay the publisher over
    /// loopback, as many as they like.
    #[tokio::test]
    async fn local_submissions_have_no_budget() {
        use axum::Router;
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/tx", post(|| async { "ok" }));
        tokio::spawn(crate::rpc::serve(listener, app));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = b"POST /tx HTTP/1.1\r\nHost: t\r\nContent-Length: 4\r\n\r\nbody";
        for _ in 0..80 {
            let head = exchange(&mut stream, request).await;
            assert!(head.starts_with("http/1.1 200"), "{head}");
        }
    }

    #[test]
    fn slow_budgets_refill_at_their_rate() {
        use governor::clock::FakeRelativeClock;
        for (budget, burst, period) in [
            (Budget::SubmitsSustained, 20, 120),
            (Budget::SubmitsNetwork, 60, 40),
        ] {
            let clock = FakeRelativeClock::default();
            let limiter = RateLimiter::direct_with_clock(budget.quota(), clock.clone());
            for _ in 0..burst {
                limiter.check().unwrap();
            }
            for _ in 0..3 {
                limiter.check().unwrap_err();
                clock.advance(Duration::from_secs(period - 1));
                limiter.check().unwrap_err();
                clock.advance(Duration::from_secs(1));
                limiter.check().unwrap();
            }
        }
    }

    #[test]
    fn shared_public_writes_stay_limited_independently_of_local_deliveries() {
        let peer = Some("127.0.0.1:9510".parse().unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, 4096.into());
        let backup = format!("/backup/{}", "cd".repeat(32));
        let charge = |headers: &HeaderMap| {
            if let Some(caller) = super::caller(peer, headers) {
                for cost in costs(&Method::PUT, &backup, headers) {
                    spend(caller, cost)?;
                }
            }
            Ok::<_, u64>(())
        };
        let mut forwarded = headers.clone();
        forwarded.insert("x-forwarded-for", "203.0.113.87".parse().unwrap());
        for _ in 0..30 {
            charge(&forwarded).unwrap();
        }
        assert!(charge(&forwarded).is_err());
        assert_eq!(super::caller(peer, &headers), None);
        forwarded.insert("x-forwarded-for", "203.0.113.88".parse().unwrap());
        charge(&forwarded).unwrap();
    }

    #[test]
    fn a_mailbox_takes_few_posts_from_one_caller() {
        let post = |n, id| spend(caller(n), (Budget::Mailbox, Some([id; 32]), 1));
        for _ in 0..8 {
            post(4, 7).unwrap();
        }
        assert!(post(4, 7).is_err());
        post(4, 8).unwrap();
        post(5, 7).unwrap();
    }

    #[test]
    fn requests_are_charged_by_kind() {
        let mut headers = HeaderMap::new();
        let id = "ab".repeat(32);
        assert_eq!(
            costs(&Method::POST, "/tx", &headers),
            vec![
                (Budget::SubmitsSustained, None, 1),
                (Budget::SubmitsNetwork, None, 1),
                (Budget::Submits, None, 1),
            ]
        );
        assert_eq!(
            costs(&Method::GET, "/status", &headers),
            vec![(Budget::Reads, None, 1)]
        );
        let range = format!("/non-inclusion-range/{id}/{id}");
        assert_eq!(
            costs(&Method::GET, &range, &headers),
            vec![(Budget::Proofs, None, 1)]
        );
        assert_eq!(
            costs(&Method::GET, &format!("/window/{id}/3/{id}"), &headers),
            vec![(Budget::Proofs, None, 1)]
        );
        assert_eq!(
            costs(&Method::GET, &format!("/list/{id}/3"), &headers),
            vec![(Budget::Reads, None, 1)]
        );
        headers.insert(header::CONTENT_LENGTH, (8 + 128 * 256).into());
        assert_eq!(
            costs(&Method::POST, "/list", &headers),
            vec![(Budget::Listed, None, 256)]
        );
        headers.insert(header::CONTENT_LENGTH, 1000.into());
        let post = vec![
            (Budget::Writes, None, 1),
            (Budget::Stored, None, 4),
            (Budget::Mailbox, Some([0xab; 32]), 1),
            (Budget::MailboxDay, Some([0xab; 32]), 1),
        ];
        assert_eq!(costs(&Method::POST, &format!("/{id}"), &headers), post);
        // A percent-encoded mailbox is the same mailbox to the courier.
        let encoded = format!("/%61{}", &id[1..]);
        assert_eq!(costs(&Method::POST, &encoded, &headers), post);
        assert_eq!(
            costs(&Method::OPTIONS, &format!("/{id}"), &headers),
            vec![(Budget::Reads, None, 1)]
        );
        headers.insert(header::AUTHORIZATION, "Mailbox 00".parse().unwrap());
        let read = costs(&Method::GET, &format!("/{id}"), &headers);
        assert_eq!(read, vec![(Budget::SignedReads, None, 1)]);
        // The header buys no other budget.
        assert_eq!(
            costs(&Method::GET, &range, &headers),
            vec![(Budget::Proofs, None, 1)]
        );
        assert_eq!(
            costs(&Method::POST, "/claim", &headers),
            vec![(Budget::Writes, None, 1)]
        );
        assert_eq!(
            costs(&Method::POST, "/names/key", &headers),
            vec![(Budget::Reads, None, 1)]
        );
        assert_eq!(
            costs(&Method::POST, "/names/lookup", &headers),
            vec![(Budget::Writes, None, 1)]
        );
        for login in ["/login/x", "/callback/x", "/names/login/x"] {
            for method in [Method::GET, Method::HEAD] {
                assert_eq!(
                    costs(&method, login, &headers),
                    vec![(Budget::Writes, None, 1)]
                );
            }
        }
        // A chunked body is charged as the largest its endpoint takes,
        // whatever its length says.
        headers.remove(header::AUTHORIZATION);
        headers.insert(header::TRANSFER_ENCODING, "chunked".parse().unwrap());
        assert_eq!(
            costs(&Method::POST, "/list", &headers),
            vec![(Budget::Listed, None, 256)]
        );
        assert_eq!(
            costs(&Method::POST, &format!("/{id}"), &headers)[1],
            (Budget::Stored, None, 512)
        );
        assert_eq!(
            costs(&Method::PUT, &format!("/backup/{id}"), &headers)[1],
            (Budget::Stored, None, 1025)
        );
    }

    /// One request on `stream`, its response's head lowercased.
    async fn exchange(stream: &mut tokio::net::TcpStream, request: &[u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream.write_all(request).await.unwrap();
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            response.push(byte[0]);
        }
        let head = String::from_utf8(response).unwrap().to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .map_or(0, |l| l.trim().parse().unwrap());
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        head
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_connection_unless_the_body_is_large() {
        use axum::Router;
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/tx", post(|| async { "ok" }));
        tokio::spawn(crate::rpc::serve(listener, app));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        // An address of this test's own: the limiters are the process's.
        let small = b"POST /tx HTTP/1.1\r\nHost: t\r\nX-Forwarded-For: 198.51.100.77\r\n\
                      Content-Length: 4\r\n\r\nbody";
        for _ in 0..20 {
            assert!(
                exchange(&mut stream, small)
                    .await
                    .starts_with("http/1.1 200")
            );
        }
        let refused = exchange(&mut stream, small).await;
        assert!(refused.starts_with("http/1.1 429"), "{refused}");
        // The slow budget's wait, a refill every two minutes.
        let wait: u64 = refused
            .lines()
            .find_map(|l| l.strip_prefix("retry-after: "))
            .and_then(|l| l.trim().parse().ok())
            .unwrap();
        assert!((110..=121).contains(&wait), "{refused}");
        assert!(!refused.contains("connection: close"), "{refused}");
        // The same connection serves the next request.
        assert!(
            exchange(&mut stream, small)
                .await
                .starts_with("http/1.1 429")
        );
        let large = b"POST /tx HTTP/1.1\r\nHost: t\r\nX-Forwarded-For: 198.51.100.77\r\n\
                      Content-Length: 1000000\r\n\r\n";
        let refused = exchange(&mut stream, large).await;
        assert!(refused.contains("connection: close"), "{refused}");
        // A small body that never arrives does not hold the connection.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stalled = b"POST /tx HTTP/1.1\r\nHost: t\r\nX-Forwarded-For: 198.51.100.77\r\n\
                        Content-Length: 1000\r\n\r\n";
        let refused = exchange(&mut stream, stalled).await;
        assert!(refused.contains("connection: close"), "{refused}");
    }

    #[test]
    fn local_requests_are_not_limited() {
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let mut forwarded = HeaderMap::new();
        forwarded.insert("x-forwarded-for", "203.0.113.7".parse().unwrap());
        assert_eq!(super::caller(None, &HeaderMap::new()), None);
        assert_eq!(super::caller(Some(loopback), &HeaderMap::new()), None);
        assert_eq!(super::caller(Some(loopback), &forwarded), Some(caller(7)));
        assert_eq!(super::caller(Some(remote), &forwarded), Some(caller(9)));
    }
}
