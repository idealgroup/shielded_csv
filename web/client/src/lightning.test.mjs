import assert from "node:assert/strict";
import test from "node:test";
import { makeView, requireView, sameView, walletChanged } from "./wallet-view.js";

import {
  LIGHTNING_LOOKUP_MS, createLightning, isLightningInvoice, lightningAddress, lightningAddressLimits, lightningAddressRange, lightningAddressRefusal, lightningDescription,
  lightningLabel, lightningMemo, lightningRefusal, lightningTotalRefusal, openLightning,
} from "./lightning.js";
import { createWithdrawalTokens, settleTokens, withdrawWithTokens } from "./withdraw.js";

function queued() {
  let queue = Promise.resolve();
  return (fn) => {
    const run = queue.then(fn, fn);
    queue = run.catch(() => {});
    return run;
  };
}

// The wallet's turn as the app runs it: one at a time, each taking whichever
// wallet is installed when its turn comes. `bound` and `attempt` are the
// driver's: a turn that runs only while the wallet installed is the one the
// view names, and a payment's failure carrying what it made.
const viewOf = (w) => makeView(w.identity(), w.instance(), 1);
const viewAt = (identity, instance = "copy-1") => makeView(identity, instance, 1);
// `serialized`, when given, stands in for the wallet's lock.
function turns(installed, { serialized = queued() } = {}) {
  const bound = (view, fn) => {
    let expected;
    try { expected = requireView(view); } catch (e) { return Promise.reject(e); }
    return serialized(() => {
      if (!sameView(viewOf(installed.wallet), expected)) throw walletChanged();
      return fn(installed.wallet);
    });
  };
  const attempt = async (view, call) => {
    let outcome = "not-made";
    try {
      return await bound(view, async (wallet) => {
        outcome = "unknown";
        try { const made = await call(wallet); outcome = "made"; return made; }
        catch (e) { outcome = e?.paymentOutcome ?? "unknown"; throw e; }
      });
    } catch (e) {
      throw Object.assign(new Error(e?.message), { ...e, paymentOutcome: outcome });
    }
  };
  return { serialized, bound, attempt, viewOf, requireWallet: () => installed.wallet };
}

const METADATA = JSON.stringify([["text/identifier", "refund@lnurl.mutinynet.com"], ["text/plain", "Sats for refund"]]);

function sdkWallet(identity, { pay, instance = "copy-1" } = {}) {
  const calls = [];
  const sent = [{ id: 1, direction: "sent" }];
  return {
    calls,
    sent,
    identity: () => identity,
    instance: () => instance,
    history: () => sent,
    lightning_terms: async () => ({ network: "signet", min_sats: 100, max_sats: 20000, fee_limit_sats: 10, retry_secs: 600, courier: "https://courier.test" }),
    lightning_address: async (name) => { calls.push(["address", name]); return { address: name, min_msat: 1000, max_msat: 5000000, metadata: METADATA }; },
    parse_lightning_invoice: (text, network) => { calls.push(["invoice", text, network]); return { invoice: text, expires_at: 2000000000 }; },
    pay_lightning: async (...args) => {
      calls.push(["pay", ...args]);
      if (pay) return pay(sent);
      return { to: args[0], amount: Number(args[1]), state: "sending" };
    },
    lightning_payments: async (refresh) => { calls.push(["payments", refresh]); return []; },
    lightning_statuses: async () => { calls.push(["statuses"]); return [{ id: "p" }]; },
    apply_lightning_statuses: async (statuses) => { calls.push(["apply", statuses]); return []; },
  };
}

