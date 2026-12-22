// The wallet's worker side (wallet-worker.js) over a fake module: answers
// carry snapshots, writes reach the page in order, and no request leaves
// before the writes made before it are saved.

import assert from "node:assert/strict";
import test from "node:test";
import { RESTARTING } from "./maintenance.js";
import { serve, unpackError } from "./wallet-worker.js";

function fakeModule(log) {
  let storage;
  class GlassWallet {
    constructor() { this.n = 0; }
    static use_storage(s) { storage = s; }
    static async open() { return new GlassWallet(); }
    static async create() { return { wallet: new GlassWallet(), address: "addr", mnemonic: "words" }; }
    balance() { return BigInt(this.n); }
    identity() { return "id"; }
    request_status(request) { if (request === "bad") throw new Error("unknown"); return { status: "open", request }; }
    async pay(amount) {
      storage.setItem("glass_wallet_keyfile", `paid ${amount}`);
      await scope.fetch("/publish");
      this.n += amount;
      return "done";
    }
    async fail() { throw Object.assign(new Error("no"), { paymentOutcome: "not-made" }); }
    // A publish the site answered for while the publisher restarted: the
    // module sees only a 503, and says a service's 503 caused it.
    async publish() {
      const answer = await scope.fetch("/restarting");
      throw Object.assign(new Error(`publisher rejected transaction: status ${answer.status}`), {
        paymentOutcome: "not-made",
        serviceUnavailable: true,
      });
    }
    // A call that met the restart answer (the wallet's background cycle
    // does) and failed for its own reason.
    async spend() {
      await scope.fetch("/restarting");
      throw Object.assign(new Error("insufficient funds"), { paymentOutcome: "not-made" });
    }
    // A service's own 503, with no restart answer met.
    async busy() {
      throw Object.assign(new Error("courier returned 503: busy"), { serviceUnavailable: true });
    }
    free() {}
  }
  for (const name of ["address", "addresses", "app_data", "contacts", "contacts_courier", "escrow_capacity", "failed_incoming", "history", "holds_receipt", "incoming", "instance", "introductions", "named_accounts", "paid_introduced_requests", "pending_nullifier", "ratchet_pending", "received_requests", "requests", "sent_requests", "share_card", "tips", "withdrawal_states"]) {
    GlassWallet.prototype[name] = () => null;
  }
  const scope = { fetch: async (url) => {
    log.push(`fetch ${url}`);
    return url === "/restarting" ? { status: 503, headers: new Headers({ "X-Maintenance": "restart" }) } : url;
  } };
  return { glass: { GlassWallet }, scope };
}

function harness({ ack = true } = {}) {
  const log = [];
  const { glass, scope } = fakeModule(log);
  const { port1: page, port2: worker } = new MessageChannel();
  const answers = new Map();
  page.onmessage = ({ data }) => {
    if (data.t === "write") {
      log.push(`write ${data.key}=${data.value}`);
      if (ack) page.postMessage({ t: "ack", n: data.n });
      else page.postMessage({ t: "nack", n: data.n, error: { name: "QuotaExceededError", message: "full", props: {} } });
    } else if (data.t === "done") {
      answers.get(data.id)(data);
    }
  };
  serve({ glass, port: worker, entries: [["glass_wallet_keyfile", "old"]], scope });
  let id = 0;
  const call = (h, m, a = []) => new Promise((resolve) => {
    answers.set(++id, resolve);
    page.postMessage({ t: "call", id, h, m, a });
  });
  const close = () => { page.close(); worker.close(); };
  return { log, call, page, close };
}

test("a call's answer carries the wallet as the call left it, and its writes went first", async () => {
  const h = harness();
  const opened = await h.call(null, "open", ["net", null]);
  assert.equal(opened.instance.kind, "wallet");
  const w = opened.instance.handle;
  h.page.postMessage({ t: "watch", h: w, requests: ["r1", "bad"] });
  const paid = await h.call(w, "pay", [5]);
  assert.equal(paid.ok, true);
  assert.equal(paid.value, "done");
  assert.deepEqual(h.log, ["write glass_wallet_keyfile=paid 5", "fetch /publish"]);
  const snap = paid.snapshots[w];
  assert.equal(snap.values.balance.value, 5n);
  assert.equal(snap.values.identity.value, "id");
  assert.deepEqual(snap.status.r1.value, { status: "open", request: "r1" });
  assert.equal(snap.status.bad.error.message, "unknown");
  assert.equal("mnemonic" in snap.values, false);
  h.close();
});

test("a request waits for its writes, and a write the page refused fails it", async () => {
  const h = harness({ ack: false });
  const w = (await h.call(null, "open", [])).instance.handle;
  const paid = await h.call(w, "pay", [1]);
  assert.equal(paid.ok, false);
  assert.equal(unpackError(paid.error).name, "QuotaExceededError");
  assert.deepEqual(h.log, ["write glass_wallet_keyfile=paid 1"]);
  h.close();
});

test("an error keeps what the module set on it", async () => {
  const h = harness();
  const w = (await h.call(null, "open", [])).instance.handle;
  const failed = await h.call(w, "fail");
  const error = unpackError(failed.error);
  assert.equal(error.message, "no");
  assert.equal(error.paymentOutcome, "not-made");
  h.close();
});

test("a wallet an answer carries as a member is held and named by its handle", async () => {
  const h = harness();
  const created = await h.call(null, "create", ["net"]);
  assert.equal(created.ok, true);
  // The wallet itself is not posted: a copy of it would have no methods.
  assert.deepEqual(created.value, { wallet: undefined, address: "addr", mnemonic: "words" });
  assert.equal(created.members.wallet.kind, "wallet");
  const handle = created.members.wallet.handle;
  // Its snapshot comes with the answer, and it takes calls by that handle.
  assert.equal(created.snapshots[handle].values.identity.value, "id");
  const paid = await h.call(handle, "pay", [3]);
  assert.equal(paid.value, "done");
  assert.equal(paid.snapshots[handle].values.balance.value, 3n);
  h.close();
});

test("a call a service's 503 failed while the site gave its restart answer fails as restarting, keeping its outcome", async () => {
  const h = harness();
  const w = (await h.call(null, "open", [])).instance.handle;
  const failed = unpackError((await h.call(w, "publish")).error);
  assert.equal(failed.message, RESTARTING);
  assert.equal(failed.restarting, true);
  assert.equal(failed.paymentOutcome, "not-made");
  assert.equal(failed.serviceUnavailable, true);
  // A later failure that met no such answer is the module's own.
  const other = unpackError((await h.call(w, "fail")).error);
  assert.equal(other.message, "no");
  assert.equal(other.restarting, undefined);
  h.close();
});

test("a failure not caused by a service's 503 keeps its own words through a restart", async () => {
  const h = harness();
  const w = (await h.call(null, "open", [])).instance.handle;
  const spent = unpackError((await h.call(w, "spend")).error);
  assert.equal(spent.message, "insufficient funds");
  assert.equal(spent.restarting, undefined);
  assert.equal(spent.paymentOutcome, "not-made");
  // A service's 503 with no restart answer met is that service's answer.
  const busy = unpackError((await h.call(w, "busy")).error);
  assert.equal(busy.message, "courier returned 503: busy");
  assert.equal(busy.restarting, undefined);
  assert.equal(busy.serviceUnavailable, true);
  h.close();
});
