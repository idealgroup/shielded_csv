import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// The compiled wallet, as a tab that is closed or reloaded while `pay`
// waits on the publisher: the next open finds what the call had saved.
test("a pay cut short before signing is unmade when the wallet is next opened", async (t) => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  let reloads = 0;
  globalThis.location = { reload() { reloads++; } };
  const saved = new Map();
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  // The page events the wallet listens for, fired by hand below.
  const listeners = {};
  globalThis.addEventListener = (event, listener) => { listeners[event] = listener; };
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  const pause = () => new Promise((resolve) => nativeTimeout(resolve, 50));
  // The publisher is asked for its status after the coins are saved and
  // before anything is signed. It never answers; `abort` fails the request,
  // as the browser does to the requests of a page being left.
  let abort = null;
  globalThis.fetch = (request) => {
    assert.equal(request.url, "http://publisher.invalid/status");
    return new Promise((_, reject) => { abort = () => reject(new TypeError("Failed to fetch")); });
  };
  const keyfile = () => saved.get("glass_wallet_keyfile");
  const sent = (wallet) => wallet.history().filter((t) => t.direction === "sent").map((t) => t.status);
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
    const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
    const { wallet } = await GlassWallet.create(network);
    await wallet.mint(5n);
    const to = await wallet.new_request();
    // How a request stands carries its amounts as decimal strings, which
    // hold any total an address can receive, past a number's exact range.
    const status = wallet.request_status(to);
    assert.deepEqual([status.status, status.received, status.pending, status.payments], ["open", "0", "0", []]);
    const before = keyfile();
    // A payment is made only as reviewed: without its disclosure and intent
    // it is refused before the service is asked, and says it made nothing.
    for (const unreviewed of [{ to, amount: 1, manual: true }, { to, amount: 1, manual: true, intent: "no-disclosure" }, { to, amount: 1, manual: true, disclosure: { tell: null, attach: false } }]) {
      await assert.rejects(wallet.pay([unreviewed], 0), (e) => e.paymentOutcome === "not-made");
    }
    // A listing that does not read (not 32 bytes of hex) is refused before
    // the wallet is asked, as made nothing, not as an unknown outcome.
    for (const listed of [{ received: { contact: 1, hash: "zz" } }, { introduced: { card: "ab", hash: "00".repeat(32) } }]) {
      await assert.rejects(
        wallet.pay([{ to, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "listed", require_unpaid: true, listed }], 0),
        (e) => e.paymentOutcome === "not-made",
      );
    }
    assert.equal(keyfile(), before);

    // A request that fails while the page stays is the service's failure:
    // the zero-timeout pay returns it, naming the coin it keeps for the
    // wallet's own publishing, and the coin is there on the next open.
    let failure = null;
    wallet.pay([{ to, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "first" }], 0).catch((e) => { failure = e; });
    await pause();
    assert.notEqual(keyfile(), before, "the coin is saved before the publisher is asked");
    abort();
    await pause();
    assert.deepEqual(failure?.paymentIds, [0]);
    const kept = await GlassWallet.open(network);
    assert.equal(kept.balance(), 4n);
    assert.deepEqual(sent(kept), ["pending"]);

    await t.test("a handoff acknowledgement cannot truncate a 64-bit payment ID to zero", async () => {
      // The real payment is awaiting finalisation. Only its exact ID may reach that check.
      await assert.rejects(kept.mark_handoff_shared(0n), /not among this wallet's finalised payments/);
      await assert.rejects(kept.mark_handoff_shared(1n << 32n), /no sent payment with id 4294967296/);
      assert.equal(kept.history()[0].handoff_delivered, false);
      assert.equal(kept.history()[0].proof_delivered, false);
    });

    // A storage failure after the unsigned payment was saved can leave a
    // marker which reverts that payment on open. Keep the send intent.
    saved.clear();
    const { wallet: uncertain } = await GlassWallet.create(network);
    await uncertain.mint(5n);
    const unpaid = await uncertain.new_request();
    const attempt = uncertain.pay([{ to: unpaid, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "unpaid" }], 0);
    await pause();
    const save = localStorage.setItem;
    localStorage.setItem = () => { throw new Error("Storage unavailable"); };
    abort();
    await assert.rejects(attempt, (error) => error.reviewPayment === true && !error.paymentIds);
    localStorage.setItem = save;
    assert.equal((await GlassWallet.open(network)).balance(), 5n);

    // A queued send paid under its queue id, whose tab then lost the
    // answer: asked again under that id, the wallet pays nothing more.
    saved.clear();
    const { wallet: queuing } = await GlassWallet.create(network);
    await queuing.mint(5n);
    const queuedTo = await queuing.new_request();
    let first = null;
    queuing.pay([{ to: queuedTo, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "queued-1" }], 0).catch((e) => { first = e; });
    await pause();
    abort();
    await pause();
    assert.deepEqual(first?.paymentIds, [0]);
    const retried = await GlassWallet.open(network);
    await assert.rejects(
      retried.pay([{ to: queuedTo, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "queued-1" }], 0),
      (error) => error.paidIntents?.[0] === "queued-1" && error.paymentIdsPaid?.[0] === 0 && !error.paymentIds,
    );
    assert.equal(retried.balance(), 4n);
    assert.deepEqual(sent(retried), ["pending"]);

    // A new wallet, whose pay is cut short by the page being left.
    saved.clear();
    const { wallet: leaving } = await GlassWallet.create(network);
    await leaving.mint(5n);
    const request = await leaving.new_request();
    let returned = false;
    leaving.pay([{ to: request, amount: 1, manual: true, disclosure: { tell: null, attach: false }, intent: "leaving" }], 0).then(() => { returned = true; }, () => { returned = true; });
    await pause();
    const left = keyfile();
    // The page is left: its requests are aborted, and the pay stops there
    // instead of saving that it failed.
    listeners.pagehide();
    abort();
    await pause();
    assert.equal(returned, false, "the pay does not return in a page being left");
    assert.equal(keyfile(), left, "and saves nothing more");

    // The wallet opened next has no such payment, and saves itself without it.
    listeners.pageshow();
    assert.equal(reloads, 1);
    const reopened = await GlassWallet.open(network);
    assert.equal(reopened.balance(), 5n);
    assert.deepEqual(sent(reopened), []);
    await reopened.new_request();
    assert.ok(keyfile().length < left.length);
    const again = await GlassWallet.open(network);
    assert.equal(again.balance(), 5n);
    assert.deepEqual(sent(again), []);
  } finally {
    globalThis.setTimeout = nativeTimeout;
    delete globalThis.addEventListener;
  }
});
