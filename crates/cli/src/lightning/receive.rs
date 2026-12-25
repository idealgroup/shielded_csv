//! Taking coins in: pulling the mailboxes, and deciding on receipt what
//! each coin is for.

use std::sync::atomic::Ordering;

use glass_node::gate::TOKEN_LEN;

use super::*;

const BAD_TOKEN: &str = "the coin's withdrawal token is not one the bridge takes";

/// A coin whose token is to be spent before it is decided.
struct Ask {
    coin: Digest,
    token: Vec<u8>,
    withdrawal: String,
}

/// The token `text` spells in hex, if it is one's length: anything else the
/// bridge need not be asked about.
fn read_token(text: &str) -> Option<Vec<u8>> {
    hex::decode(text)
        .ok()
        .filter(|token| token.len() == TOKEN_LEN)
}

/// Log that coin `coin` was taken in at `at` ([`Entry::Arrived`]), durably,
/// unless the log already holds it: its first time stands.
pub(super) fn arrive(book: &mut Book, coin: Digest, at: u64) -> io::Result<()> {
    if book.coin(&coin).is_some() || book.arrived(&coin).is_some() {
        return Ok(());
    }
    book.record(Entry::Arrived {
        coin: hex::encode(coin),
        at,
    })
}

impl Payouts {
    /// Pull the mailboxes, and record each new coin with what its
    /// instructions say, deciding there and then whether it pays its
    /// withdrawal ([`Self::decide`]). A coin is decided once: one already
    /// recorded is the same coin, whatever note it came with since (only a
    /// coin not paid to the address its note derives could come with
    /// another, and such a coin is never a payout). A pending coin that
    /// came with no note waits to be decided until it has one or is
    /// credited, so a refund request that reaches the wallet in a later
    /// handoff of it is the one it goes back to.
    ///
    /// The withdrawal window judges a coin at the time the service first
    /// took it: when its wallet verified the coin (a pending coin to be
    /// kept, a whole one to be credited), logged ([`Entry::Arrived`],
    /// [`arrive`]) before the wallet first saves the coin
    /// ([`WalletService::before_receipt_saved`]). So the coins of one pull
    /// keep their own times however long the pull takes, and a coin decided
    /// in a later pass, or after a restart or a crash at any point, keeps
    /// its own: no coin is saved without one. A crash between the two
    /// leaves the time of a coin never saved, which nothing reads, and
    /// which stands if the coin is taken again. A coin sent before the
    /// close but first verified after it goes back, which loses its payer
    /// nothing. A coin the wallet holds with no time logged (saved by a
    /// version that logged none) is timed at this pull.
    ///
    /// Where tokens are required ([`Self::with_tokens`]), a coin that would
    /// pay has its token spent for its withdrawal first, and only then is
    /// decided; one with no token, or one the bridge refuses, goes back. If
    /// the bridge does not answer the coin stays undecided until a later
    /// pull. The bridge takes a second spend for the same withdrawal as the
    /// first, so a stop between the spend and the record costs nothing. If
    /// what a coin is judged on changes while the bridge is asked, so that
    /// it goes back after all, its token stays spent.
    pub async fn receive(&self) {
        let mut wallet = self.wallet.lock().await;
        if let Err(e) = wallet.receive(Origin::Courier).await {
            eprintln!("lightning: pulling the mailboxes: {e}");
        }
        let mut answers = HashMap::new();
        let mut down = false;
        // Each coin that would pay and carries a token is asked about at the
        // bridge with no lock held, then judged again from the start: what
        // it was judged on may have changed meanwhile.
        while let Some(ask) = self.decide_due(&wallet, &answers, down) {
            drop(wallet);
            let tokens = self.tokens.as_ref().expect("asked only with a bridge");
            let answer = tokens.spend(&ask.token, &ask.withdrawal).await;
            let was_down = self.tokens_down.swap(answer.is_err(), Ordering::Relaxed);
            match answer {
                Ok(answer) => {
                    answers.insert(ask.coin, answer);
                    if was_down {
                        eprintln!("lightning: the bridge spends withdrawal tokens again");
                    }
                }
                Err(e) => {
                    down = true;
                    if !was_down {
                        eprintln!(
                            "lightning: coins with a withdrawal token wait until the bridge \
                             answers: {e:#}"
                        );
                    }
                }
            }
            wallet = self.wallet.lock().await;
        }
    }