test("terms name the view of the wallet that gave them, and a payment goes through the Lightning payout service with no token", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const lightning = createLightning({ ...turns(installed), rails: { available: true } });
  const terms = await lightning.terms(viewAt("wallet-a"));
  assert.equal(terms.view, viewAt("wallet-a"));
  assert.equal(terms.network, "signet");
  await lightning.pay(terms.view, "lntbs1invoice", 12345);
  await lightning.pay(terms.view, "bob@pay.test", 5, METADATA);
  await lightning.list(terms.view, true);
  const [first, second, ...rest] = installed.wallet.calls;
  // Each under an intent of its own.
  assert.match(first[4], /^lightning-[0-9a-f]{32}$/);
  assert.match(second[4], /^lightning-[0-9a-f]{32}$/);
  assert.notEqual(first[4], second[4]);
  assert.deepEqual([first.slice(0, 4), first[5], second.slice(0, 4), second[5]], [
    ["pay", "lntbs1invoice", 12345n, undefined], 0,
    ["pay", "bob@pay.test", 5n, METADATA], 0,
  ]);
  assert.deepEqual(rest, [
    ["statuses"],
    ["apply", [{ id: "p" }]],
  ]);
});

// A Storage as the browser's, kept across "reloads" (new adapters).
function memoryStorage() {
  const items = new Map();
  return {
    getItem: (key) => items.get(key) ?? null,
    setItem: (key, value) => { items.set(key, String(value)); },
    removeItem: (key) => { items.delete(key); },
  };
}

test("a payment whose outcome was never heard is asked again under its intent, a reload later even", async () => {
  const storage = memoryStorage();
  const intents = [];
  // The first attempt's answer is lost: the tab reloads while it is out.
  const lost = sdkWallet("wallet-a", { pay: () => new Promise(() => {}) });
  const first = createLightning({ ...turns({ wallet: lost }), rails: { available: true }, storage });
  const started = Promise.withResolvers();
  const originalPay = lost.pay_lightning;
  lost.pay_lightning = (...args) => { started.resolve(); return originalPay(...args); };
  first.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA);
  await started.promise;
  intents.push(lost.calls[0][4]);

  const reloaded = sdkWallet("wallet-a");
  const second = createLightning({ ...turns({ wallet: reloaded }), rails: { available: true }, storage });
  // Other terms, or another wallet's, are another payment.
  await second.pay(viewAt("wallet-a"), "bob@pay.test", 6, METADATA);
  intents.push(reloaded.calls.at(-1)[4]);
  // The same terms: the lost attempt's intent, and once answered it is
  // forgotten, so the next payment of them is new.
  await second.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA);
  intents.push(reloaded.calls.at(-1)[4]);
  await second.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA);
  intents.push(reloaded.calls.at(-1)[4]);
  assert.notEqual(intents[1], intents[0]);
  assert.equal(intents[2], intents[0]);
  assert.notEqual(intents[3], intents[0]);

  // A failure whose outcome is known forgets its intent; an unknown one
  // keeps it for the retry.
  const review = () => { throw Object.assign(new Error("interrupted"), { reviewPayment: true }); };
  const refused = (sent) => { throw new Error("refused"); };
  for (const [pay, kept] of [[review, true], [refused, false]]) {
    const store = memoryStorage();
    const wallet = sdkWallet("wallet-a", { pay });
    const lightning = createLightning({ ...turns({ wallet }), rails: { available: true }, storage: store });
    await assert.rejects(lightning.pay(viewAt("wallet-a"), "lntbs1invoice", 5));
    await assert.rejects(lightning.pay(viewAt("wallet-a"), "lntbs1invoice", 5));
    const sends = wallet.calls.filter(([call]) => call === "pay");
    assert.equal(sends[0][4] === sends[1][4], kept);
  }
});

