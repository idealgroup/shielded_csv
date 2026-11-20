import { activityHistory } from "./activity.js";

// App orchestration over the wallet SDK. Browser initialization supplies the
// lock, current wallet and network adapters; tests import this same driver.
// Signed account transitions and persistence remain in WalletService.
export function createWalletDriver({
  locked, getWallet, publicationRetries, network, couriersUsed, emitWalletEvent,
  parseRequest, ensureReady, defaultCourier, giftSecret, walletIdentity,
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

  // The wallet a payment was asked of, read as the call begins and before
  // anything is awaited: its identity, or null where no wallet is open yet
  // (the app showing its cached view while the stored wallet opens). It is
  // the identity noted when the wallet was installed (`walletIdentity`), not
  // asked of the wallet here: outside its turn the wallet refuses to answer
  // while another call holds it, as the background cycle does for as long as
  // it waits on the network, and the check must not lapse then.
  function acting() {
    return walletIdentity() ?? null;
  }

  // The wallet under the lock, if it is still the one a payment was asked
  // of. A turn takes the latest keyfile, which is right for two tabs on one
  // wallet; but a wallet made on the login screen may be replaced by another
  // tab's restore until this tab has taken it, and coins the user meant to
  // send from the wallet shown must not leave the one that replaced it. The
  // identity derives from the seed, so the same wallet reopened passes.
  function walletActedOn(owner) {
    const wallet = requireWallet();
    if (owner !== null && wallet.identity() !== owner) {
      throw Object.assign(new Error("This wallet was replaced: check the wallet shown and send again"), { walletReplaced: true });
    }
    return wallet;
  }

  // Never mutate a binding's error: it may be frozen, and its publisher or
  // wallet-replacement metadata must survive the attempt classification.
  function paymentFailure(error, outcome) {
    const failure = new Error(error?.message ?? String(error), { cause: error });
    failure.name = error?.name ?? "Error";
    if (error !== null && (typeof error === "object" || typeof error === "function")) {
      for (const key of Reflect.ownKeys(error)) {
        if (key !== "cause" && key !== "paymentOutcome") {
          Object.defineProperty(failure, key, Object.getOwnPropertyDescriptor(error, key));
        }
      }
    }
    failure.paymentOutcome = outcome;
    return failure;
  }

  function sentIds(wallet) {
    try {
      const ids = wallet.history().filter((transfer) => transfer.direction === "sent").map((transfer) => {
        if (transfer.id === undefined || transfer.id === null) throw new Error("Missing payment id");
        return String(transfer.id);
      });
      return new Set(ids);
    } catch {
      return null;
    }
  }

  // Both history snapshots and the failure they describe belong to this
  // wallet turn. An unrelated payment can run only after this evidence is
  // captured, and cannot turn this attempt's refusal into a made payment.
  async function payItems(owner, items, beforePay, call = (wallet) => wallet.pay(items, 0)) {
    let outcome = "not-made";
    try {
      return await serialized(async () => {
        const wallet = walletActedOn(owner);
        beforePay?.();
        const before = sentIds(wallet);
        outcome = "unknown";
        try {
          const payment = await call(wallet);
          outcome = "made";
          return payment;
        } catch (error) {
          if (Array.isArray(error?.paymentIds) && error.paymentIds.length) {
            // WalletService names persisted coins even if reading history
            // has failed, so this attempt must not be made again.
            outcome = "made";
          } else {
            const after = sentIds(wallet);
            if (before && after) {
              if ([...after].some((id) => !before.has(id))) outcome = "made";
              else if (before.size === after.size && [...before].every((id) => after.has(id))) outcome = "not-made";
            }
          }
          throw error;
        }
      });
    } catch (error) {
      // A lock adapter can also fail after the body returns. Retain the
      // outcome already established inside that turn rather than calling
      // a successfully made payment a preflight refusal.
      throw paymentFailure(error, outcome);
    }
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
      // Retry pending handoffs without blocking older settled deliveries.
      await step(() => w.deliver_pending()).catch(() => {});
    }
    // These service calls still enforce the pending-publication guard. A refused
    // ledger update or receive must not prevent delivering older settled coins.
    // Confirmed payments' proofs come from the saved wallet alone, so they are
    // delivered even when the ledger state cannot move up.
    await step(() => w.update_ledger_state()).catch(() => {});
    const history = await step(() => w.history());
    for (const t of history.filter((t) => t.direction === "sent" && t.confirmation === "confirmed" && !t.proof_delivered && t.courier)) {
      try {
        await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
      } catch {
        if (getWallet() !== w) return;
        emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
      }
    }
    const couriers = couriersUsed(w);
    if (couriers.length) {
      // Payments pending for this wallet and requests sent to it, the newest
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

  async function pay(request, sats, { beforePay } = {}) {
    let owner, items;
    try {
      owner = acting();
      if (!request) throw new Error("a payment request is required");
      const amount = Number(sats || 0);
      if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
      const to = String(request).trim();
      const parsed = await parseRequest(to);
      items = [{ to, amount, download: !parsed.courier }];
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    const payment = await payItems(owner, items, beforePay);
    return String(payment.ids[0]);
  }

  async function payMany(recipients, { beforePay } = {}) {
    let owner, items;
    try {
      owner = acting();
      items = await Promise.all(
        recipients.map(async ({ to, amount }) => {
          const request = await parseRequest(to);
          return { to: String(to).trim(), amount: Number(amount), download: !request.courier };
        }),
      );
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    const payment = await payItems(owner, items, beforePay);
    return payment.ids.map(String);
  }

  // A tip to an X handle (`GlassWallet.tip`): its kept bundle, or escrow,
  // by the `route` the user confirmed (`"escrow"`, or `"registered"` with
  // the `address` shown); the wallet refuses it (`route_changed`) if the
  // handle resolves elsewhere now. Classified as any payment, in the same
  // wallet turn.
  async function tip(handle, sats, { beforePay, route, address = null } = {}) {
    let owner, amount;
    try {
      owner = acting();
      amount = Number(sats || 0);
      if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
      if (route !== "escrow" && !(route === "registered" && typeof address === "string")) {
        throw new Error("a tip is paid by the route confirmed for it");
      }
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    return payItems(owner, [], beforePay, (wallet) =>
      wallet.tip(String(handle), BigInt(amount), 0, route, route === "registered" ? address : undefined));
  }

  function tipMany(batch, beforePay) {
    return payItems(acting(), [], beforePay, (wallet) =>
      wallet.tip_many(batch.id, batch.recipients, BigInt(batch.amount)));
  }

  // Preserve the gift handle before paying; one wallet turn owns the
  // before/after check even when another tab could otherwise make a payment.
  async function giveGift(sats, onSecret) {
    const owner = acting();
    const amount = Number(sats || 0);
    if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
    if (!defaultCourier) throw new Error("This network has no courier to send a gift through");
    await ensureReady();
    const secret = giftSecret();
    onSecret(secret);
    return serialized(async () => {
      // Keep the baseline, payment and failure check in one wallet turn.
      // Another tab's unrelated payment must not look like this gift's send.
      // A wallet that replaced the giver's pays nothing: the entry saved
      // above stays, unfunded, to be removed from Activity.
      const w = walletActedOn(owner);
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
    const snapshot = await serialized(() => {
      const w = requireWallet();
      return { history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), requests: w.requests(), publicationFailure: publicationRetries.failure(w) };
    });
    return { ...activityHistory(snapshot, limit), publicationFailure: snapshot.publicationFailure };
  }

  return { serialized, requireWallet, cycle, retryPublication, pay, payMany, tip, tipMany, giveGift, getHistory };
}
