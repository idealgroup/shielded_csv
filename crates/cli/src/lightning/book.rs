//! The payout log ([`Book`]): its replay, its records, and each coin's
//! state ([`Coin`]).

use super::*;

impl Coin {
    pub(super) fn recipient_amount(&self) -> u64 {
        self.amount.saturating_sub(self.fee_cap_sats)
    }

    pub(super) fn refund_amount(&self) -> u64 {
        match &self.paid {
            Some(paid) => self
                .fee_cap_sats
                .saturating_sub(paid.fee_msat.div_ceil(1000)),
            None => self.amount,
        }
    }

    /// Whether it pays its withdrawal over Lightning.
    pub(super) fn pays(&self) -> bool {
        self.returned.is_none()
    }

    /// When it goes back if not paid: at once if returned, else after the
    /// retry window, or a pasted invoice's expiry if sooner.
    pub(super) fn deadline(&self, retry_secs: u64) -> u64 {
        if !self.pays() {
            return self.at;
        }
        let window = self.at.saturating_add(retry_secs);
        match &self.destination {
            Some(Destination::Invoice { expires_at, .. }) => window.min(*expires_at),
            _ => window,
        }
    }

    /// The coin goes back now: it can be, nothing is under way or paid, and
    /// its time is up.
    pub(super) fn refund_due(&self, now: u64, retry_secs: u64) -> bool {
        self.refund_due_as(now, retry_secs, None)
    }

    /// [`Self::refund_due`], but with `payment` as the refund the log
    /// records of it: `None` before its refund is logged, the wallet's
    /// payment it is logged as after ([`Payouts::authorise`]).
    pub(super) fn refund_due_as(&self, now: u64, retry_secs: u64, payment: Option<u64>) -> bool {
        self.refund.is_some()
            && self.refund_amount() > 0
            && self.sending.is_none()
            && !self.busy
            && self.refund_payment == payment
            && (self.paid.is_some() || now >= self.deadline(retry_secs))
    }

    /// An attempt is due: a payment to look up, or, for a coin still held
    /// (`present`), a new one after the last failure's gap.
    pub(super) fn attempt_due(&self, now: u64, retry_secs: u64, present: bool) -> bool {
        if self.busy || self.paid.is_some() {
            return false;
        }
        // An attempt under way is looked up whatever else became of the
        // coin since: only its outcome settles it.
        if self.sending.is_some() {
            return true;
        }
        if !self.pays() || self.refund_payment.is_some() {
            return false;
        }
        if !present || self.refund_due(now, retry_secs) {
            return false;
        }
        match &self.last_failure {
            None => true,
            Some((at, _)) => now >= at.saturating_add(backoff(self.failures)),
        }
    }

    /// Whether it is paid out of the cap of the UTC day `today`: received
    /// that day to pay its withdrawal, not paid back, and paid, being paid
    /// or held (`present`): a lost coin pays nothing.
    pub(super) fn counts_on(&self, today: u64, present: bool) -> bool {
        self.pays()
            && self.at / 86_400 == today
            && (self.paid.is_some() || self.refund_payment.is_none())
            && self.stands(present)
    }

    /// Whether it still stands for its withdrawal: paid, being paid, or held
    /// and not paid back (a refunded coin stays in the wallet's history).
    pub(super) fn stands(&self, present: bool) -> bool {
        self.paid.is_some() || self.sending.is_some() || (present && self.refund_payment.is_none())
    }

    /// What `GET /payouts` reports of it, `present` if the wallet holds it
    /// and `credited` if it is credited (its sigil landed). It is
    /// `refunding` only once it can go back: a refund is made of it, or it
    /// is due back and credited. A coin due back still pending may yet
    /// never land, and be `lost`: until it lands it is reported `sending`,
    /// as before, rather than tell its payer it is coming back.
    pub(super) fn state(
        &self,
        now: u64,
        retry_secs: u64,
        present: bool,
        credited: bool,
    ) -> &'static str {
        if self.paid.is_some() {
            "paid"
        } else if self.refunded {
            "refunded"
        } else if self.refund_payment.is_some() {
            "refunding"
        } else if !present && self.sending.is_none() {
            // Never landed: nothing to pay out or return.
            "lost"
        } else if credited && self.refund_due(now, retry_secs) {
            "refunding"
        } else if self.refund.is_none() && !self.pays() {
            "kept"
        } else {
            "sending"
        }
    }
}