test("reload during shared wallet save recovers the debit even after the address details change", async () => {
  const storage = memoryStorage();
  const committed = Promise.withResolvers();
  const wallet = sdkWallet("wallet-a");
  const stalled = createLightning({
    ...turns({ wallet }, { serialized: async (turn) => { await turn(); committed.resolve(); await new Promise(() => {}); } }),
    rails: { available: true }, storage,
  });
  stalled.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA);
  await committed.promise;
  const intent = wallet.calls[0][4];
  const journal = storage.getItem("glass_lightning_pending");
  for (const value of ["wallet-a", "bob@pay.test", METADATA]) assert.ok(!journal.includes(value));
  wallet.lightning_payments = async () => [{ intent, payment: 7, state: "sending" }];
  const resumed = createLightning({ ...turns({ wallet }), rails: { available: true }, storage });
  const payment = await resumed.pay(viewAt("wallet-a"), "BOB@pay.test", 5, "new details");
  assert.equal(payment.payment, 7);
  assert.equal(payment.recovered, true);
  assert.equal(wallet.calls.filter(([call]) => call === "pay").length, 1);
  // The UI has its result before the later cleanup task can erase the intent.
  assert.ok(storage.getItem("glass_lightning_pending").includes(intent));
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(storage.getItem("glass_lightning_pending"), null);
});

test("changed details need a separate authorization while a previous outcome is unknown", async () => {
  const wallet = sdkWallet("wallet-a", { pay: () => { throw Object.assign(new Error("interrupted"), { reviewPayment: true }); } });
  const lightning = createLightning({ ...turns({ wallet }), rails: { available: true }, storage: memoryStorage() });
  await assert.rejects(lightning.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA));
  const intent = wallet.calls[0][4];
  await assert.rejects(lightning.pay(viewAt("wallet-a"), "bob@pay.test", 5, "changed"), (e) => e.earlierIntent === intent && e.paymentOutcome === "not-made");
  assert.equal(wallet.calls.filter(([call]) => call === "pay").length, 1);
  wallet.cancel_unpaid_lightning = async (cancelled) => assert.equal(cancelled, intent);
  await lightning.forgetAttempt(viewAt("wallet-a"), intent);
  await assert.rejects(lightning.pay(viewAt("wallet-a"), "bob@pay.test", 5, "changed"));
  assert.notEqual(wallet.calls.at(-1)[4], intent);
});

test("journal write failures stop before spending", async () => {
  const wallet = sdkWallet("wallet-a");
  const storage = { ...memoryStorage(), setItem() { throw new Error("full"); } };
  const lightning = createLightning({ ...turns({ wallet }), rails: { available: true }, storage });
  await assert.rejects(lightning.pay(viewAt("wallet-a"), "bob@pay.test", 5, METADATA), (e) => /full/.test(e.message) && e.paymentOutcome === "not-made");
  assert.deepEqual(wallet.calls, []);
});

test("a slow payout service holds up no other wallet call while statuses are asked", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  let answer;
  installed.wallet.lightning_statuses = () => new Promise((resolve) => { answer = resolve; });
  const turn = turns(installed);
  const { serialized } = turn;
  const lightning = createLightning({ ...turn, rails: { available: true } });
  const listing = lightning.list(viewAt("wallet-a"), true);
  // Another call runs in its turn while the service has not answered.
  assert.equal(await serialized(() => "ran"), "ran");
  answer([{ id: "p" }]);
  await listing;
  assert.deepEqual(installed.wallet.calls.at(-1), ["apply", [{ id: "p" }]]);
  // Statuses asked for one wallet are not kept by another installed since.
  installed.wallet.lightning_statuses = () => {
    installed.wallet = sdkWallet("wallet-b");
    return [{ id: "p" }];
  };
  await assert.rejects(lightning.list(viewAt("wallet-a"), true), (e) => e.walletChanged);
  assert.deepEqual(installed.wallet.calls, []);
});

test("an address resolves through the Lightning payout service with its description", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const lightning = createLightning({ ...turns(installed), rails: { available: true } });
  const payee = await lightning.address("refund@lnurl.mutinynet.com");
  assert.equal(payee.description, "Sats for refund");
  assert.equal(payee.metadata, METADATA);
  await lightning.invoice("lntbs1invoice", "signet");
  assert.deepEqual(installed.wallet.calls, [["address", "refund@lnurl.mutinynet.com"], ["invoice", "lntbs1invoice", "signet"]]);
});

