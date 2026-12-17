//! The routing fee cap `POST /fee-quote` answers: the cheapest of the ways
//! the service's node could reach an invoice's payee, from read-only graph
//! estimates and the invoice's own route hints.
//!
//! A payee connected only by a private channel is not in the public graph,
//! so a graph estimate to it finds no route, although the payment itself
//! (sent with the invoice, whose route hints LND uses) reaches it. Each hint
//! names the node it starts at and the fees of its hops; the graph estimate
//! to that node plus those fees is what the payment over the hint costs.

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use shielded_csv_core::lightning::{InvoiceRouteHop, LightningInvoiceInfo};

/// Most route hints of an invoice a quote tries, in invoice order: each costs
/// one more graph estimate of the node, and the quote is a public request.
/// A payee's wallet gives one or a few (one per private channel or LSP); an
/// invoice can carry dozens.
pub const MAX_QUOTED_HINTS: usize = 3;

/// Most hops a route hint may have to be tried: a hint is a private channel
/// into the payee, at times behind one or two more. A longer one is skipped.
pub const MAX_HINT_HOPS: usize = 3;

/// The fees, in millisatoshis, that the hops of a route hint charge for
/// `amount_msat` to arrive at the payee. Computed backwards from the payee:
/// each hop charges its base fee plus its proportional fee on the amount it
/// forwards, which the hop before it forwards on top. The proportional fee is
/// BOLT 7's integer division, rounded down as the hop itself computes it:
/// rounding up would quote a millisatoshi more than the hop charges, which
/// the final rounding to whole sats can turn into a sat over a fee limit the
/// payment fits. `None` on overflow.
pub fn hint_fees_msat(hops: &[InvoiceRouteHop], amount_msat: u64) -> Option<u64> {
    let mut forwarded = amount_msat;
    for hop in hops.iter().rev() {
        let proportional =
            u128::from(forwarded) * u128::from(hop.proportional_millionths) / 1_000_000;
        let fee = u64::try_from(proportional)
            .ok()?
            .checked_add(u64::from(hop.base_msat))?;
        forwarded = forwarded.checked_add(fee)?;
    }
    forwarded.checked_sub(amount_msat)
}

/// The routing fee cap, in whole sats, for `amount_sats` to arrive at the
/// payee of `info`: the cheapest candidate that has a route, rounded up once.
///
/// The candidates are the graph estimate to the payee itself, and for each
/// of the first [`MAX_QUOTED_HINTS`] route hints of at most [`MAX_HINT_HOPS`]
/// hops, the graph estimate to the hint's first hop's source, for the amount
/// that must arrive there (the amount plus the hint's fees, rounded up to
/// whole sats), plus the hint's fees ([`hint_fees_msat`]). A hint that starts
/// at the service's own node (`own_node`, hex) needs no estimate, and its
/// first hop is the node's own channel, over which it pays itself no
/// forwarding fee: it costs the fees of the hint's later hops alone, nothing
/// for a one-hop hint. `estimate(dest, sats)` is the node's graph estimate
/// in millisatoshis ([`super::Payments::estimate_fee_msat`]); the estimates
/// are asked at once. A candidate without a route is passed over; if none has
/// one, the quote fails with the payee's own estimate's error.
pub async fn route_fee_cap<F, Fut>(
    info: &LightningInvoiceInfo,
    amount_sats: u64,
    own_node: &str,
    estimate: F,
) -> anyhow::Result<u64>
where
    F: Fn([u8; 33], u64) -> Fut,
    Fut: Future<Output = anyhow::Result<u64>>,
{
    let amount_msat = amount_sats
        .checked_mul(1_000)
        .ok_or_else(|| anyhow::anyhow!("the Lightning amount overflows"))?;
    let own = |key: &[u8; 33]| hex::encode(key).eq_ignore_ascii_case(own_node);
    let mut best: Option<u64> = None;
    let mut estimates = vec![estimate(info.payee, amount_sats)];
    let mut extra = vec![0];
    let hints = info
        .route_hints
        .iter()
        .filter(|hint| !hint.hops.is_empty() && hint.hops.len() <= MAX_HINT_HOPS)
        .take(MAX_QUOTED_HINTS);
    for hint in hints {
        let entry = hint.hops[0].source;
        if own(&entry) {
            if let Some(fees) = hint_fees_msat(&hint.hops[1..], amount_msat) {
                best = Some(best.map_or(fees, |best| best.min(fees)));
            }
            continue;
        }
        let Some(fees) = hint_fees_msat(&hint.hops, amount_msat) else {
            continue;
        };
        let Some(arriving) = amount_msat.checked_add(fees) else {
            continue;
        };
        estimates.push(estimate(entry, arriving.div_ceil(1_000)));
        extra.push(fees);
    }
    let mut payee_error = None;
    for (i, (estimated, fees)) in join_all(estimates).await.into_iter().zip(extra).enumerate() {
        match estimated {
            Ok(fee) => {
                if let Some(total) = fee.checked_add(fees) {
                    best = Some(best.map_or(total, |best| best.min(total)));
                }
            }
            Err(e) if i == 0 => payee_error = Some(e),
            Err(_) => {}
        }
    }
    match best {
        Some(msat) => Ok(msat.div_ceil(1_000)),
        None => Err(payee_error.unwrap_or_else(|| anyhow::anyhow!("No Lightning route available"))),
    }
}