/// The gap after `failures` failed attempts: 5 s, doubling, at most two
/// minutes.
pub(super) fn backoff(failures: u32) -> u64 {
    5u64.saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(MAX_BACKOFF_SECS)
}

impl Checkpoint {
    pub(super) fn after(self, line: &[u8]) -> Self {
        Self {
            lines: self.lines + 1,
            head: hash(Untagged, &[&self.head[..], line]),
        }
    }
}

impl WalletMark {
    pub(super) fn new(at: Checkpoint) -> Self {
        Self {
            payout_log: MarkedCheckpoint {
                lines: at.lines,
                head: hex::encode(at.head),
            },
        }
    }

    pub(super) fn checkpoint(&self) -> anyhow::Result<Checkpoint> {
        Ok(Checkpoint {
            lines: self.payout_log.lines,
            head: digest(&self.payout_log.head)?,
        })
    }
}

impl Book {
    /// Replay `path`, or start one there; `None` keeps the book in memory. A
    /// torn last line, from a crash in the middle of an append, was never
    /// in effect: it is cut off, so the next append starts a line of its own.
    /// A log on disk must be of LND node `node` and of the Glass wallet
    /// whose account identity is `wallet`, as its first line names them,
    /// and reach `expected`, the checkpoint that wallet was last saved at,
    /// if any.
    pub(super) fn open(
        path: Option<&Path>,
        chain: Chain,
        network: NetworkId,
        expected: Option<Checkpoint>,
        node: &str,
        wallet: &Digest,
    ) -> anyhow::Result<Self> {
        let wallet = hex::encode(wallet);
        let mut book = Self {
            coins: Vec::new(),
            by_coin: HashMap::new(),
            by_withdrawal: HashMap::new(),
            file: None,
            write_failed: false,
            chain,
            network,
            at: Checkpoint::default(),
            // A new log's, until its first line says otherwise.
            scanned: None,
            caught_up: false,
            seen: HashMap::new(),
            attempts: HashMap::new(),
            unaccounted: BTreeSet::new(),
            payers: HashMap::new(),
            paused: None,
            arrived: HashMap::new(),
        };
        let mut reached = expected.is_none_or(|expected| expected == book.at);
        let Some(path) = path else {
            return Ok(book);
        };
        if path.exists() {
            let mut reader = BufReader::new(File::open(path)?);
            let mut complete = 0u64;
            let mut number = 0;
            let mut torn = false;
            loop {
                let mut line = Vec::new();
                let read = reader.read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                number += 1;
                // Only a last line with no newline is torn: an append is
                // written whole, its newline last. A whole line that does not
                // parse, the last one too, is a record this binary cannot
                // read, and refuses the log.
                if line.last() != Some(&b'\n') {
                    torn = true;
                    break;
                }
                let entry = serde_json::from_slice::<Entry>(&line).map_err(|e| {
                    anyhow::anyhow!("{}:{number} is not a payout record: {e}", path.display())
                })?;
                match (number, entry) {
                    (
                        1,
                        Entry::Format {
                            version,
                            node: paid_through,
                            wallet: paid_from,
                        },
                    ) => {
                        anyhow::ensure!(
                            version == LOG_FORMAT,
                            "{} is a payout log of format {version}, not {LOG_FORMAT}: it \
                             records payouts, so it is neither replayed nor set aside; settle \
                             it, then move it away",
                            path.display()
                        );
                        anyhow::ensure!(
                            paid_through == node,
                            "{} pays through Lightning node {paid_through}, not {node}: that \
                             node's payments are the only record of payouts the log may have \
                             lost, so it is not continued over another; bring that node back, \
                             or settle the log's coins with it by hand",
                            path.display()
                        );
                        // A fresh wallet has no checkpoint to hold the log
                        // to: without this, it would take over the log's
                        // coins, which another wallet holds, report them
                        // lost and strand their refunds.
                        let paid_from = paid_from.with_context(|| {
                            format!(
                                "{} names no Glass wallet whose coins it records: a log of an \
                                 earlier build, which records payouts, so it is neither \
                                 replayed nor set aside; settle it, then move it away",
                                path.display()
                            )
                        })?;
                        anyhow::ensure!(
                            paid_from == wallet,
                            "{} records the coins of Glass wallet {paid_from}, not {wallet}: \
                             only that wallet holds them, to pay out or return, so the log is \
                             not continued with another; bring that wallet back, or settle \
                             the log's coins with it by hand",
                            path.display()
                        );
                    }
                    (1, _) => anyhow::bail!(
                        "{} is a payout log of an earlier format, not {LOG_FORMAT}: it records \
                         payouts, so it is neither replayed nor set aside; settle it, then move \
                         it away",
                        path.display()
                    ),
                    (_, Entry::Format { .. }) => {
                        anyhow::bail!("{}:{number} names the log's format again", path.display())
                    }
                    (_, entry) => book
                        .apply(entry)
                        .with_context(|| format!("{}:{number}", path.display()))?,
                }
                complete += read as u64;
                book.at = book.at.after(&line);
                reached |= expected == Some(book.at);
            }
            anyhow::ensure!(
                reached,
                "{} does not reach the point its wallet was last saved at (line {}): an older \
                 copy of the payout log, or another service's, would pay again what it no longer \
                 records; restore the log the wallet was saved with, or settle its coins with LND \
                 by hand before starting over with a new wallet",
                path.display(),
                expected.map_or(0, |e| e.lines)
            );
            // Cut off only once the log is known to be the one to go on
            // with: a refused log is left whole, its last line too, for the
            // operator to settle it by.
            if torn {
                eprintln!(
                    "lightning: cutting off a torn last line of {}",
                    path.display()
                );
                let file = OpenOptions::new()
                    .write(true)
                    .open(path)
                    .with_context(|| format!("opening {}", path.display()))?;
                file.set_len(complete)
                    .and_then(|()| file.sync_all())
                    .with_context(|| format!("cutting off {}", path.display()))?;
            }
        }
        // No log at all, where its wallet was saved at a point of one.
        anyhow::ensure!(
            reached,
            "{} is missing, but its wallet was saved at line {} of it: restore the payout \
             log, or settle its coins with LND by hand before starting over with a new wallet",
            path.display(),
            expected.map_or(0, |e| e.lines)
        );
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        // A new log, or one whose only line was torn, starts with its format.
        if file.metadata()?.len() == 0 {
            let mut line = serde_json::to_vec(&Entry::Format {
                version: LOG_FORMAT,
                node: node.to_owned(),
                wallet: Some(wallet),
            })?;
            line.push(b'\n');
            file.write_all(&line)
                .and_then(|()| file.sync_data())
                .with_context(|| format!("writing {}", path.display()))?;
            book.at = book.at.after(&line);
        }
        book.file = Some(file);
        Ok(book)
    }