    /// Decide and record every coin `wallet` holds that is not decided yet,
    /// up to the first whose token the bridge must be asked to spend: that
    /// one is returned, undecided. `answers` holds what the bridge said of
    /// the coins asked about in this pull. With the bridge `down`, the coins
    /// that need it are passed over, for the next pull.
    fn decide_due(
        &self,
        wallet: &WalletService<NetworkProver>,
        answers: &HashMap<Digest, Spend>,
        down: bool,
    ) -> Option<Ask> {
        // Credited coins first, in the order the wallet received them, then
        // those still pending: a coin credited was received before one that
        // has not landed yet, so the earlier coin is the one that pays. Each
        // with the address it pays, so whether it is bound to its note is
        // one hash, asked only of a coin the book does not hold yet, and
        // with whether it is credited.
        let coins: Vec<(Digest, u64, Address, bool)> = wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| (t.coin, t.amount.0, t.counterparty, true))
            .chain(wallet.wallet().incoming().iter().map(|i| {
                (
                    i.pending.coin.coin.seed,
                    i.pending.coin.coin.amount.0,
                    i.pending.coin.coin.recipient,
                    false,
                )
            }))
            .collect();
        let now = self.now();
        let mut book = self.book.lock().unwrap();
        let mut present = self.present.lock().unwrap();
        *present = held(wallet);
        *self.credited.lock().unwrap() = credited(wallet);
        // Any coin held with no time logged is timed now.
        for (coin, ..) in &coins {
            if let Err(e) = arrive(&mut book, *coin, now) {
                eprintln!("lightning: could not log a coin taken in: {e}");
                return None;
            }
        }
        for (coin, amount, paid, credited) in coins {
            if book.coin(&coin).is_some() {
                continue;
            }
            let note = wallet.wallet().note(&coin);
            // A pending coin that came with no note is not decided yet: a
            // coin to the standing address may come first without its note,
            // which the wallet takes from a later handoff of it, and a coin
            // decided is decided once. It is decided when it has a note, or
            // once credited, with or without one.
            if note.is_none() && !credited {
                continue;
            }
            let derived = note.is_some_and(|note| wallet.wallet().derived_from_note(paid, note));
            let arrived = book.arrived(&coin).unwrap_or(now);
            let mut entry = self.decide(&book, &present, coin, amount, note, derived, arrived, now);
            // Only a coin that would pay needs its token spent: one that
            // goes back whatever its token is leaves it unspent.
            if self.tokens.is_some()
                && let Entry::Received {
                    withdrawal: Some(withdrawal),
                    returned: returned @ None,
                    ..
                } = &mut entry
            {
                let token = note
                    .and_then(Instructions::decode)
                    .and_then(|instructions| instructions.token);
                let refused = match token.map(|token| read_token(&token)) {
                    None => Some("the coin came with no withdrawal token"),
                    Some(None) => Some(BAD_TOKEN),
                    Some(Some(token)) => match answers.get(&coin) {
                        None if down => continue,
                        None => {
                            return Some(Ask {
                                coin,
                                token,
                                withdrawal: withdrawal.to_ascii_lowercase(),
                            });
                        }
                        Some(Spend::Spent) => None,
                        Some(Spend::AlreadySpent) => {
                            Some("the coin's withdrawal token was already spent")
                        }
                        Some(Spend::Invalid) => Some(BAD_TOKEN),
                    },
                };
                *returned = refused.map(str::to_owned);
            }
            if let Err(e) = book.record(entry) {
                eprintln!("lightning: could not log a coin received: {e}");
                return None;
            }
            present.insert(coin);
        }
        None
    }

    /// What a new coin of `amount` with `note` is for: its instructions read
    /// and checked, and whether it pays its withdrawal or goes back. Only a
    /// coin `derived` from its note, paid to the address its note derives
    /// under the service's identity ([`glass_wallet::Wallet::derived_from_note`]),
    /// can pay: it is bound to those exact instructions. Any other coin (paid
    /// to the standing request's own address, say) is no payout, whatever
    /// its note says: it is returned to the refund request its note names,
    /// if the service can pay that one, and kept otherwise. The withdrawal
    /// window is judged at `arrived`, when the service first took the coin;
    /// all else at `now`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn decide(
        &self,
        book: &Book,
        present: &HashSet<Digest>,
        coin: Digest,
        amount: u64,
        note: Option<&[u8]>,
        derived: bool,
        arrived: u64,
        now: u64,
    ) -> Entry {
        let decoded = note.and_then(Instructions::decode).filter(|_| derived);
        let fee_cap_sats = decoded.as_ref().map_or(0, |i| i.fee_cap_sats);
        let entry = |withdrawal, destination, refund: Option<String>, returned: Option<&str>| {
            Entry::Received {
                fee_cap_sats,
                coin: hex::encode(coin),
                at: now,
                amount,
                network: self.payments.network(),
                withdrawal,
                destination,
                refund,
                returned: returned.map(str::to_owned),
            }
        };
        let well_formed = |id: &str| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
        // Through the service's own courier only: a refund is posted where
        // its request says, and the service sends nothing to a place a
        // payer chose.
        let refundable = |refund: &str| {
            PaymentRequest::parse(refund, self.chain, self.network_id).is_ok_and(|refund| {
                refund.amount.is_none() && refund.courier.as_deref() == Some(self.courier.as_str())
            })
        };
        let Some(instructions) = decoded else {
            // Instructions it cannot read (another build's, say), or a coin
            // not bound to them, that name a refund request it can pay still
            // send the coin back; without one, the coin cannot go back, and
            // is kept for the operator. Each field read on its own: a
            // withdrawal id of the wrong type loses only the id, never the
            // refund.
            let why = match note {
                None => "the coin came with no payout instructions",
                Some(_) if !derived => {
                    "the coin was not paid to the address its payout instructions derive"
                }
                Some(_) => "the coin's payout instructions could not be read",
            };
            let fields =
                note.and_then(|note| serde_json::from_slice::<serde_json::Value>(note).ok());
            let field = |name| {
                fields
                    .as_ref()
                    .and_then(|fields| fields.get(name)?.as_str())
                    .map(str::to_owned)
            };
            return match field("refund") {
                Some(refund) if refundable(&refund) => entry(
                    field("withdrawal").filter(|id| well_formed(id)),
                    None,
                    Some(refund.trim().to_owned()),
                    Some(why),
                ),
                // Kept, under the withdrawal its note names if it names
                // one, for its payer to see that and why: a coin bound to
                // instructions that cannot be read as much as one not bound
                // to its note. A coin with no note names none.
                _ => entry(
                    field("withdrawal").filter(|id| well_formed(id)),
                    None,
                    None,
                    Some(why),
                ),
            };
        };
        let withdrawal = Some(instructions.withdrawal.clone()).filter(|id| well_formed(id));
        if !refundable(&instructions.refund) {
            return entry(
                withdrawal,
                None,
                None,
                Some("the coin came with no refund request"),
            );
        }
        let refund = instructions.refund.trim().to_owned();
        let Some(withdrawal) = withdrawal else {
            return entry(
                None,
                None,
                Some(refund),
                Some("the coin names no withdrawal"),
            );
        };
        let network = self.payments.network();
        let destination = if let Some((name, domain)) = lnurl::parse_address(&instructions.to) {
            instructions
                .metadata_hash
                .clone()
                .filter(|hash| {
                    hash.len() == 64
                        && hash
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                .map(|metadata_hash| Destination::Address {
                    address: format!("{name}@{domain}"),
                    metadata_hash,
                })
        } else {
            parse_lightning_invoice(&instructions.to, Some(network), now)
                .ok()
                .filter(|info| info.check_amount(Value(instructions.amount)).is_ok())
                .map(|info| Destination::Invoice {
                    invoice: info.invoice,
                    payment_hash: hex::encode(info.payment_hash),
                    expires_at: info.expires_at,
                })
        };
        let returned = if let Err(shut) = self.policy.window.check(arrived) {
            // Outside the withdrawal window: no new payout, whatever else.
            Some(shut.to_string())
        } else if instructions.network.parse::<LightningNetwork>().ok() != Some(network) {
            Some(format!(
                "the service pays on Lightning {network}, not {}",
                instructions.network
            ))
        } else if destination.is_none() {
            Some("the coin names no Lightning destination the service can pay".to_owned())
        } else if book
            .withdrawal(&withdrawal)
            .any(|other| other.pays() && other.stands(present.contains(&other.coin)))
        {
            Some("another coin was paid for this withdrawal".into())
        } else if instructions.amount.checked_add(fee_cap_sats) != Some(amount) {
            Some("the coin is not of the amount its instructions name".into())
        } else if instructions.amount < self.policy.min_sats || instructions.amount > self.policy.max_sats {
            Some(format!(
                "Lightning payments are {} to {} sats",
                self.policy.min_sats, self.policy.max_sats
            ))
        } else if let Some(Destination::Invoice { payment_hash, .. }) = &destination
            && book.coins.iter().any(|other| {
                other.pays()
                    && other.refund_payment.is_none()
                    && other.stands(present.contains(&other.coin))
                    && matches!(&other.destination,
                        Some(Destination::Invoice { payment_hash: held, .. }) if held == payment_hash)
            })
        {
            Some("this Lightning invoice is already being paid".into())
        } else if book.paid_on(now, present) + u128::from(amount) > u128::from(self.policy.daily_sats) {
            Some("the Lightning payout service had paid all it pays that day".into())
        } else {
            None
        };
        entry(
            Some(withdrawal),
            destination,
            Some(refund),
            returned.as_deref(),
        )
    }
}