test("an answer for another Lightning address than the one asked is refused", async () => {
  const installed = { wallet: { ...sdkWallet("wallet-a"), lightning_address: async () => ({ address: "mallory@example.com", min_msat: 1000, max_msat: 5000000, metadata: METADATA }) } };
  const lightning = createLightning({ ...turns(installed), rails: { available: true } });
  await assert.rejects(lightning.address("bob@example.com"), /another address/);
  // The address kept is the one asked, in its canonical case.
  installed.wallet.lightning_address = async (name) => ({ address: name.toUpperCase(), min_msat: 1000, max_msat: 5000000, metadata: METADATA });
  assert.equal((await lightning.address(" Bob@Example.com ")).address, "bob@example.com");
});

// Whether `promise` settles before the timers already due have run: a turn
// queued behind a lookup that held it never does.
const settlesSoon = (promise) => Promise.race([promise.then(() => true), new Promise((resolve) => setTimeout(() => resolve(false), 20))]);

test("a lookup under way holds no wallet turn: a call queued meanwhile runs first", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const turn = turns(installed);
  const lightning = createLightning({ ...turn, rails: { available: true } });
  const answer = Promise.withResolvers();
  installed.wallet.lightning_address = () => answer.promise;
  const terms = Promise.withResolvers();
  installed.wallet.lightning_terms = () => terms.promise;
  const payee = lightning.address("refund@lnurl.mutinynet.com");
  const asked = lightning.terms(viewAt("wallet-a"));
  let settled = false;
  payee.finally(() => { settled = true; });
  asked.finally(() => { settled = true; });
  assert.equal(await settlesSoon(turn.serialized(() => "ran")), true, "a call queued behind the lookups runs while they are out");
  assert.equal(await settlesSoon(turn.bound(viewAt("wallet-a"), () => "ran")), true);
  assert.equal(settled, false, "the lookups are still out");
  answer.resolve({ address: "refund@lnurl.mutinynet.com", min_msat: 1000, max_msat: 5000000, metadata: METADATA });
  terms.resolve({ network: "signet", min_sats: 100, max_sats: 20000 });
  assert.equal((await payee).description, "Sats for refund");
  const answered = await asked;
  assert.equal(answered.view, viewAt("wallet-a"));
  assert.equal(answered.network, "signet");
});

test("terms asked while the wallet is replaced are refused, never given for the wallet they were asked under", async () => {
  const a = sdkWallet("wallet-a");
  const installed = { wallet: a };
  const turn = turns(installed);
  const lightning = createLightning({ ...turn, rails: { available: true } });
  const answer = Promise.withResolvers();
  a.lightning_terms = () => answer.promise;
  const asked = lightning.terms(viewAt("wallet-a"));
  await turn.serialized(() => { installed.wallet = sdkWallet("wallet-b"); });
  answer.resolve({ network: "signet", min_sats: 100, max_sats: 20000 });
  await assert.rejects(asked, (e) => e.walletChanged === true);
  // Another copy of the same seed is another wallet too.
  installed.wallet = a;
  const again = Promise.withResolvers();
  a.lightning_terms = () => again.promise;
  const copy = lightning.terms(viewAt("wallet-a"));
  await turn.serialized(() => { installed.wallet = sdkWallet("wallet-a", { instance: "copy-2" }); });
  again.resolve({ network: "signet", min_sats: 100, max_sats: 20000 });
  await assert.rejects(copy, (e) => e.walletChanged === true);
  // A call with no view is refused before anything is asked.
  let askedService = false;
  installed.wallet.lightning_terms = async () => { askedService = true; return {}; };
  await assert.rejects(lightning.terms(undefined), TypeError);
  assert.equal(askedService, false);
});

