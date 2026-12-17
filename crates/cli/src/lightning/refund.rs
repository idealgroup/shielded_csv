//! Returning coins: the refunds, the wallet's checkpoint of the log, and
//! settling refunds against the wallet's history.

use super::pay::tag;
use super::*;

impl Payouts {
    /// Return every coin due back that is credited, in one payment of the
    /// wallet's ([`Self::make_refunds`]), then publish what the wallet made
    /// and ratchet on it, and hand the payees their coins
    /// ([`Self::carry_refunds`]). The service runs the two on loops of their
    /// own.
    pub async fn refund(&self) {
        self.make_refunds().await;
        self.carry_refunds().await;
    }

    /// Make the wallet's payment of every coin due back that is credited.
    /// LND is asked about each first, which can be slow (a lookup that
    /// times out, for each of up to [`REFUND_LOOKUPS`] coins), so the
    /// refunds already made are carried on apart from it
    /// ([`Self::carry_refunds`]): LND holds up only the making of new ones.
    pub async fn make_refunds(&self) {
        // Before a coin goes back, LND is asked about every payment hash it
        // was attempted at (and a pasted invoice's own): a payment of one
        // carrying the coin's tag, which the log records as failed (it paid
        // after the copy of the log was taken; a pasted invoice, or an
        // address handing an invoice out again, keeps its hash, so LND's
        // listing read from a cursor may not show it), pauses the service
        // instead. Asked outside the wallet's lock, so the pull and the
        // checkpoints of payouts wait for none of it, and no more than
        // REFUND_LOOKUPS coins a pass; a coin LND cannot be asked about
        // waits, and every coin is judged again under the lock below.
        let now = self.now();
        // Only coins credited can go back, so only they are asked about,
        // taken in turn from where the last pass stopped.
        let credited: HashSet<Digest> = self
            .wallet
            .lock()
            .await
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| t.coin)
            .collect();
        let candidates: Vec<(Digest, Vec<Digest>)> = {
            let book = self.book.lock().unwrap();
            let due: Vec<&Coin> = book
                .coins
                .iter()
                .filter(|coin| {
                    coin.refund_due(now, self.policy.retry_secs) && credited.contains(&coin.coin)
                })
                .collect();
            let mut from = self.refund_from.lock().unwrap();
            let start = if due.is_empty() { 0 } else { *from % due.len() };
            *from = start + due.len().min(REFUND_LOOKUPS);
            due.iter()
                .cycle()
                .skip(start)
                .take(due.len().min(REFUND_LOOKUPS))
                .map(|coin| (coin.coin, book.refund_lookups(coin)))
                .collect()
        };
        // Each coin cleared with the hashes it was cleared on.
        let mut cleared: HashMap<Digest, usize> = HashMap::new();
        'coins: for (coin, hashes) in candidates {
            for hash in &hashes {
                match self.payments.record_of(hash).await {
                    Ok(Some(record)) if record == base64_std(&tag(&coin)) => {
                        self.contradict(&hex::encode(coin), hash);
                        continue 'coins;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!(
                            "lightning: coin {}: asking LND before its refund: {e:#}",
                            hex::encode(coin)
                        );
                        continue 'coins;
                    }
                }
            }
            cleared.insert(coin, hashes.len());
        }
        let mut wallet = self.wallet.lock().await;
        self.check_refunds(&wallet);
        // Only a coin credited (its sigil landed) is returned: one held
        // pending may yet never land, and its refund must not be paid from
        // other coins. As many as the balance covers, oldest first.
        let credited: HashSet<Digest> = wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| t.coin)
            .collect();
        // Each coin judged as a refund ([`Self::authorise`]): due back,
        // credited, cleared on the hashes it holds now (one attempted since
        // was not asked about), and only while nothing holds refunds (the
        // last pass read LND's payments to their end, the wallet is no older
        // copy of its account, nothing has paused the service): a refund on
        // top of a payout the log no longer records would pay twice.
        fn refund_of<'a>(
            coin: &'a Digest,
            payment: u64,
            credited: &HashSet<Digest>,
            cleared: &HashMap<Digest, usize>,
        ) -> Act<'a> {
            Act::Refund {
                coin,
                payment,
                credited: credited.contains(coin),
                asked: cleared.get(coin).copied(),
            }
        }
        let mut left = wallet.balance().0;
        let due: Vec<(Digest, Recipient)> = {
            let book = self.book.lock().unwrap();
            let present = self.present.lock().unwrap();
            book.coins
                .iter()
                .filter(|coin| {
                    self.authorise(
                        &book,
                        &present,
                        &refund_of(&coin.coin, 0, &credited, &cleared),
                        false,
                        now,
                    )
                    .is_ok()
                })
                .filter(|coin| {
                    let fits = coin.refund_amount() <= left;
                    if fits {
                        left -= coin.refund_amount();
                    }
                    fits
                })
                .map(|coin| {
                    (
                        coin.coin,
                        Recipient {
                            to: coin
                                .refund
                                .clone()
                                .expect("a refund due has a refund request"),
                            amount: Some(Value(coin.refund_amount())),
                            destination: None,
                            tell_sender: false,
                            intent: None,
                            // A refund carries no card: the payer is no
                            // payee who could add the service as a contact.
                            attach_card: Some(false),
                            expect: None,
                            require_unpaid: false,
                            listed: None,
                            note: None,
                        },
                    )
                })
                .collect()
        };
        if !due.is_empty() && self.ready(&mut wallet).await {
            // The payments the refunds will be, written before they are
            // made: the next in the wallet's history, in order, which
            // nothing else adds to while the wallet is held.
            let made = wallet.history().len() as u64;
            let mut logged: Vec<(Digest, u64, Recipient)> = Vec::new();
            {
                let mut book = self.book.lock().unwrap();
                let present = self.present.lock().unwrap();
                for (coin, recipient) in due {
                    let payment = made + logged.len() as u64;
                    // Judged again under the lock the refunds are recorded
                    // under: a pause found while the wallet ratcheted stops
                    // them.
                    if self
                        .authorise(
                            &book,
                            &present,
                            &refund_of(&coin, payment, &credited, &cleared),
                            false,
                            now,
                        )
                        .is_err()
                    {
                        continue;
                    }
                    let entry = Entry::Refunding {
                        coin: hex::encode(coin),
                        at: now,
                        payment,
                    };
                    if let Err(e) = book.record(entry) {
                        eprintln!("lightning: could not log a refund: {e}");
                        break;
                    }
                    logged.push((coin, payment, recipient));
                }
            }
            let mut making = !logged.is_empty();
            // Saved at the log's new end before any refund is made, as
            // before a send: no refund is made unless the wallet was.
            if making && let Err(e) = self.checkpoint(&mut wallet).await {
                eprintln!("lightning: saving the payout log's checkpoint before refunds: {e}");
                making = false;
            }
            // The save waited for the wallet, and a pass through LND's
            // payments, or a coin's attempt, may have held refunds
            // meanwhile: each refund is judged again at the submission
            // boundary, the wallet held through the payment. The refunds are
            // the wallet's next payments in the order logged, so they are
            // made all together or not at all: one left out would shift
            // those after it off the payments they are logged as.
            if making {
                let book = self.book.lock().unwrap();
                let present = self.present.lock().unwrap();
                let now = self.now();
                if let Some(refusal) = logged.iter().find_map(|(coin, payment, _)| {
                    self.authorise(
                        &book,
                        &present,
                        &refund_of(coin, *payment, &credited, &cleared),
                        true,
                        now,
                    )
                    .err()
                }) {
                    eprintln!("lightning: refunds not made: {}", refusal.reason());
                    making = false;
                }
            }
            if making {
                let recipients = logged.iter().map(|(_, _, r)| r.clone()).collect();
                match wallet.pay_deferred(recipients).await {
                    Ok(_) => {
                        for (coin, _, _) in &logged {
                            println!("lightning: coin {} being returned", hex::encode(coin));
                        }
                    }
                    Err(e) => eprintln!("lightning: returning coins: {e}"),
                }
            }
            // Settled at once against the wallet's history, the wallet still
            // held: a refund logged but not made (refused, the save failed,
            // or the payment did) is recorded as not made, which frees its
            // coin to be judged afresh on a later pass, due back and counted
            // as standing, rather than left waiting on a payment that never
            // comes.
            if !logged.is_empty() {
                self.check_refunds(&wallet);
            }
        }
    }

    /// Carry the wallet's payments on, as the faucet does: publish what it
    /// made, hand the payees their coins, ratchet, and settle the refunds
    /// in the log against its history. Nothing here asks LND, so a refund
    /// the wallet has signed is published and delivered however slow LND
    /// is.
    pub async fn carry_refunds(&self) {
        let mut wallet = self.wallet.lock().await;
        let unpublished = wallet
            .history()
            .iter()
            .any(|t| t.direction == Direction::Sent && t.status == Status::Pending);
        if (unpublished || (wallet.ratchet_pending() && !wallet.holds_receipt()))
            && let Err(e) = wallet.publish().await
        {
            eprintln!("lightning: publishing refunds: {e}");
        }
        wallet.deliver_pending().await;
        if wallet.ratchet_pending()
            && let Err(e) = wallet.ratchet().await
            && !matches!(e, Error::Unattested)
        {
            eprintln!("lightning: ratcheting: {e}");
        }
        for (id, result) in wallet.deliver_completed().await {
            if let Err(e) = result {
                eprintln!("lightning: delivering payment {id}: {e}");
            }
        }
        self.check_refunds(&wallet);
    }

    /// Save `wallet` with the payout log's end as its checkpoint, which the
    /// log must reach when the service starts again ([`Checkpoint`]).
    pub(super) async fn checkpoint(
        &self,
        wallet: &mut WalletService<NetworkProver>,
    ) -> anyhow::Result<()> {
        let at = self.book.lock().unwrap().at;
        let mark = serde_json::to_vec(&WalletMark::new(at))?;
        Ok(wallet.set_app_data(mark).await?)
    }

    /// Whether the wallet can make a payment now: its last one landed.
    pub(super) async fn ready(&self, wallet: &mut WalletService<NetworkProver>) -> bool {
        if !wallet.ratchet_pending() {
            return true;
        }
        match wallet.ratchet().await {
            Ok(RatchetOutcome::Landed(_)) => true,
            // A sigil replaced is still pending.
            Ok(RatchetOutcome::NotLanded { .. } | RatchetOutcome::Replaced { .. })
            | Err(Error::Unattested) => false,
            Err(e) => {
                eprintln!("lightning: ratcheting before a refund: {e}");
                false
            }
        }
    }

    /// Settle each refund in the log against the wallet's history: made once
    /// its payment pays the refund request and its coin is handed to the
    /// courier, still being made while it is not handed over, and not made
    /// if the history holds no such payment.
    pub(super) fn check_refunds(&self, wallet: &WalletService<NetworkProver>) {
        let history = wallet.history();
        let mut book = self.book.lock().unwrap();
        let pending: Vec<_> = book
            .coins
            .iter()
            .filter(|coin| !coin.refunded)
            .filter_map(|coin| {
                Some((
                    coin.coin,
                    coin.refund_payment?,
                    coin.refund_amount(),
                    coin.refund.as_ref()?.opening.address().0,
                ))
            })
            .collect();
        for (coin, payment, amount, address) in pending {
            match history.get(payment as usize) {
                Some(t)
                    if t.direction == Direction::Sent
                        && t.counterparty.0 == address
                        && t.amount == Value(amount) =>
                {
                    if t.handoff_delivered {
                        let index = book.by_coin[&coin];
                        book.coins[index].refunded = true;
                    }
                }
                // Another payment, or none saved: called with the wallet
                // held, no payment of it is in the making.
                _ => {
                    let entry = Entry::Unrefunded {
                        coin: hex::encode(coin),
                    };
                    if let Err(e) = book.record(entry) {
                        eprintln!("lightning: could not log a refund not made: {e}");
                    }
                }
            }
        }
    }
}
