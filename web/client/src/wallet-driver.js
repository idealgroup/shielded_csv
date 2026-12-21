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
  // The calls made here and not yet settled, in the order made. They run
  // one at a time, each once those before it have settled, with one
  // exception. A routine call that stands aside while the tab is hidden
  // (wallet-lock.js, `standAside`) holds neither the lock nor a place in its
  // line, and the first urgent call behind it, past routine calls only,
  // runs meanwhile: a payment confirmed before the tab was hidden is not
  // held up by a read. Only a lock manager makes a call stand aside, and
  // both calls then run holding its lock, so still one at a time. The
  // routine call asks again once the tab is shown and the urgent calls that
  // went past it have settled; the calls behind it keep their order.
  const line = [];
  function next() {
    const head = line[0];
    if (!head) return;
    if (head.state === "queued") {
      head.state = "running";
      head.start();
    } else if (head.state === "aside") {
      if (head.shown && line.every((call) => call === head || call.state !== "running")) {
        head.state = "running";
        head.resume();
        return;
      }
      const urgent = line.find((call) => call.urgent);
      if (urgent?.state === "queued") {
        urgent.state = "running";
        urgent.start();
      }
    }
  }

  // Every effect takes the latest wallet under the browser lock. Errors are
  // classified before that same turn releases it; later calls remain queued.
  // `urgent`: a call that must finish, which a hidden tab still makes; the
  // lock holds a hidden tab's other calls until it is shown (wallet-lock.js).
  function serialized(fn, options) {
    const urgent = options?.urgent === true;
    const call = { urgent, state: "queued", shown: false, start: null, resume: null };
    // Resolves once the call may ask for the lock again: `whenVisible`
    // resolves once the tab is shown.
    const standAside = (whenVisible) => new Promise((resume) => {
      call.state = "aside";
      call.shown = false;
      call.resume = resume;
      whenVisible().then(() => {
        if (call.resume !== resume || call.state !== "aside") return;
        call.shown = true;
        next();
      });
      next();
    });
    const run = new Promise((start) => { call.start = start; }).then(() => locked(async () => {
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
    }, { urgent, standAside }));
    const settled = () => {
      call.state = "settled";
      line.splice(line.indexOf(call), 1);
      next();
    };
    run.then(settled, settled);
    line.push(call);
    next();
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
  function bound(view, fn, options) {
    const urgent = options?.urgent === true;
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
    }, { urgent });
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

  const OUTCOMES = new Set(["made", "not-made", "unknown"]);

  // What a payment the wallet was asked for did is the wallet's to say:
  // every refusal of its `pay` carries it (`paymentOutcome`), its typed
  // refusals (a disclosure changed, a request settled, a paid or
  // interrupted intent) as made nothing, whatever the history shows; one
  // that does not say (a failure in this tab after the call began) is
  // unknown. Before the call, nothing was asked: not made.
  //
  // `attempt(view, call, before)` is that for any spend: `call(wallet)`, a
  // payment or a withdrawal, in the turn of the wallet `view` names, after
  // `before(wallet)`; its failure carries what it made (`paymentOutcome`).
  async function attempt(view, call, before) {
    let outcome = "not-made";
    try {
      // A spend is urgent: once asked for, it is made in a tab hidden since.
      return await bound(view, async (wallet) => {
        await before?.(wallet);
        outcome = "unknown";
        try {
          const made = await call(wallet);
          outcome = "made";
          return made;
        } catch (error) {
          outcome = OUTCOMES.has(error?.paymentOutcome) ? error.paymentOutcome : "unknown";
          throw error;
        }
      }, { urgent: true });
    } catch (error) {
      // A lock adapter can also fail after the body returns. Retain the
      // outcome already established inside that turn rather than calling
      // a successfully made payment a preflight refusal.
      throw paymentFailure(error, outcome);
    }
  }
  const payItems = (view, items, beforePay) => attempt(view, (wallet) => wallet.pay(items, 0), beforePay);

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
    // refresh or receive must not prevent delivering older settled coins.
    // Refresh publications without asking for the wallet's next nullifier.
    await step(() => w.refresh_publications()).catch(() => {});
    const history = await step(() => w.history());
    // A payment whose courier refused it for a full mailbox or a rate limit
    // waits out the wallet's backoff (`delivery_deferred`).
    for (const t of history.filter((t) => t.direction === "sent" && t.confirmation === "confirmed" && !t.proof_delivered && t.courier && !t.delivery_deferred)) {
      try {
        await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
      } catch {
        if (getWallet() !== w) return;
        emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
      }
    }
    // The courier the contacts' cards name too: a restored browser has not
    // chosen it, and its mailboxes are collected there.
    const couriers = [...new Set([...couriersUsed(w), await step(() => w.contacts_courier())].filter(Boolean))];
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
    }, { urgent: true });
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

  // A tip to an X handle (`GlassWallet.tip`), in the wallet `view` names:
  // its kept bundle, a bundle of the account shown taken now, or escrow,
  // by the `route` the user confirmed (`"escrow"`; `"registered"` with the
  // `address` shown; or `"account"` with the `account` shown, `{ user_id,
  // key }`, for a registered handle shown with no address); the wallet
  // refuses it (`route_changed`) if the handle resolves elsewhere now.
  // Classified as any payment (`attempt`), in the same wallet turn.
  async function tip(view, handle, sats, { beforePay, route, address = null, account = null } = {}) {
    let amount;
    try {
      requireView(view);
      amount = Number(sats || 0);
      if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
      if (route !== "escrow" && !(route === "registered" && typeof address === "string") &&
          !(route === "account" && typeof account?.user_id === "string" && typeof account?.key === "string")) {
        throw new Error("a tip is paid by the route confirmed for it");
      }
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    return attempt(view, (wallet) =>
      wallet.tip(String(handle), BigInt(amount), 0, route, route === "registered" ? address : undefined,
        route === "account" ? account.user_id : undefined, route === "account" ? account.key : undefined), beforePay);
  }

  // A pasted list's tips (`GlassWallet.tip_many`) on one sigil, each
  // recipient tipped its own `amount`, in the wallet `view` names, classified as any payment (`attempt`);
  // `beforePay(wallet)` checks the saved list in the same turn.
  async function tipMany(view, batch, beforePay) {
    try {
      requireView(view);
    } catch (error) {
      throw paymentFailure(error, "not-made");
    }
    return attempt(view, (wallet) => wallet.tip_many(batch.id, batch.recipients), beforePay);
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
    // A wallet that replaced the giver's pays nothing: the entry saved
    // above stays, unfunded, to be removed from Activity.
    // Once funded, the gift is the link's whatever fails after (the lock's
    // own work as the turn ends): the link is returned, never that error.
    let funded = false;
    try {
      return await bound(view, async (w) => {
        try {
          await w.give(secret, defaultCourier, BigInt(amount), 0);
        } catch (e) {
          // Record the pause while locked, retaining the gift link when the
          // coin was created. Activity still exposes the publication failure.
          if (e?.publisherCode === "PersistenceRequired") publicationRetries.record(w, e);
          // Funded, as the wallet says (`paymentOutcome`): its coin is in the
          // wallet, and the link is the gift's. Otherwise the original error
          // stands, and the giver's saved entry remains, unclaimed as made.
          if (e?.paymentOutcome !== "made") throw e;
        }
        funded = true;
        return secret;
      }, { urgent: true });
    } catch (e) {
      if (funded) return secret;
      throw e;
    }
  }

  // The history and the contacts, with the view of the turn that read them,
  // which every action on what they show takes.
  async function getHistory(limit = 20) {
    const snapshot = await serialized(() => {
      const w = requireWallet();
      return {
        view: viewOf(w),
        history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), failed: w.failed_incoming(), requests: w.requests(),
        contacts: w.contacts(), introductions: w.introductions(), paidIntroduced: w.paid_introduced_requests(),
        sentRequests: w.sent_requests(), receivedRequests: w.received_requests(), publicationFailure: publicationRetries.failure(w),
      };
    });
    return { ...activityHistory(snapshot, limit), publicationFailure: snapshot.publicationFailure, view: snapshot.view };
  }

  return { serialized, bound, attempt, requireWallet, cycle, retryPublication, pay, payMany, tip, tipMany, giveGift, getHistory };
}