/// Run `futures` concurrently, returning their outputs in order.
async fn join_all<Fut: Future>(futures: Vec<Fut>) -> Vec<Fut::Output> {
    let mut futures: Vec<Pin<Box<Fut>>> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<Fut::Output>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *output = Some(value),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shielded_csv_core::lightning::InvoiceRouteHint;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn key(i: u8) -> [u8; 33] {
        let mut key = [i; 33];
        key[0] = 2;
        key
    }

    fn hop(i: u8, base_msat: u32, proportional_millionths: u32) -> InvoiceRouteHop {
        InvoiceRouteHop {
            source: key(i),
            base_msat,
            proportional_millionths,
        }
    }

    fn info(hints: Vec<Vec<InvoiceRouteHop>>) -> LightningInvoiceInfo {
        LightningInvoiceInfo {
            payee: key(9),
            payment_hash: [0; 32],
            expires_at: 0,
            invoice: String::new(),
            amount_msat: None,
            description_hash: None,
            route_hints: hints
                .into_iter()
                .map(|hops| InvoiceRouteHint { hops })
                .collect(),
        }
    }

    /// A node graph that knows a route, at a fixed fee in msat, to some
    /// nodes, recording each estimate it is asked for.
    struct Graph {
        fees: HashMap<[u8; 33], u64>,
        asked: Mutex<Vec<([u8; 33], u64)>>,
    }

    impl Graph {
        fn new(fees: &[([u8; 33], u64)]) -> Self {
            Self {
                fees: fees.iter().copied().collect(),
                asked: Mutex::new(Vec::new()),
            }
        }

        async fn cap(&self, info: &LightningInvoiceInfo, sats: u64) -> anyhow::Result<u64> {
            route_fee_cap(
                info,
                sats,
                &hex::encode(key(0)),
                |dest, amount| async move {
                    self.asked.lock().unwrap().push((dest, amount));
                    self.fees
                        .get(&dest)
                        .copied()
                        .ok_or_else(|| anyhow::anyhow!("No Lightning route available"))
                },
            )
            .await
        }
    }

    #[test]
    fn hint_fees_are_computed_backwards_from_the_payee() {
        // 1 000 000 msat to the payee: the last hop charges 1 000 + 1% =
        // 11 000; the first charges 2 + 0.0001% of 1 011 000, 1.011
        // rounded down to 1: 3.
        let hops = [hop(1, 2, 1), hop(2, 1_000, 10_000)];
        assert_eq!(hint_fees_msat(&hops, 1_000_000), Some(11_003));
        assert_eq!(hint_fees_msat(&[], 1_000_000), Some(0));
        assert_eq!(hint_fees_msat(&[hop(1, u32::MAX, 0)], u64::MAX), None);
    }

    #[tokio::test]
    async fn a_payee_reached_only_through_its_hint_is_quoted() {
        let graph = Graph::new(&[(key(1), 1_500)]);
        let quoted = info(vec![vec![hop(1, 1_000, 100)]]);
        // 1 000 sats: the hint charges 1 000 + 100 = 1 100 msat; 1 500 to
        // reach its entry with 1 001.1 sats, asked as 1 002.
        assert_eq!(graph.cap(&quoted, 1_000).await.unwrap(), 3);
        assert_eq!(
            *graph.asked.lock().unwrap(),
            [(key(9), 1_000), (key(1), 1_002)]
        );
    }

    #[tokio::test]
    async fn the_cheapest_candidate_wins() {
        let quoted = info(vec![vec![hop(1, 3_000, 0)], vec![hop(2, 0, 0)]]);
        let graph = Graph::new(&[(key(9), 9_000), (key(1), 0), (key(2), 4_001)]);
        assert_eq!(
            graph.cap(&quoted, 1_000).await.unwrap(),
            3,
            "the first hint"
        );
        let graph = Graph::new(&[(key(9), 1_000), (key(1), 0), (key(2), 4_001)]);
        assert_eq!(graph.cap(&quoted, 1_000).await.unwrap(), 1, "the payee");
        let graph = Graph::new(&[(key(9), 9_000), (key(1), 4_000), (key(2), 1_001)]);
        assert_eq!(
            graph.cap(&quoted, 1_000).await.unwrap(),
            2,
            "the second hint"
        );
    }

    #[tokio::test]
    async fn a_hint_without_a_route_does_not_fail_a_routed_quote() {
        let graph = Graph::new(&[(key(9), 2_000)]);
        let quoted = info(vec![vec![hop(1, 0, 0)]]);
        assert_eq!(graph.cap(&quoted, 1_000).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn no_route_at_all_fails_with_the_payees_error() {
        let graph = Graph::new(&[]);
        let quoted = info(vec![vec![hop(1, 0, 0)]]);
        let refused = graph.cap(&quoted, 1_000).await.unwrap_err();
        assert!(
            refused.to_string().contains("No Lightning route"),
            "{refused}"
        );
        assert!(graph.cap(&info(vec![]), 1_000).await.is_err());
    }

    #[tokio::test]
    async fn a_hop_fee_at_the_limit_is_not_rounded_over_it() {
        // 100 sats over a hop of 10 000 msat + 1 ppm: 0.1 msat rounds down,
        // so the hop charges 10 000 msat and the cap is 10 sats, not 11.
        let graph = Graph::new(&[(key(1), 0)]);
        let quoted = info(vec![vec![hop(1, 10_000, 1)]]);
        assert_eq!(graph.cap(&quoted, 100).await.unwrap(), 10);
    }

    #[tokio::test]
    async fn a_hint_from_the_services_own_node_charges_no_first_hop_fee() {
        // The node's own channel to the payee: no forwarding fee at all.
        let graph = Graph::new(&[]);
        let quoted = info(vec![vec![hop(0, 1_000, 1_000)]]);
        assert_eq!(graph.cap(&quoted, 1_000).await.unwrap(), 0);
        assert_eq!(*graph.asked.lock().unwrap(), [(key(9), 1_000)]);
        // Behind its own channel, a second hop still charges:
        // 1 000 + 0.1% of 1 000 000 msat, 2 000 msat.
        let quoted = info(vec![vec![hop(0, 5_000, 0), hop(1, 1_000, 1_000)]]);
        assert_eq!(graph.cap(&quoted, 1_000).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn few_hints_of_few_hops_are_tried() {
        let long = vec![hop(1, 0, 0); MAX_HINT_HOPS + 1];
        let mut hints = vec![long, vec![]];
        hints.extend((2..10).map(|i| vec![hop(i, 0, 0)]));
        let fees: Vec<_> = (1..10).map(|i| (key(i), 1_000)).collect();
        let graph = Graph::new(&fees);
        assert_eq!(graph.cap(&info(hints), 1_000).await.unwrap(), 1);
        let asked: Vec<_> = graph.asked.lock().unwrap().iter().map(|a| a.0).collect();
        let mut expected = vec![key(9)];
        expected.extend((2..2 + MAX_QUOTED_HINTS as u8).map(key));
        assert_eq!(asked, expected, "the long and empty hints skipped");
    }
}