    /// When coin `coin` was first taken in, if the log records it
    /// ([`Entry::Arrived`]).
    pub(super) fn arrived(&self, coin: &Digest) -> Option<u64> {
        self.arrived.get(coin).copied()
    }

    pub(super) fn coin(&self, coin: &Digest) -> Option<&Coin> {
        self.by_coin.get(coin).map(|&i| &self.coins[i])
    }

    /// Every hash coin `coin` was attempted at, whatever became of the
    /// attempt.
    pub(super) fn attempted(&self, coin: &Digest) -> Vec<Digest> {
        self.attempts
            .get(&base64_std(&super::pay::tag(coin)))
            .cloned()
            .unwrap_or_default()
    }

    /// The coin whose attempt at payment hash `hash` is under way, or that
    /// was paid on it: one payment per hash, whichever coin it is for.
    pub(super) fn payer(&self, hash: &Digest) -> Option<Digest> {
        self.payers.get(hash).copied()
    }

    /// A payout LND holds carrying this service's tag that the log does not
    /// account for, by its hash: a payout is the log's only as an attempt
    /// of the coin whose tag it carries, as an invoice can fail for one coin
    /// and pay for another, so a hash alone, attempted by some coin, does
    /// not account for it ([`Self::attempted`]).
    pub(super) fn unaccounted(&self) -> Option<Digest> {
        self.unaccounted.first().map(|(_, hash)| *hash)
    }