test("a lookup the Lightning payout service does not answer is given up at its deadline, and a late answer changes nothing", async () => {
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  try {
    const installed = { wallet: sdkWallet("wallet-a") };
    let turnsTaken = 0;
    const queue = queued();
    const serialized = (fn) => { turnsTaken += 1; return queue(fn); };
    const lightning = createLightning({ ...turns(installed, { serialized }), rails: { available: true }, timeout: 10 });
    const address = Promise.withResolvers();
    const terms = Promise.withResolvers();
    installed.wallet.lightning_address = () => address.promise;
    installed.wallet.lightning_terms = () => terms.promise;
    await assert.rejects(lightning.address("refund@lnurl.mutinynet.com"), /Lightning payout service did not answer/);
    await assert.rejects(lightning.terms(viewAt("wallet-a")), /Lightning payout service did not answer/);
    // Late: one answer, one failure. Neither takes a turn or goes unhandled.
    address.resolve({ address: "refund@lnurl.mutinynet.com", min_msat: 1000, max_msat: 5000000, metadata: METADATA });
    terms.reject(new Error("too late"));
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.equal(turnsTaken, 0);
    assert.deepEqual(unhandled, []);
    // Thirty seconds unless told otherwise.
    assert.equal(LIGHTNING_LOOKUP_MS, 30_000);
  } finally {
    process.off("unhandledRejection", onUnhandled);
  }
});

test("a payment queued behind a restore does not spend from the replacement wallet", async () => {
  const a = sdkWallet("wallet-a");
  const b = sdkWallet("wallet-b");
  const installed = { wallet: a };
  const turn = turns(installed);
  const lightning = createLightning({ ...turn, rails: { available: true } });
  const { view } = await lightning.terms(viewAt("wallet-a"));
  a.calls.length = 0;
  const restore = turn.serialized(async () => { installed.wallet = b; });
  const payment = lightning.pay(view, "refund@lnurl.mutinynet.com", 1000);
  await restore;
  await assert.rejects(payment, (e) => e.walletChanged === true && e.paymentOutcome === "not-made");
  await assert.rejects(lightning.list(view, true), (e) => e.walletChanged === true);
  // A call with no view is a mistake in the caller, never a call to
  // whichever wallet is open.
  await assert.rejects(lightning.pay(undefined, "refund@lnurl.mutinynet.com", 1000), TypeError);
  assert.deepEqual(a.calls, []);
  assert.deepEqual(b.calls, []);
});

test("a failed payment says what it made", async () => {
  const refusal = (sent) => { throw Object.freeze(Object.assign(new Error("the previous payment is not in the ledger yet"), { publisherCode: "X" })); };
  const madeThenFailed = (sent) => { sent.push({ id: 2, direction: "sent" }); throw new Error("courier unreachable"); };
  const named = () => { throw Object.assign(new Error("publisher refused"), { paymentIds: [7] }); };
  // An earlier payment interrupted, or this one's storage unconfirmed: the
  // history alone cannot tell, so nothing is offered again.
  const review = () => { throw Object.assign(new Error("an earlier payment was interrupted"), { reviewPayment: true, paymentInterrupted: true }); };
  // The wallet's own word stands where it gives one.
  const said = (outcome) => () => { throw Object.freeze(Object.assign(new Error("refused"), { paymentOutcome: outcome })); };
  for (const [pay, made] of [[refusal, "not-made"], [madeThenFailed, "made"], [named, "made"], [review, "unknown"], [said("not-made"), "not-made"], [said("made"), "made"], [said("unknown"), "unknown"]]) {
    const installed = { wallet: sdkWallet("wallet-a", { pay }) };
    const lightning = createLightning({ ...turns(installed), rails: { available: true } });
    await assert.rejects(lightning.pay(viewAt("wallet-a"), "lntbs1invoice", 5), (e) => e.paymentOutcome === made);
  }
  // The binding's own error is left as it was, its fields carried over.
  const installed = { wallet: sdkWallet("wallet-a", { pay: refusal }) };
  const lightning = createLightning({ ...turns(installed), rails: { available: true } });
  await assert.rejects(lightning.pay(viewAt("wallet-a"), "lntbs1invoice", 5), (e) => e.publisherCode === "X" && /not in the ledger yet/.test(e.message));
  // A history that cannot be read leaves the outcome unknown.
  const unreadable = sdkWallet("wallet-a", { pay: refusal });
  unreadable.history = () => { throw new Error("locked"); };
  await assert.rejects(createLightning({ ...turns({ wallet: unreadable }), rails: { available: true } }).pay(viewAt("wallet-a"), "lntbs1invoice", 5), (e) => e.paymentOutcome === "unknown");
});

