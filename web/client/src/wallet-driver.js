import { activityHistory } from "./activity.js";
import { isIntent } from "./payment-intent.js";
import { requireView, sameView, walletChanged } from "./wallet-view.js";

// App orchestration over the wallet SDK. Browser initialization supplies the
// lock, current wallet and network adapters; tests import this same driver.
// Signed account transitions and persistence remain in WalletService.
// `viewOf(wallet)` is the view token of the wallet open (wallet-view.js),
// called only inside a turn.
export function createWalletDriver({
  locked, getWallet, publicationRetries, network, couriersUsed, emitWalletEvent,
  parseRequest, ensureReady, defaultCourier, giftSecret, viewOf,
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

  // `fn(wallet)` in a wallet turn, if the wallet is still the one `view`
  // names: checked once the lock has reconciled and reopened the keyfile,
  // before `fn` runs, so another tab's replacement, a same-seed one
  // included, is refused (`walletChanged`) before anything is read or sent.
  // A missing or malformed view is a TypeError, rejected before any turn.
  function bound(view, fn) {
    let expected;
    try {
      expected = requireView(view);
    } catch (e) {
      return Promise.reject(e);
    }
    return serialized(() => {
      // No wallet open (another tab removed it), or none whose metadata
      // generation this turn could read: the wallet `view` names is not
      // known to be the one here, and the screen that holds it is told so
      // (`walletChanged`), as for any other.
      const wallet = getWallet();
      if (!wallet) throw walletChanged();
      const now = viewOf(wallet);
      if (now.generation === null || !sameView(now, expected)) throw walletChanged();
      return fn(wallet);
    });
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
  async function payItems(view, items, beforePay) {
    let outcome = "not-made";
    try {
      return await bound(view, async (wallet) => {
        beforePay?.();
        const before = sentIds(wallet);
        outcome = "unknown";
        try {
          const payment = await wallet.pay(items, 0);
          outcome = "made";
          return payment;
        } catch (error) {
          if (Array.isArray(error?.paidIntents) && error.paidIntents.length) {
            // Made by an earlier call under these intents; nothing now,
            // for any recipient of this call.
            outcome = "not-made";
          } else if (error?.reviewPayment) {
            outcome = "unknown";
          } else if (Array.isArray(error?.paymentIds) && error.paymentIds.length) {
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
      await step(() => w.ratchet(Boolean(publicationRetries.failure(w)))).catch(async (e) => {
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
    // The courier the contacts' cards name too: a restored browser has not
    // chosen it, and its mailboxes are collected there.
    const couriers = [...new Set([...couriersUsed(), await step(() => w.contacts_courier())].filter(Boolean))];
    if (couriers.length) {
      // Payments pending for this wallet, requests sent to it (the newest
      // too, since the wallet keeps only so many), introductions, and the
      // contacts' state, which an acceptance or update changes, and the
      // outcomes of the requests between them and this wallet, which a
      // decline or a cancellation changes.
      const mail = () => step(() => JSON.stringify([
        w.incoming().length, w.requests().at(-1)?.request, w.introductions(), w.contacts(),
        w.sent_requests().map((r) => [r.hash, r.state]), w.received_requests().map((r) => [r.id, r.state]),
      ]));
      const before = await mail();
      // The wallet's own courier stays, so no card or request names another.
      await step(async () => {
        w.set_collect_couriers(couriers);
        await w.receive().catch(() => {});
      });
      if ((await mail()) !== before) emitWalletEvent({ type: "mail_arrived" });
    }
  }

  // Manual operator-recovery retry submits the existing pending transaction
  // of the wallet `view` names, which the screen offering it showed.
  function retryPublication(view) {
    return bound(view, async (w) => {
      if (!w.ratchet_pending()) return;
      const published = await w.publish();
      publicationRetries.clear(w);
      return published;
    });
  }

  // A payment intent (payment-intent.js) as the wasm pays it: its request,
  // amount, disclosure and id, and whether its request must still be open.
  async function itemOf(intent) {
    if (!isIntent(intent)) throw new TypeError("A payment intent is required");
    const parsed = await parseRequest(intent.to);
    return {
      to: intent.to, amount: intent.amount, manual: !parsed.courier,
      disclosure: { tell: intent.disclosure.tell, attach: intent.disclosure.attach }, intent: intent.id,
      ...(intent.requireUnpaid ? { require_unpaid: true } : {}),
      ...(intent.listed ? { listed: intent.listed } : {}),
    };
  }

  // Pay `intent`, the payment a review confirmed, in the wallet `view`
  // names: the one whose screen it was reviewed on (`intent.view`).
  async function pay(view, intent, { beforePay } = {}) {
    return (await payMany(view, [intent], { beforePay }))[0];
  }

  // Pay the reviewed `intents` on one sigil, all of the wallet `view` names.
  async function payMany(view, intents, { beforePay } = {}) {
    let items;
    try {
      requireView(view);
      if (!Array.isArray(intents) || !intents.length) throw new TypeError("A payment intent is required");
      // Each was reviewed on the screen of the wallet paying it.
      if (intents.some((intent) => !sameView(intent?.view, view))) throw walletChanged();
      items = await Promise.all(intents.map(itemOf));
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    const payment = await payItems(view, items, beforePay);
    return payment.ids.map(String);
  }

  // Preserve the gift handle before paying; one wallet turn owns the
  // before/after check even when another tab could otherwise make a payment.
  async function giveGift(view, sats, onSecret) {
    requireView(view);
    const amount = Number(sats || 0);
    if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
    if (!defaultCourier) throw new Error("This network has no courier to send a gift through");
    await ensureReady();
    const secret = giftSecret();
    onSecret(secret);
    return bound(view, async (w) => {
      // Keep the baseline, payment and failure check in one wallet turn.
      // Another tab's unrelated payment must not look like this gift's send.
      // A wallet that replaced the giver's pays nothing: the entry saved
      // above stays, unfunded, to be removed from Activity.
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

  // The history and the contacts, with the view of the turn that read them,
  // which every action on what they show takes.
  async function getHistory(limit = 20) {
    const snapshot = await serialized(() => {
      const w = requireWallet();
      return {
        view: viewOf(w),
        history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), requests: w.requests(),
        contacts: w.contacts(), introductions: w.introductions(),
        sentRequests: w.sent_requests(), receivedRequests: w.received_requests(), publicationFailure: publicationRetries.failure(w),
      };
    });
    return { ...activityHistory(snapshot, limit), publicationFailure: snapshot.publicationFailure, view: snapshot.view };
  }

  return { serialized, bound, requireWallet, cycle, retryPublication, pay, payMany, giveGift, getHistory };
}