    /// The hashes LND is asked about before `coin` goes back: every one it
    /// was attempted at ([`Self::attempted`]) and a pasted invoice's own.
    pub(super) fn refund_lookups(&self, coin: &Coin) -> Vec<Digest> {
        // A paid coin returns only unused fees. Its successful hash is
        // expected to carry its tag; check the other attempts as usual.
        let mut hashes = self.attempted(&coin.coin);
        if let Some(Destination::Invoice { payment_hash, .. }) = &coin.destination
            && let Ok(hash) = digest(payment_hash)
            && !hashes.contains(&hash)
        {
            hashes.push(hash);
        }
        if let Some(paid) = &coin.paid {
            hashes.retain(|hash| *hash != paid.hash);
        }
        hashes
    }

    pub(super) fn coin_mut(&mut self, coin: &str) -> anyhow::Result<&mut Coin> {
        let coin = digest(coin)?;
        let index = *self
            .by_coin
            .get(&coin)
            .with_context(|| format!("no coin {}", hex::encode(coin)))?;
        Ok(&mut self.coins[index])
    }

    /// The coins of `withdrawal`, in the order received. A withdrawal is
    /// the 16 bytes its id spells in hex, in whatever letter case: the id
    /// is kept and looked up in lower case, so a coin naming one in another
    /// case is a coin of the same withdrawal, which one coin pays.
    pub(super) fn withdrawal(&self, withdrawal: &str) -> impl Iterator<Item = &Coin> {
        self.by_withdrawal
            .get(&withdrawal.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .map(|&i| &self.coins[i])
    }

    /// Write `entry` durably, then put it in effect. Nothing is put in
    /// effect after a failed write, and every later write is refused.
    pub(super) fn record(&mut self, entry: Entry) -> io::Result<()> {
        if self.write_failed {
            return Err(io::Error::other("the payout log could not be written"));
        }
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        if let Some(file) = &mut self.file
            && let Err(e) = file.write_all(&line).and_then(|()| file.sync_data())
        {
            self.write_failed = true;
            return Err(e);
        }
        self.at = self.at.after(&line);
        self.apply(entry).map_err(io::Error::other)
    }

    pub(super) fn apply(&mut self, entry: Entry) -> anyhow::Result<()> {
        match entry {
            Entry::Format { .. } => {
                anyhow::bail!("the log's format is named only on its first line")
            }
            Entry::Arrived { coin, at } => {
                let coin = digest(&coin)?;
                // Its first time stands: a second would move it.
                anyhow::ensure!(
                    !self.arrived.contains_key(&coin),
                    "coin {} arrives twice",
                    hex::encode(coin)
                );
                self.arrived.insert(coin, at);
            }
            Entry::Received {
                fee_cap_sats,
                coin,
                at,
                amount,
                network,
                withdrawal,
                destination,
                refund,
                returned,
            } => {
                // Kept in lower case ([`Self::withdrawal`]).
                let withdrawal = withdrawal.map(|id| id.to_ascii_lowercase());
                let coin = digest(&coin)?;
                // A coin is decided once: a coin seen again is the same coin.
                anyhow::ensure!(
                    !self.by_coin.contains_key(&coin),
                    "coin {} is received twice",
                    hex::encode(coin)
                );
                let refund = refund
                    .map(|refund| PaymentRequest::parse(&refund, self.chain, self.network))
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("refund request: {e}"))?;
                let index = self.coins.len();
                if let Some(withdrawal) = &withdrawal {
                    self.by_withdrawal
                        .entry(withdrawal.clone())
                        .or_default()
                        .push(index);
                }
                self.by_coin.insert(coin, index);
                self.coins.push(Coin {
                    fee_cap_sats,
                    coin,
                    at,
                    amount,
                    network,
                    withdrawal,
                    destination,
                    refund,
                    returned,
                    sending: None,
                    failures: 0,
                    last_failure: None,
                    paid: None,
                    refund_payment: None,
                    refunded: false,
                    busy: false,
                });
            }
            Entry::Sending {
                coin,
                at: _,
                invoice,
                hash,
                node,
                fee_limit_sats,
            } => {
                let hash = digest(&hash)?;
                let held = self.coin_mut(&coin)?;
                let tag = base64_std(&super::pay::tag(&held.coin));
                let attempted = self.attempts.entry(tag.clone()).or_default();
                if !attempted.contains(&hash) {
                    attempted.push(hash);
                }
                self.unaccounted.remove(&(tag, hash));
                let held = self.coin_mut(&coin)?;
                let payer = held.coin;
                self.payers.entry(hash).or_insert(payer);
                let held = self.coin_mut(&coin)?;
                held.sending = Some(Attempt {
                    submitted: None,
                    invoice,
                    hash,
                    node,
                    fee_limit_sats,
                });
            }
            Entry::Failed { coin, at, reason } => {
                let coin = self.coin_mut(&coin)?;
                let failed = coin.sending.take().map(|attempt| (attempt.hash, coin.coin));
                coin.failures += 1;
                coin.last_failure = Some((at, reason));
                // The hash is free again for another coin, as before.
                if let Some((hash, payer)) = failed
                    && self.payers.get(&hash) == Some(&payer)
                {
                    self.payers.remove(&hash);
                }
            }
            Entry::Paid {
                coin,
                preimage,
                fee_msat,
                ..
            } => {
                let coin = self.coin_mut(&coin)?;
                let attempt = coin
                    .sending
                    .take()
                    .context("a payment settled with no attempt")?;
                coin.paid = Some(Settled {
                    hash: attempt.hash,
                    invoice: attempt.invoice,
                    preimage,
                    fee_msat,
                });
            }
            Entry::Refunding { coin, payment, .. } => {
                self.coin_mut(&coin)?.refund_payment = Some(payment);
            }
            Entry::Unrefunded { coin } => {
                self.coin_mut(&coin)?.refund_payment = None;
            }
            Entry::Paused { reason, .. } => {
                self.paused.get_or_insert(reason);
            }
            Entry::Scanned { to } => {
                self.scanned = Some(self.scanned.map_or(to, |scanned| scanned.max(to)));
            }
            Entry::Settled { to } => {
                self.scanned = Some(self.scanned.map_or(to, |scanned| scanned.max(to)));
                // Every payout seen so far is at an index up to `to`, LND's
                // latest when this was logged: an earlier wallet's, settled.
                self.unaccounted.clear();
            }
            Entry::Seen {
                record,
                hash,
                invoice,
            } => {
                let hash = digest(&hash)?;
                let seen = self.seen.entry(record.clone()).or_default();
                if !seen.iter().any(|(known, _)| *known == hash) {
                    seen.push((hash, invoice));
                    if !self
                        .attempts
                        .get(&record)
                        .is_some_and(|attempted| attempted.contains(&hash))
                    {
                        self.unaccounted.insert((record, hash));
                    }
                }
            }
            Entry::Returned { coin, reason, .. } => {
                let coin = self.coin_mut(&coin)?;
                anyhow::ensure!(
                    coin.sending.is_none() && coin.paid.is_none(),
                    "a coin returned with a payment under way or made"
                );
                coin.returned = Some(reason);
            }
        }
        Ok(())
    }

    // Lifetime authorization is conservative. Reserve the whole coin
    // (including the approved fee cap) while it can still be sent. Paid
    // and unresolved attempts remain reserved even if the coin disappears.
    pub(super) fn reserved(&self) -> u128 {
        self.coins
            .iter()
            .filter(|c| {
                c.pays() && (c.paid.is_some() || c.sending.is_some() || c.refund_payment.is_none())
            })
            .map(|c| u128::from(c.amount))
            .sum()
    }

    /// What the coins received on the UTC day `now` is in are paid out
    /// for, of those that stand, `present` naming the coins held.
    pub(super) fn paid_on(&self, now: u64, present: &HashSet<Digest>) -> u128 {
        let today = now / 86_400;
        self.coins
            .iter()
            .filter(|coin| coin.counts_on(today, present.contains(&coin.coin)))
            .map(|coin| u128::from(coin.amount))
            .sum()
    }
}