test("Lightning prefixes choose the signed-invoice parser without accepting Glass requests", () => {
  for (const invoice of ["lnbc1invoice", "lntb1invoice", "lntbs1invoice", "lnbcrt1invoice", "LIGHTNING:LNTBS1INVOICE"]) {
    assert.equal(isLightningInvoice(invoice), true);
  }
  for (const other of ["tscsv1request", "tb1qaddress", "lno1offer", ""]) assert.equal(isLightningInvoice(other), false);
  assert.equal(lightningAddress("LIGHTNING:Bob@Example.com"), "bob@example.com");
});

test("amounts are refused by the Lightning payout service's bounds and the address's own", () => {
  const terms = { min_sats: 100, max_sats: 20000 };
  const payee = { address: "bob@example.com", min_msat: 1000, max_msat: 5000000 };
  assert.match(lightningRefusal(terms, null, 99), /at least 100 over Lightning/);
  assert.match(lightningRefusal(terms, null, 20001), /at most 20000 over Lightning/);
  assert.equal(lightningRefusal(terms, null, 100), "");
  assert.match(lightningRefusal(terms, payee, 6000), /bob@example\.com takes at most 5000/);
  assert.equal(lightningAddressRefusal({ address: "x@y.co", min_msat: 1500, max_msat: 1900 }, 1), "x@y.co takes no whole-sat amount");
  assert.deepEqual(lightningAddressRange(terms, payee), { min: 100, max: 5000 });
  assert.deepEqual(lightningAddressRange(terms, { ...payee, max_msat: 10 ** 12 }), { min: 100, max: 20000 });
  // The limits as the wallet gives them, exact strings: an address that
  // takes any u64 of millisatoshis is bounded by the service alone.
  const open = { ...payee, min_msat: "1001", max_msat: "18446744073709551615" };
  assert.deepEqual(lightningAddressLimits(open), { min: 2, max: Number.MAX_SAFE_INTEGER });
  assert.deepEqual(lightningAddressRange(terms, open), { min: 100, max: 20000 });
  assert.equal(lightningRefusal(terms, open, 10_000), "");
});

test("descriptions come from the metadata's text/plain entry", () => {
  assert.equal(lightningDescription(METADATA), "Sats for refund");
  assert.equal(lightningDescription("not json"), "");
  assert.equal(lightningDescription(JSON.stringify([["text/identifier", "a@b.co"]])), "");
});

test("Activity says where each Lightning payment stands, and follows the open ones", () => {
  const address = { kind: "address", to: "bob@example.com" };
  assert.equal(lightningLabel({ ...address, state: "sending" }), "Paying over Lightning");
  assert.equal(lightningMemo({ ...address, state: "sending" }), "to bob@example.com");
  assert.equal(lightningMemo({ ...address, state: "sending", reason: "no route" }), "Retrying: no route");
  assert.equal(lightningLabel({ ...address, state: "paid" }), "Paid over Lightning");
  assert.equal(lightningLabel({ ...address, state: "refunding" }), "Lightning failed");
  assert.equal(lightningMemo({ ...address, state: "refunding" }), "Your coins are coming back");
  assert.equal(lightningLabel({ ...address, state: "refunded" }), "Lightning failed · coins returned");
  // A coin that never reached the service, and one the service holds and
  // cannot return, say so, and are still followed.
  assert.equal(lightningLabel({ ...address, state: "lost" }), "Lightning not paid");
  assert.equal(lightningMemo({ ...address, state: "lost", reason: "never landed" }), "It did not reach the service; nothing was paid");
  assert.equal(lightningLabel({ ...address, state: "kept" }), "Lightning not paid · coins held");
  assert.equal(lightningMemo({ ...address, state: "kept" }), "The service holds your coins and could not return them");
  assert.equal(lightningMemo({ ...address, state: "kept", reason: "no refund request" }), "The service holds your coins and could not return them: no refund request");
  for (const state of ["recorded", "sending", "refunding", "lost", "kept"]) assert.equal(openLightning(state), true, state);
  for (const state of ["paid", "refunded"]) assert.equal(openLightning(state), false, state);
});

