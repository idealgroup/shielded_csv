// Exercise the production routing journal and recovery cycle without network
// or real keys. The WASM boundary is mocked; history is newest-first, as in
// GlassWallet.history(). Separate integration tests use the real WASM wallet.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8");
function section(start, end) {
  const a = source.indexOf(start), b = source.indexOf(end, a);
  assert.ok(a >= 0 && b > a, `production section ${start}`);
  return source.slice(a, b);
}
const functions = section('const PAID_REQUESTS_KEY =', 'async function getSparkAddress(')
  + section('async function payLightningInvoice(', '// A sent payment\'s proof')
  + section('async function cycle()', '// Save a coin proof');
const JOURNAL = "glass_payment_routes";
const ROUTES = "glass_paid_requests";
const items = [
  { to: "bob-request", amount: 5, download: true },
  { to: "carol-request", amount: 7, download: true },
];
const requests = {
  "bob-request": { address: "bob-address", chat: "bob@invalid", reply: "bob-bridge", key: "bob-key", courier: null },
  "carol-request": { address: "carol-address", chat: "carol@invalid", reply: "carol-bridge", key: "carol-key", courier: null },
};

function fixture({ store = new Map(), history = [], mode = "success", walletKey = "payer-key" } = {}) {
  let queue = Promise.resolve();
  const calls = { pay: 0, relay: [] };
  const faults = { write: null, remove: null };
  const storage = {
    getItem: (key) => store.get(key) ?? null,
    setItem(key, value) {
      if (faults.write === key) throw new Error("storage full");
      store.set(key, String(value));
    },
    removeItem(key) {
      if (faults.remove === key) throw new Error("storage unavailable");
      store.delete(key);
    },
  };
  const w = {
    message_pubkey: () => walletKey,
    history: () => structuredClone(history).reverse(),
    async pay(recipients) {
      calls.pay++;
      assert.ok(store.has(JOURNAL), "routing must be durable before pay starts");
      if (mode === "reject") throw new Error("payment rejected before creation");
      for (const r of recipients) history.push({
        id: history.length, coin: `coin-${history.length}`, direction: "sent",
        counterparty: requests[r.to].address, amount: r.amount, status: "pending", courier: null,
      });
      if (mode === "close") return new Promise(() => {});
      if (mode === "fail") throw new Error("publisher response lost");
      return { ids: history.slice(-recipients.length).map((t) => t.id) };
    },
    ratchet_pending: () => history.some((t) => t.status === "published"),
    publish: async () => { for (const t of history) if (t.status === "pending") t.status = "published"; },
    holds_receipt: () => true,
    ratchet: async () => { for (const t of history) if (t.status === "published") t.status = "confirmed"; },
    update_ledger_state: async () => {},
    coin_proof: async (id) => `proof-${id}`,
    deliver: async (id) => { history.find((t) => BigInt(t.id) === id).status = "delivered"; },
  };
  const context = vm.createContext({
    BRIDGE: true, wallet: w, requireWallet: () => w, localStorage: storage,
    serialized(fn) {
      const run = queue.then(fn, fn);
      queue = run.catch(() => {});
      return run;
    },
    parseRequest: async (to) => requests[to], safeRead: (to) => requests[to],
    chatInbox: () => [], keepInbox() {}, chase() {}, emitWalletEvent() {},
    settleProofs: async () => {}, couriersUsed: () => [], canWork: () => true,
    paymentRef: (t) => String(t.id), announceByRelay: async () => {}, refillSpares: async () => {},
    relay: async (...args) => { calls.relay.push(args); },
  });
  vm.runInContext(functions, context);
  return { context, store, history, calls, faults, w };
}

test("single and batch sends save routes before submission and link all returned ids", async () => {
  const f = fixture();
  await f.context.payLightningInvoice({ invoice: items[0].to, amount_sats: 5 });
  await f.context.payMany(items);
  assert.deepEqual(JSON.parse(f.store.get(ROUTES)), { 0: "bob-request", 1: "bob-request", 2: "carol-request" });
  assert.equal(f.store.has(JOURNAL), false);
});

test("replaying a paid request does not offer it for a second payment", async () => {
  const f = fixture();
  const inbox = [];
  f.context.chatContacts = () => ({});
  f.context.keepInbox = (entries) => inbox.push(...entries);
  const a = source.indexOf('function takeIn(');
  const b = source.indexOf('// Our own card', a);
  assert.ok(a >= 0 && b > a);
  vm.runInContext(source.slice(a, b), f.context);
  f.context.takeIn("bob-request", "bob@test.invalid", "Bob", "bob-key");
  assert.equal(inbox.length, 1);
  inbox.length = 0;
  await f.context.payMany([items[0]]);
  f.context.takeIn("bob-request", "bob@test.invalid", "Bob", "bob-key");
  assert.equal(inbox.length, 0);
});

