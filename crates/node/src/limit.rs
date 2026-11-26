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
//! Not limited: requests with no peer address (a router served without
//! [`crate::rpc::serve`], as tests do), requests from a loopback peer without
//! `X-Forwarded-For` (processes on this host reaching a service directly, or
//! through a local proxy that does not name its client), and requests from
//! this host's own outbound address, exactly (its own processes reaching a
//! service through the public proxy, as the faucet does the courier). A host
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

use crate::rpc::Caller;

/// A kind of work a caller has a budget for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Budget {
    /// Unsigned reads: status, lookups, inclusion and non-inclusion.
    Reads,
    /// Range and consistency proofs, whose cost grows with history.
    Proofs,
    /// Signed courier reads and deletes, each a signature check.
    SignedReads,
    /// Mailboxes in `POST /list`, each a signature check and a sealed list.
    Listed,
    /// `POST /tx`.
    Submits,
    /// Every other write: courier posts, backups, bridge and faucet calls.
    Writes,
    /// KiB a caller stores at the courier, posts and backups.
    Stored,
    /// Posts to one mailbox, over minutes and over a day.
    Mailbox([u8; 32]),
    MailboxDay([u8; 32]),
}

/// A quota of `burst` cells, refilled at `per_second`.
fn quota(burst: u32, per_second: f64) -> Quota {
    Quota::with_period(Duration::from_secs_f64(1.0 / per_second))
        .expect("a positive period")
        .allow_burst(NonZeroU32::new(burst).expect("a positive burst"))
}

struct Limiters {
    reads: DefaultKeyedRateLimiter<Caller>,
    proofs: DefaultKeyedRateLimiter<Caller>,
    signed_reads: DefaultKeyedRateLimiter<Caller>,
    listed: DefaultKeyedRateLimiter<Caller>,
    submits: DefaultKeyedRateLimiter<Caller>,
    writes: DefaultKeyedRateLimiter<Caller>,
    stored: DefaultKeyedRateLimiter<Caller>,
    mailbox: DefaultKeyedRateLimiter<(Caller, [u8; 32])>,
    mailbox_day: DefaultKeyedRateLimiter<(Caller, [u8; 32])>,
}

impl Limiters {
    fn new() -> Self {
        Limiters {
            reads: RateLimiter::keyed(quota(400, 100.0)),
            proofs: RateLimiter::keyed(quota(20, 4.0)),
            signed_reads: RateLimiter::keyed(quota(200, 30.0)),
            listed: RateLimiter::keyed(quota(512, 64.0)),
            submits: RateLimiter::keyed(quota(20, 2.0)),
            writes: RateLimiter::keyed(quota(30, 2.0)),
            // 32 MiB, refilled in an hour.
            stored: RateLimiter::keyed(quota(32 * 1024, 32.0 * 1024.0 / 3600.0)),
            mailbox: RateLimiter::keyed(quota(8, 1.0 / 5.0)),
            mailbox_day: RateLimiter::keyed(quota(32, 32.0 / 86400.0)),
        }
    }

    /// Spend `cost` of `budget` for `caller`; the seconds to wait if it is
    /// spent. A cost above the budget's burst is charged the burst: it goes
    /// through once the budget is full.
    fn spend(&self, caller: Caller, budget: Budget, cost: u32) -> Result<(), u64> {
        let cost = NonZeroU32::new(cost.max(1)).expect("at least 1");
        let checked = match budget {
            Budget::Reads => self.reads.check_key_n(&caller, cost),
            Budget::Proofs => self.proofs.check_key_n(&caller, cost),
            Budget::SignedReads => self.signed_reads.check_key_n(&caller, cost),
            Budget::Listed => self.listed.check_key_n(&caller, cost),
            Budget::Submits => self.submits.check_key_n(&caller, cost),
            Budget::Writes => self.writes.check_key_n(&caller, cost),
            Budget::Stored => self.stored.check_key_n(&caller, cost),
            Budget::Mailbox(id) => self.mailbox.check_key_n(&(caller, id), cost),
            Budget::MailboxDay(id) => self.mailbox_day.check_key_n(&(caller, id), cost),
        };
        match checked {
            Ok(Ok(())) => Ok(()),
            Ok(Err(not_until)) => Err(not_until
                .wait_time_from(DefaultClock::default().now())
                .as_secs()
                + 1),
            Err(capacity) => self.spend(caller, budget, capacity.0),
        }
    }

    /// Forget callers whose budgets are full again.
    fn retain_recent(&self) {
        self.reads.retain_recent();
        self.proofs.retain_recent();
        self.signed_reads.retain_recent();
        self.listed.retain_recent();
        self.submits.retain_recent();
        self.writes.retain_recent();
        self.stored.retain_recent();
        self.mailbox.retain_recent();
        self.mailbox_day.retain_recent();
    }
}

static LIMITERS: LazyLock<Limiters> = LazyLock::new(Limiters::new);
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

