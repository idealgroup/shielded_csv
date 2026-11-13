// App orchestration over the wallet SDK. Browser initialization supplies the
// lock, current wallet and network adapters; tests import this same driver.
// Signed account transitions and persistence remain in WalletService.
export function createWalletDriver({
  locked, getWallet, publicationRetries, network, couriersUsed, emitWalletEvent,
  parseRequest, ensureReady, defaultCourier, giftSecret,
}) {
  let queue = Promise.resolve();

  // Every effect takes the latest wallet under the browser lock. Errors are
  // classified before that same turn releases it; later calls remain queued.
  function serialized(fn) {
    const call = () => locked(async () => {
      try {
        return await fn();
      } catch (e) {
        // Classify the refusal while this same wallet still holds the lock.
        // Neither another tab nor a replacement wallet can inherit its pause.
        const wallet = getWallet();
        if (wallet && e?.publisherCode === "PersistenceRequired") {
          publicationRetries.record(wallet, e);
        }
        throw e;
      }
    });
    const run = queue.then(call, call);
    queue = run.catch(() => {});
    return run;
  }

  function requireWallet() {
    const wallet = getWallet();
    if (!wallet) {
      throw new Error("Wallet is locked");
    }
    return wallet;
  }

  // Keep older confirmed deliveries running while the SDK guards pending
  // account transitions. A failed ratchet that changed account state stops.
  async function cycle() {
    const w = requireWallet();
    // A wallet installed between steps saves to the same storage: each step
    // checks `w` is still the wallet, so an old cycle stops instead of saving
    // over it.
    const step = (fn) =>
      serialized(() => {
        if (getWallet() !== w) throw new Error("Wallet was replaced");
        return fn();
      });
    // Coins a payment made whose publishing failed before it signed a sigil
    // (the vRPC or the publisher out of reach): publish them now, as that
    // payment meant to.
    if (!(await step(() => w.ratchet_pending())) && (await step(() => w.history())).some((t) => t.direction === "sent" && t.status === "pending")) {
      await step(() => w.publish()).catch(() => {});
    }
    if (await step(() => w.ratchet_pending())) {
      // A payment whose publisher never confirmed taking it (its answer was
      // lost): the same sigil is sent again, which a publisher that has it
      // answers with its receipt.
      if (!(await step(() => w.holds_receipt())) && !(await step(() => publicationRetries.failure(w)))) await step(() => w.publish()).catch(() => {});
      await step(() => w.ratchet()).catch(async (e) => {
        // A settled in-memory account whose save failed is not safe to deliver
        // from. Only an unchanged pending account can continue maintenance.
        if (!(await step(() => w.ratchet_pending()))) throw e;
      });
    }
    if (await step(() => w.ratchet_pending())) {
      // Tell the payees, once the publisher's receipt is in hand.
      await step(() => w.announce()).catch(() => {});
    }
    // These service calls still enforce the pending-publication guard. A refused
    // ledger update or receive must not prevent delivering older settled coins.
    // Confirmed payments' proofs come from the saved wallet alone, so they are
    // delivered even when the ledger state cannot move up.
    await step(() => w.update_ledger_state()).catch(() => {});
    const history = await step(() => w.history());
    for (const t of history.filter((t) => t.direction === "sent" && ["confirmed", "delivery_failed"].includes(t.status) && t.courier)) {
      try {
        await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
      } catch {
        if (getWallet() !== w) return;
        emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
      }
    }
    const couriers = couriersUsed();
    if (couriers.length) {
      // Payments announced and requests sent to this wallet, the newest
      // request too, since the wallet keeps only so many.
      const mail = () => step(() => `${w.incoming().length} ${w.requests().at(-1)?.request}`);
      const before = await mail();
      // One step, so no request is issued while another courier is set.
      await step(async () => {
        try {
          for (const courier of couriers) {
            w.set_courier(courier);
            await w.receive().catch(() => {});
          }
        } finally {
          w.set_courier(network.courier ?? undefined);
        }
      });
      if ((await mail()) !== before) emitWalletEvent({ type: "mail_arrived" });
    }
  }

  // Manual operator-recovery retry submits the existing pending transaction.
  function retryPublication() {
    return serialized(async () => {
      const w = requireWallet();
      if (!w.ratchet_pending()) return;
      const published = await w.publish();
      publicationRetries.clear(w);
      return published;
    });
  }

  async function pay(request, sats) {
    if (!request) throw new Error("a payment request is required");
    const amount = Number(sats || 0);
    if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
    const to = String(request).trim();
    const parsed = await parseRequest(to);
    const payment = await serialized(() =>
      requireWallet().pay([{ to, amount, download: !parsed.courier }], 0),
    );
    return String(payment.ids[0]);
  }

  async function payMany(recipients) {
    const items = await Promise.all(
      recipients.map(async ({ to, amount }) => {
        const request = await parseRequest(to);
        return { to: String(to).trim(), amount: Number(amount), download: !request.courier };
      }),
    );
    const payment = await serialized(() => requireWallet().pay(items, 0));
    return payment.ids.map(String);
  }

  // Preserve the gift handle before paying; one wallet turn owns the
  // before/after check even when another tab could otherwise make a payment.
  async function giveGift(sats, onSecret) {
    const amount = Number(sats || 0);
    if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
    if (!defaultCourier) throw new Error("This network has no courier to send a gift through");
    await ensureReady();
    const secret = giftSecret();
    onSecret(secret);
    return serialized(async () => {
      // Keep the baseline, payment and failure check in one wallet turn.
      // Another tab's unrelated payment must not look like this gift's send.
      const w = requireWallet();
      const sent = () => w.history().filter((t) => t.direction === "sent").length;
      const before = sent();
      try {
        await w.give(secret, defaultCourier, BigInt(amount), 0);
      } catch (e) {
        // Record the pause while locked, retaining the gift link when the
        // coin was created. Activity still exposes the publication failure.
        if (e?.publisherCode === "PersistenceRequired") publicationRetries.record(w, e);
        let after;
        try {
          after = sent();
        } catch {
          // The outcome is unknown. Surface the original error; the giver's
          // saved entry remains available rather than claiming success.
          throw e;
        }
        if (after <= before) throw e;
      }
      return secret;
    });
  }

  async function getHistory(limit = 20) {
    const { history, receipt, incoming, requests, publicationFailure } = await serialized(() => {
      const w = requireWallet();
      return { history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), requests: w.requests(), publicationFailure: publicationRetries.failure(w) };
    });
    // Announced by their payers once preconfirmed; not in the balance until
    // their proofs arrive.
    const announced = incoming.reverse().map((i) => ({
      id: `incoming-${i.coin}`,
      direction: "INCOMING",
      amount: Number(i.amount),
      counterparty: i.address,
      status: "PRECONFIRMED",
      type: "TRANSFER",
      created: isoTime(i.timestamp) ?? new Date().toISOString(),
      memo: "Not yet in balance",
    }));
    const transfers = history.map((t) => {
      const incoming = t.direction === "received";
      return {
        id: String(t.id),
        direction: incoming ? "INCOMING" : "OUTGOING",
        amount: Number(t.amount),
        status: ["confirmed", "delivered", "delivery_failed"].includes(t.status) ? "COMPLETED" : "PENDING",
        courier: t.courier ?? null,
        counterparty: t.counterparty,
        // The key the sigil finalising a sent payment exposes: public, on
        // chain, and how the explorer finds this wallet's own sigils.
        nullifier: t.nullifier ?? null,
        type: "TRANSFER",
        created: t.timestamp ? isoTime(t.timestamp) : null,
        memo: t.status === "delivery_failed"
          ? "Not delivered, retrying"
          : t.status === "confirmed" && !t.courier && !incoming
            ? "Share the proof"
            : t.status === "l2_confirmed"
              ? "L2 confirmed"
              : t.status === "published" && receipt
                ? "Preconfirmed"
                : null,
      };
    });
    // Requests sent to this wallet, found in its mailboxes this session.
    const requested = requests.map((r) => ({
      request: r.request,
      address: r.address,
      signer: r.signer ?? null,
      amount: r.amount ? Number(r.amount) : null,
      memo: r.memo ?? "",
      created: isoTime(r.timestamp) ?? new Date().toISOString(),
      paid: r.paid,
    }));
    return { transfers: [...announced, ...transfers].slice(0, limit), requested, publicationFailure };
  }

  function isoTime(seconds) {
    const date = new Date(Number(seconds) * 1000);
    return Number.isNaN(date.getTime()) ? null : date.toISOString();
  }

  return { serialized, requireWallet, cycle, retryPublication, pay, payMany, giveGift, getHistory };
}