test("a publication error retains routes and recovery delivers without another pay", async () => {
  const f = fixture({ mode: "fail" });
  await assert.rejects(f.context.payMany(items), /publisher response lost/);
  assert.deepEqual(JSON.parse(f.store.get(ROUTES)), { 0: "bob-request", 1: "carol-request" });
  const reopened = fixture(f);
  await reopened.context.cycle();
  assert.equal(reopened.calls.pay, 0);
  assert.deepEqual(reopened.calls.relay.map((r) => [r[0], r[3].proof]), [
    ["carol@invalid", "proof-1"], ["bob@invalid", "proof-0"],
  ]);
  assert.ok(f.history.every((t) => t.status === "delivered"));
});

test("closing during publication recovers a batch from its journal, not from a returned id", async () => {
  const history = [{ id: 0, coin: "older-coin", direction: "received", status: "confirmed" }];
  const f = fixture({ mode: "close", history });
  void f.context.payMany(items);
  await new Promise(setImmediate);
  assert.equal(f.calls.pay, 1);
  assert.equal(f.store.has(ROUTES), false);
  assert.ok(f.store.has(JOURNAL));
  const reopened = fixture(f);
  await reopened.context.cycle();
  assert.deepEqual(JSON.parse(f.store.get(ROUTES)), { 1: "bob-request", 2: "carol-request" });
  assert.equal(reopened.calls.pay, 0);
  assert.equal(reopened.calls.relay.length, 2);
  assert.equal(f.store.has(JOURNAL), false);
});

test("failure to save the journal prevents payment creation", async () => {
  const f = fixture();
  f.faults.write = JOURNAL;
  await assert.rejects(f.context.payMany(items), /storage full/);
  assert.equal(f.calls.pay, 0);
  assert.equal(f.history.length, 0);
});

test("failure saving the route map leaves the journal recoverable", async () => {
  const f = fixture();
  f.faults.write = ROUTES;
  await assert.rejects(f.context.payMany(items), /storage full/);
  assert.ok(f.store.has(JOURNAL));
  const reopened = fixture(f);
  await reopened.context.cycle();
  assert.equal(reopened.calls.pay, 0);
  assert.equal(reopened.calls.relay.length, 2);
  assert.equal(f.store.has(JOURNAL), false);
});

test("recovery is idempotent if journal removal fails after route storage", async () => {
  const f = fixture();
  f.faults.remove = JOURNAL;
  await assert.rejects(f.context.payMany(items), /storage unavailable/);
  assert.ok(f.store.has(ROUTES));
  assert.ok(f.store.has(JOURNAL));
  const reopened = fixture(f);
  await reopened.context.cycle();
  await reopened.context.cycle();
  assert.equal(reopened.calls.pay, 0);
  assert.equal(reopened.calls.relay.length, 2);
});

test("a rejected payment clears its unused journal without scheduling a retry", async () => {
  const f = fixture({ mode: "reject" });
  await assert.rejects(f.context.payMany(items), /before creation/);
  assert.equal(f.store.has(JOURNAL), false);
  assert.equal(f.store.has(ROUTES), false);
  await f.context.cycle();
  assert.equal(f.calls.pay, 1);
  assert.equal(f.calls.relay.length, 0);
});

for (const changed of ["wallet", "amount", "address"]) {
  test(`recovery refuses mismatched ${changed} instead of guessing a route`, async () => {
    const f = fixture({ mode: "close" });
    void f.context.payMany(items);
    await new Promise(setImmediate);
    if (changed === "amount") f.history[0].amount++;
    if (changed === "address") f.history[0].counterparty = "someone-else";
    const reopened = fixture({ ...f, walletKey: changed === "wallet" ? "other-wallet" : "payer-key" });
    await assert.rejects(reopened.context.cycle(), /does not match/);
    await assert.rejects(reopened.context.payMany(items), /does not match/);
    assert.equal(reopened.calls.pay, 0);
    assert.equal(reopened.calls.relay.length, 0);
    assert.ok(f.store.has(JOURNAL));
    assert.equal(f.store.has(ROUTES), false);
  });
}
