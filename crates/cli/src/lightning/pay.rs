//! Paying out over Lightning: the attempts, the payouts' tags and the look
//! through LND's payments that finds a payout the log lost.

use super::*;

impl Payouts {
    /// Start an attempt at the coins one is due for, each in a task of its
    /// own, so a slow payment holds up no other; the tasks are returned. At
    /// most [`PAYOUTS_AT_ONCE`] are under way at once: the coins a pass has
    /// no room for wait for a later one, which starts with them, so a
    /// backlog is worked through in turn rather than all together.
    pub fn pay_out(self: &Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let now = self.now();
        let due: Vec<Digest> = {
            let mut book = self.book.lock().unwrap();
            if book.write_failed {
                return Vec::new();
            }
            let present = self.present.lock().unwrap();
            let retry = self.policy.retry_secs;
            let room =
                PAYOUTS_AT_ONCE.saturating_sub(book.coins.iter().filter(|coin| coin.busy).count());
            let due: Vec<Digest> = book
                .coins
                .iter()
                .filter(|coin| coin.attempt_due(now, retry, present.contains(&coin.coin)))
                .map(|coin| coin.coin)
                .collect();
            let mut from = self.pay_from.lock().unwrap();
            let start = if due.is_empty() { 0 } else { *from % due.len() };
            let taken = due.len().min(room);
            *from = start + taken;
            let due: Vec<Digest> = due.into_iter().cycle().skip(start).take(taken).collect();
            for coin in &due {
                if let Ok(coin) = book.coin_mut(&hex::encode(coin)) {
                    coin.busy = true;
                }
            }
            due
        };
        due.into_iter()
            .map(|coin| {
                let payouts = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = payouts.attempt(&coin).await {
                        eprintln!("lightning: coin {}: {e:#}", hex::encode(coin));
                    }
                    if let Ok(coin) = payouts.book.lock().unwrap().coin_mut(&hex::encode(coin)) {
                        coin.busy = false;
                    }
                })
            })
            .collect()
    }

    pub(super) async fn attempt(&self, coin: &Digest) -> anyhow::Result<()> {
        let id = hex::encode(coin);
        let now = self.now();
        let (destination, amount, network, sending) = {
            let mut book = self.book.lock().unwrap();
            let held = book.coin_mut(&id).context("no such coin")?;
            // An attempt this run did not send itself gets its grace from
            // now, its first lookup in this run: whatever an earlier run
            // handed LND, it handed it before this run began.
            if let Some(attempt) = &mut held.sending {
                attempt.submitted.get_or_insert(now);
            }
            (
                held.destination.clone(),
                held.recipient_amount(),
                held.network,
                held.sending.clone(),
            )
        };
        if let Some(attempt) = sending {
            // Only the node that was sent the payment can say how it stands:
            // another may know nothing of it, and calling it missing could
            // pay twice. It waits for the operator to bring that node back.
            if network != self.payments.network() || attempt.node != self.payments.node_id() {
                anyhow::bail!(
                    "the payment under way was sent from Lightning node {}, not this one; \
                     waiting for that node",
                    attempt.node
                );
            }
            let outcome = self
                .payments
                .lookup(&attempt.hash, amount, attempt.fee_limit_sats)
                .await?;
            // No payment of the attempt, or a failed one, is not final while
            // the attempt may still be on its way to LND: a failure LND
            // holds of the hash can be an earlier attempt's (another coin's
            // of the same invoice and amount, say), which a send that
            // arrives replaces. Nothing ties a failure to this send, so it
            // waits out the same grace as no payment at all, from the last
            // moment LND may have been handed it ([`Attempt::submitted`]).
            let submitted = attempt.submitted.unwrap_or(now);
            if matches!(outcome, Payment::Missing | Payment::Failed(_))
                && now < submitted.saturating_add(MISSING_GRACE_SECS)
            {
                return Ok(());
            }
            // Paid by this attempt only if LND's payment carries the coin's
            // tag: the attempt may never have been sent (a stop between
            // logging and sending), and another payment of the invoice
            // through this node, paid outside the service, is not the
            // coin's. Without the tag the attempt is left under way, for
            // the operator.
            if matches!(outcome, Payment::Succeeded { .. })
                && self.payments.record_of(&attempt.hash).await? != Some(base64_std(&tag(coin)))
            {
                anyhow::bail!(
                    "LND's payment {} does not carry this coin's tag; left under way for the \
                     operator",
                    hex::encode(attempt.hash)
                );
            }
            return self.settle(&id, outcome);
        }
        // Only a new send needs a destination: an attempt under way, taken
        // over from LND even for a coin that can no longer pay, is followed
        // above.
        let destination = destination.context("a coin that pays names its destination")?;
        if network != self.payments.network() {
            return self.fail(
                &id,
                format!("waiting for the configured Lightning network {network}"),
            );
        }
        // Nothing is sent unless the last pass read LND's payments to their
        // end, the wallet is no older copy of its account, and nothing has
        // paused the service ([`Self::paused`]).
        if !self.may_act() {
            return Ok(());
        }
        // Nor before LND is asked about the hashes of the coin's earlier
        // attempts: one carrying the coin's tag that the log records as
        // failed paid after the copy of the log was taken (an address may
        // hand out a fresh invoice now), and the service pauses instead.
        let earlier = self.book.lock().unwrap().attempted(coin);
        for hash in &earlier {
            if self.payments.record_of(hash).await? == Some(base64_std(&tag(coin))) {
                self.contradict(&id, hash);
                return Ok(());
            }
        }
        let (invoice, metadata) = match &destination {
            Destination::Invoice { invoice, .. } => (invoice.clone(), None),
            Destination::Address {
                address,
                metadata_hash,
            } => {
                match self.addresses.invoice(address, amount, network, now).await {
                    // Paid only under the details the payer took.
                    Ok(got) if Instructions::metadata_hash(&got.metadata) != *metadata_hash => {
                        return self.fail(
                            &id,
                            format!("{address} changed its payment details since the payment"),
                        );
                    }
                    Ok(got) => (got.invoice, Some(got.metadata)),
                    Err(reason) => return self.fail(&id, reason),
                }
            }
        };
        let info = match parse_lightning_invoice(&invoice, Some(network), now)
            .and_then(|info| info.check_amount(Value(amount)).map(|_| info))
        {
            Ok(info) => info,
            Err(e) => return self.fail(&id, e.to_string()),
        };
        if let (Destination::Address { address, .. }, Some(metadata)) = (&destination, &metadata)
            && (info.amount_msat.is_none() || !info.commits_to_metadata(metadata))
        {
            return self.fail(&id, format!("{address} sent an invoice for another payee"));
        }
        // A payment LND already holds of this invoice, of whatever amount,
        // is not this coin's: one paid or under way outside it is never
        // taken for it. One carrying this coin's tag is the coin's own,
        // which the log records as failed: LND contradicts the log, and the
        // service pauses.
        let already_paid = self.payments.holds(&info.payment_hash).await?;
        if already_paid
            && self.payments.record_of(&info.payment_hash).await? == Some(base64_std(&tag(coin)))
        {
            self.contradict(&id, &info.payment_hash);
            return Ok(());
        }
        let fee_limit_sats = self.payments.fee_limit_sats().min(
            self.book
                .lock()
                .unwrap()
                .coin(coin)
                .expect("received coin")
                .fee_cap_sats,
        );
        let send = Act::Send {
            coin,
            hash: &info.payment_hash,
            expires_at: info.expires_at,
            held: already_paid,
        };
        {
            // Judged under the lock the attempt is recorded under: what
            // changed while the invoice was fetched, and LND asked, counts.
            let mut book = self.book.lock().unwrap();
            let present = self.present.lock().unwrap();
            let now = self.now();
            match self.authorise(&book, &present, &send, false, now) {
                Ok(()) => {}
                Err(Refusal::Wait(_)) => return Ok(()),
                Err(Refusal::Fail(reason)) => {
                    return Ok(book.record(Entry::Failed {
                        coin: id,
                        at: now,
                        reason,
                    })?);
                }
                Err(Refusal::Return(reason)) => {
                    return Ok(book.record(Entry::Returned {
                        coin: id,
                        at: now,
                        reason,
                    })?);
                }
            }
            book.record(Entry::Sending {
                coin: id.clone(),
                at: now,
                invoice: info.invoice.clone(),
                hash: hex::encode(info.payment_hash),
                node: self.payments.node_id().to_owned(),
                fee_limit_sats,
            })?;
        }
        // The wallet is saved at the log's new end before anything is sent:
        // a log restored from before this attempt is refused on the next
        // start, rather than send it again ([`Checkpoint`]). A failed save
        // sends nothing; the attempt is looked up, found never sent, and
        // tried again.
        let refusal = {
            let mut wallet = self.wallet.lock().await;
            self.checkpoint(&mut wallet)
                .await
                .context("saving the payout log's checkpoint in the wallet before sending")?;
            // The save waits for the wallet, which the pull, the look at the
            // ledger and the refunds hold across their own network calls, so
            // anything that let the attempt be logged may have changed: it
            // is judged again at the submission boundary, the wallet still
            // held so no pull comes between, in the lock order used
            // throughout (wallet, book, present). Let through, the grace for
            // a lookup that finds nothing runs from here, the last moment
            // before LND is handed it.
            let mut book = self.book.lock().unwrap();
            let present = self.present.lock().unwrap();
            let now = self.now();
            match self.authorise(&book, &present, &send, true, now) {
                Ok(()) => {
                    if let Some(attempt) = &mut book.coin_mut(&id)?.sending {
                        attempt.submitted = Some(now);
                    }
                    None
                }
                Err(refusal) => Some(refusal.reason()),
            }
        };
        // Refused, the attempt was never sent, and is failed, whatever the
        // refusal: the next attempt judges the coin afresh (and returns it,
        // say, if another coin of its withdrawal paid). Failing an attempt
        // that was never sent is recorded even while paused: like LND's
        // word on an attempt under way, it is what happened, not a new
        // payout or refund. A coin dropped is then reported lost, as one
        // that never landed.
        if let Some(reason) = refusal {
            return self.fail(&id, reason);
        }
        let tag = tag(coin);
        let outcome = self
            .payments
            .send(
                &info.invoice,
                &info.payment_hash,
                amount,
                fee_limit_sats,
                &tag,
            )
            .await?;
        if outcome == Payment::Missing {
            return Ok(());
        }
        self.settle(&id, outcome)
    }

    /// One pass of the checks a new attempt or refund waits for: once a run,
    /// whether the wallet is an older copy of its account; and LND's payments
    /// after the cursor the log keeps, a few pages at a time, each one carrying
    /// a payout tag logged. A pass that does not read LND's listing to its end
    /// leaves attempts and refunds waiting. A pause ([`Self::paused`]) is
    /// printed when it begins or changes.
    pub async fn reconcile(&self) {
        // Asked each pass, as a refund an older copy of the wallet does not
        // know of may land at any time. While the wallet's own sigil is
        // pending it cannot be told: the last answer stands (none at start,
        // when payouts and refunds wait). The answer is put in effect with
        // the wallet still held, so it never changes while a refund or a
        // payout's last judgement holds the wallet ([`Self::authorise`]).
        {
            let wallet = self.wallet.lock().await;
            if !wallet.ratchet_pending() {
                match wallet.behind_its_account().await {
                    Ok(stale) => {
                        *self.stale.lock().unwrap() = Some(stale);
                        // Kept in the log: the sigil that shows it may later
                        // be served no more, and the pause must not lift
                        // with it.
                        if stale {
                            self.pause(
                                "the service's wallet is an older copy of its account: the \
                                 ledger holds a sigil under its next key"
                                    .into(),
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("lightning: asking whether the wallet is current: {e:#}");
                        *self.stale.lock().unwrap() = None;
                    }
                }
            }
        }
        if let Err(e) = self.scan().await {
            eprintln!("lightning: looking through LND's payments: {e:#}");
            // A pass that fails leaves new work waiting; one under way does
            // not, as the last completed pass stands until it ends.
            self.book.lock().unwrap().caught_up = false;
        }
        let paused = self.paused();
        let mut reported = self.reported.lock().unwrap();
        if paused != *reported {
            match &paused {
                Some(reason) => eprintln!(
                    "lightning: payouts and refunds paused until the operator settles it: {reason}"
                ),
                None => println!("lightning: payouts and refunds go on"),
            }
            *reported = paused;
        }
    }

    pub(super) async fn scan(&self) -> anyhow::Result<()> {
        // A pass that fails, or stops short, leaves the service waiting.
        let from = {
            let book = self.book.lock().unwrap();
            // From LND's first payment the first time: a log cannot tell it
            // was restored from a backup, and its payouts since then are
            // anywhere after the backup's cursor.
            book.scanned.unwrap_or(0)
        };
        let listing = self.payments.payments_after(from, RECONCILE_PAGES).await?;
        let mut book = self.book.lock().unwrap();
        for payment in listing.payments {
            let Some(record) = payment.record else {
                continue;
            };
            // Only a payment that may have paid tells of a payout.
            if payment.status == "FAILED" {
                continue;
            }
            let known = book
                .seen
                .get(&record)
                .is_some_and(|seen| seen.iter().any(|(hash, _)| *hash == payment.hash));
            if !known {
                book.record(Entry::Seen {
                    record,
                    hash: hex::encode(payment.hash),
                    invoice: payment.invoice,
                })?;
            }
        }
        if listing.next > from {
            book.record(Entry::Scanned { to: listing.next })?;
        }
        book.caught_up = listing.done;
        Ok(())
    }

    /// Put LND's word on the attempt under way into the log.
    pub(super) fn settle(&self, coin: &str, outcome: Payment) -> anyhow::Result<()> {
        let now = self.now();
        match outcome {
            Payment::InFlight => Ok(()),
            Payment::Succeeded { preimage, fee_msat } => {
                println!("lightning: coin {coin} paid");
                Ok(self.book.lock().unwrap().record(Entry::Paid {
                    coin: coin.to_owned(),
                    at: now,
                    preimage,
                    fee_msat,
                })?)
            }
            Payment::Failed(reason) => self.fail(coin, format!("Lightning: {reason}")),
            Payment::Missing => {
                self.fail(coin, "the payment never reached the Lightning node".into())
            }
        }
    }

    pub(super) fn fail(&self, coin: &str, reason: String) -> anyhow::Result<()> {
        println!("lightning: coin {coin} attempt failed: {reason}");
        Ok(self.book.lock().unwrap().record(Entry::Failed {
            coin: coin.to_owned(),
            at: self.now(),
            reason,
        })?)
    }
}

/// The tag coin `coin`'s payout carries ([`PAYOUT_RECORD`]): derived from the
/// coin alone, so a log lost or restored from before the coin arrived knows
/// it all the same, and an operator settling a pause can tell which coin a
/// payout LND holds was for.
pub(super) fn tag(coin: &Digest) -> Digest {
    hash(Untagged, &[b"shielded_csv lightning payout", coin])
}