// A routing fee quote is asked of the payout service the bridge's status
// names when it is asked (`rails.lightning`), as a payment reads it there:
// the network names no service of its own.
test("a routing fee quote is asked of the service the bridge names", async () => {
  const asked = [];
  const original = globalThis.fetch;
  globalThis.fetch = async (url, options) => {
    asked.push({ url, body: JSON.parse(options.body) });
    return Response.json({ fee_cap_sats: 3 });
  };
  try {
    const signals = [];
    const rails = { available: true, lightning: async (signal) => (signals.push(signal), "https://pay.test/lightning/") };
    const lightning = createLightning({ ...turns({ wallet: sdkWallet("wallet-a") }), rails });
    const signal = new AbortController().signal;
    assert.equal(await lightning.quote("bob@example.com", 2000, signal), 3);
    assert.deepEqual(asked, [{ url: "https://pay.test/lightning/fee-quote", body: { to: "bob@example.com", sats: 2000 } }]);
    assert.deepEqual(signals, [signal], "the bridge is asked under the quote's own signal");
    // A bridge that names no usable service gives no quote, and no service
    // is asked.
    const unnamed = createLightning({ ...turns({ wallet: sdkWallet("wallet-a") }), rails: { available: true, lightning: async () => { throw new Error("The bridge names no usable Lightning payout service"); } } });
    await assert.rejects(unnamed.quote("bob@example.com", 2000, signal), /names no usable Lightning payout service/);
    assert.equal(asked.length, 1);
  } finally {
    globalThis.fetch = original;
  }
});

// The service's reason for refusing a quote is given; anything else, or a
// reason that is not one short line of text, reads as no quote available.
test("a refused routing fee quote gives the service's reason", async () => {
  const original = globalThis.fetch;
  const answers = [
    new Response("Recipient amount outside payout limits after routing fee", { status: 422 }),
    new Response("<html>bad gateway</html>", { status: 422 }),
    new Response("Try again shortly", { status: 503 }),
  ];
  globalThis.fetch = async () => answers.shift();
  try {
    const rails = { available: true, lightning: async () => "https://pay.test/lightning" };
    const lightning = createLightning({ ...turns({ wallet: sdkWallet("wallet-a") }), rails });
    const signal = new AbortController().signal;
    await assert.rejects(lightning.quote("bob@example.com", 100, signal), { message: "Recipient amount outside payout limits after routing fee" });
    await assert.rejects(lightning.quote("bob@example.com", 100, signal), { message: "No routing fee quote available" });
    await assert.rejects(lightning.quote("bob@example.com", 100, signal), { message: "No routing fee quote available" });
  } finally {
    globalThis.fetch = original;
  }
});

// A total the routing fee comes out of must reach the minimum before any
// fee; at the minimum it is the quote's to say, since the cap can be nothing.
test("a Lightning total under the minimum is refused before a quote", () => {
  const terms = { min_sats: 100, max_sats: 20000 };
  assert.equal(lightningTotalRefusal(terms, null, 99), "Pay at least 100 over Lightning, plus the routing fee");
  assert.equal(lightningTotalRefusal(terms, null, 100), "");
  const payee = { address: "bob@example.com", min_msat: 150000, max_msat: 5000000 };
  assert.equal(lightningTotalRefusal(terms, payee, 120), "bob@example.com takes at least 150, plus the routing fee");
  assert.equal(lightningTotalRefusal(terms, payee, 150), "");
  const none = { address: "bob@example.com", min_msat: 5000, max_msat: 4000 };
  assert.equal(lightningTotalRefusal({ min_sats: 1 }, none, 2), "bob@example.com takes no whole-sat amount");
});