/// What a request costs, by its method, path (as the service receives it)
/// and headers. A body of unknown length is charged as the largest.
fn costs(method: &Method, path: &str, headers: &HeaderMap) -> Vec<(Budget, u32)> {
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    // In KiB, at least the 4 KiB the courier charges an entry.
    let stored = length.map_or(u32::MAX, |l| {
        l.div_ceil(1024).clamp(4, u32::MAX.into()) as u32
    });
    let signed = headers
        .get(header::AUTHORIZATION)
        .is_some_and(|v| v.as_bytes().starts_with(b"Mailbox "));
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let proof = segments
        .iter()
        .any(|s| *s == "non-inclusion-range" || *s == "consistency-roots");
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    match (method, segments.as_slice()) {
        (&Method::POST, ["tx"]) => vec![(Budget::Submits, 1)],
        // A time, then 128 bytes per mailbox.
        (&Method::POST, ["list"]) => {
            let listed = length.map_or(256, |l| l.saturating_sub(8) / 128);
            vec![(Budget::Listed, listed.clamp(1, 256) as u32)]
        }
        (&Method::PUT, ["backup", _]) => vec![(Budget::Writes, 1), (Budget::Stored, stored)],
        // The caller's own budgets first, so that a refused post makes no
        // entry for its mailbox: one per mailbox would let a caller fill
        // the limiters' memory by naming new mailboxes.
        (&Method::POST, [segment]) => match mailbox(segment) {
            Some(id) => vec![
                (Budget::Writes, 1),
                (Budget::Stored, stored),
                (Budget::Mailbox(id), 1),
                (Budget::MailboxDay(id), 1),
            ],
            None => vec![(Budget::Writes, 1)],
        },
        _ if proof => vec![(Budget::Proofs, 1)],
        // Signed courier reads and deletes; the header moves nothing else.
        (&Method::GET | &Method::DELETE, _) if signed => vec![(Budget::SignedReads, 1)],
        _ if read => vec![(Budget::Reads, 1)],
        _ => vec![(Budget::Writes, 1)],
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
    if SEEN.fetch_add(1, Ordering::Relaxed).is_multiple_of(10_000) {
        LIMITERS.retain_recent();
    }
    let costs = costs(request.method(), request.uri().path(), request.headers());
    let Some(wait) = costs
        .into_iter()
        .find_map(|(budget, cost)| LIMITERS.spend(caller, budget, cost).err())
    else {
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
        format!("rate limited: too many requests from this address; retry in {wait} s"),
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
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    let drained = match length {
        Some(length) if length <= DRAIN_BYTES => tokio::time::timeout(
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
        let limiters = Limiters::new();
        for _ in 0..20 {
            limiters.spend(caller(1), Budget::Submits, 1).unwrap();
        }
        assert!(limiters.spend(caller(1), Budget::Submits, 1).is_err());
        // Another caller has its own budget.
        limiters.spend(caller(2), Budget::Submits, 1).unwrap();
        // A cost above the burst is charged the burst.
        limiters.spend(caller(3), Budget::Listed, 10_000).unwrap();
        assert!(limiters.spend(caller(3), Budget::Listed, 1).is_err());
    }

    #[test]
    fn a_mailbox_takes_few_posts_from_one_caller() {
        let limiters = Limiters::new();
        for _ in 0..8 {
            limiters
                .spend(caller(1), Budget::Mailbox([7; 32]), 1)
                .unwrap();
        }
        assert!(
            limiters
                .spend(caller(1), Budget::Mailbox([7; 32]), 1)
                .is_err()
        );
        limiters
            .spend(caller(1), Budget::Mailbox([8; 32]), 1)
            .unwrap();
        limiters
            .spend(caller(2), Budget::Mailbox([7; 32]), 1)
            .unwrap();
    }

    #[test]
    fn requests_are_charged_by_kind() {
        let mut headers = HeaderMap::new();
        let id = "ab".repeat(32);
        assert_eq!(
            costs(&Method::POST, "/tx", &headers),
            vec![(Budget::Submits, 1)]
        );
        assert_eq!(
            costs(&Method::GET, "/status", &headers),
            vec![(Budget::Reads, 1)]
        );
        let range = format!("/non-inclusion-range/{id}/{id}");
        assert_eq!(
            costs(&Method::GET, &range, &headers),
            vec![(Budget::Proofs, 1)]
        );
        headers.insert(header::CONTENT_LENGTH, (8 + 128 * 256).into());
        assert_eq!(
            costs(&Method::POST, "/list", &headers),
            vec![(Budget::Listed, 256)]
        );
        headers.insert(header::CONTENT_LENGTH, 1000.into());
        let post = vec![
            (Budget::Writes, 1),
            (Budget::Stored, 4),
            (Budget::Mailbox([0xab; 32]), 1),
            (Budget::MailboxDay([0xab; 32]), 1),
        ];
        assert_eq!(costs(&Method::POST, &format!("/{id}"), &headers), post);
        // A percent-encoded mailbox is the same mailbox to the courier.
        let encoded = format!("/%61{}", &id[1..]);
        assert_eq!(costs(&Method::POST, &encoded, &headers), post);
        assert_eq!(
            costs(&Method::OPTIONS, &format!("/{id}"), &headers),
            vec![(Budget::Reads, 1)]
        );
        headers.insert(header::AUTHORIZATION, "Mailbox 00".parse().unwrap());
        let read = costs(&Method::GET, &format!("/{id}"), &headers);
        assert_eq!(read, vec![(Budget::SignedReads, 1)]);
        // The header buys no other budget.
        assert_eq!(
            costs(&Method::GET, &range, &headers),
            vec![(Budget::Proofs, 1)]
        );
        assert_eq!(
            costs(&Method::POST, "/claim", &headers),
            vec![(Budget::Writes, 1)]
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
        assert!(refused.contains("retry-after: "));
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