// Lightning at a service that takes a withdrawal token: the wallet records
// the token with the payment, as the wasm does (`withdrawal_token_used`).
test("a Lightning payment spends a token of the same store as a Bitcoin withdrawal, once", async () => {
  const gate = { issuer: "b", epoch: "one", key: "k", tokens: 1 };
  const recorded = new Set();
  const installed = { wallet: sdkWallet("wallet-a") };
  let fail = null;
  const paid = installed.wallet.pay_lightning;
  installed.wallet.pay_lightning = async (...args) => {
    if (fail) throw fail;
    if (args[6]) recorded.add(args[6]);
    return paid(...args);
  };
  const lightning = createLightning({ ...turns(installed), rails: { available: true } });
  const tokens = createWithdrawalTokens({ storage: memoryStorage() });
  tokens.save("wallet-a", gate, null, ["t0"]);
  const pay = (sats = 5) => withdrawWithTokens({
    withdraw: (token) => lightning.pay(viewAt("wallet-a"), "bob@pay.test", sats, METADATA, 0, sats, token),
    used: async (token) => recorded.has(token), tokens, owner: "wallet-a", gate, verify: true,
  });
  // Refused before anything is made: the token is given back.
  fail = new Error("the service is paused");
  await assert.rejects(pay(), /paused/);
  assert.equal(tokens.left("wallet-a", gate), 1);
  fail = null;
  await pay();
  assert.equal(installed.wallet.calls.at(-1).at(-1), "t0");
  assert.equal(tokens.left("wallet-a", gate), 0);
  // No other withdrawal, on either rail, is handed it.
  assert.equal(tokens.take("wallet-a", gate), null);
  await assert.rejects(pay(6), (e) => e.noTokens === true);
});

test("a token a found Lightning payment did not use is given back", async () => {
  const gate = { issuer: "b", epoch: "one", key: "k", tokens: 2 };
  const tokens = createWithdrawalTokens({ storage: memoryStorage() });
  tokens.save("me", gate, null, ["t0", "t1"]);
  const run = (used) => withdrawWithTokens({ withdraw: async () => ({ recovered: true }), used, tokens, owner: "me", gate, verify: true });
  await run(async () => false);
  assert.equal(tokens.left("me", gate), 2);
  // A wallet that cannot say leaves it used.
  await run(async () => { throw new Error("closed"); });
  assert.equal(tokens.left("me", gate), 1);
});

test("a payment recorded and never made gives its token back", async () => {
  const gate = { issuer: "b", epoch: "one", key: "k", tokens: 1 };
  const wallet = sdkWallet("wallet-a");
  const cancelled = [];
  let records = [
    { intent: "lightning-a", state: "recorded" }, { intent: "lightning-b", state: "sending", payment: 1 },
    { intent: "lightning-c", state: "recorded" }, { state: "recorded" },
  ];
  wallet.lightning_payments = async () => records;
  wallet.cancel_unpaid_lightning = async (intent) => {
    cancelled.push(intent);
    if (intent === "lightning-a") throw new Error("the earlier payment was made; check Activity");
    records = records.filter((r) => r.intent !== intent);
  };
  const lightning = createLightning({ ...turns({ wallet }), rails: { available: true } });
  const tokens = createWithdrawalTokens({ storage: memoryStorage() });
  tokens.save("wallet-a", gate, null, ["t0"]);
  tokens.take("wallet-a", gate, { reserve: true, now: 0 });
  await lightning.releaseUnpaid(viewAt("wallet-a"));
  assert.deepEqual(cancelled, ["lightning-a", "lightning-c"]);
  await settleTokens({ tokens, owner: "wallet-a", gate, used: async () => records.some((r) => r.intent === "lightning-c") });
  assert.equal(tokens.left("wallet-a", gate), 1);
});
