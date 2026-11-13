import assert from "node:assert/strict";
import test from "node:test";
import { createPublicationRetries } from "./publication-retry.js";
import { createWalletDriver } from "./wallet-driver.js";

// Execute the production browser orchestration, substituting only its browser
// storage and WASM boundaries. Pending account operations reject just as the
// Rust service does; a confirmed payment can still be delivered.
const NETWORK = { publisher: "https://publisher.example", chain: "local", validator: "11".repeat(32), publisher_key: "22".repeat(32), sequencing: "validator", courier: "https://courier.example" };
const NULLIFIER = "33".repeat(32);
const SECRET_BYTES = "signed-state-must-not-change-or-enter-retry-metadata";
const persistenceError = () => Object.assign(new Error("peer-controlled error detail must not enter retry metadata"), { publisherCode: "PersistenceRequired" });
const transientError = () => Object.assign(new Error("publisher rejected (429): backlogged"), { publisherStatus: 429 });

function storage(map = new Map(), broken = false) {
  return {
    getItem(key) { if (broken) throw new Error("storage unavailable"); return map.get(key) ?? null; },
    setItem(key, value) { if (broken) throw new Error("storage unavailable"); map.set(key, String(value)); },
    removeItem(key) { if (broken) throw new Error("storage unavailable"); map.delete(key); },
    get length() { return map.size; },
    key(index) { return [...map.keys()][index] ?? null; },
  };
}

function wasmWallet({ pending = true, identity = "wallet-a", reject = persistenceError, historyRows } = {}) {
  const state = { pending, receipt: false, nullifier: NULLIFIER, identity, bytes: pending ? SECRET_BYTES : null, reject, landed: false };
  const calls = { publish: 0, pay: 0, give: 0, ratchet: 0, update: 0, deliver: 0, receive: 0, pendingDeliveries: 0 };
  const rows = historyRows ?? [{ id: 0, direction: "sent", status: "confirmed", confirmation: "confirmed", proof_delivered: false, courier: NETWORK.courier, amount: 2, coin: "old-coin" }];
  const addPending = () => {
    state.pending = true;
    state.bytes = SECRET_BYTES;
    rows.push({ id: rows.length, direction: "sent", status: "pending", amount: 1, nullifier: state.nullifier, coin: "new-coin" });
  };
  if (pending && historyRows == null) addPending();
  const w = {
    state, calls,
    identity: () => state.identity,
    ratchet_pending: () => state.pending,
    pending_nullifier: () => state.pending ? state.nullifier : undefined,
    holds_receipt: () => state.receipt,
    history: () => rows.map((row) => row.status === "pending" ? { ...row, nullifier: state.nullifier } : { ...row }),
    async publish() {
      calls.publish++;
      if (state.reject) throw state.reject();
      state.receipt = true;
      return { ids: [rows.length - 1], already_published: false };
    },
    async pay() { calls.pay++; addPending(); return w.publish(); },
    async give() { calls.give++; addPending(); return w.publish(); },
    async ratchet() {
      calls.ratchet++;
      if (!state.landed) throw new Error("not (yet) on the ledger");
      state.pending = false;
      state.receipt = false;
      for (const row of rows) if (row.status === "pending") { row.status = "confirmed"; row.confirmation = "confirmed"; }
      return { landed: true };
    },
    async update_ledger_state() { calls.update++; if (state.pending) throw new Error("PublicationPending"); },
    async deliver(id) { calls.deliver++; const row = rows.find((row) => row.id === Number(id)); row.status = "delivered"; row.proof_delivered = true; },
    async receive() { calls.receive++; if (state.pending) throw new Error("PublicationPending"); },
    async deliver_pending() { calls.pendingDeliveries++; },
    incoming: () => [], requests: () => [], set_courier: () => {},
  };
  return w;
}

function browser({ w = wasmWallet(), map = new Map(), network = NETWORK, brokenStorage = false, locked = async (fn) => fn() } = {}) {
  const localStorage = storage(map, brokenStorage);
  const changes = [];
  const publicationRetries = createPublicationRetries({ storage: localStorage, network, changed: (...args) => changes.push(args) });
  const context = createWalletDriver({
    locked, getWallet: () => w, publicationRetries, network,
    emitWalletEvent: () => {}, couriersUsed: () => [network.courier],
    defaultCourier: network.courier, ensureReady: async () => {},
    parseRequest: async () => ({ courier: network.courier }),
    giftSecret: () => "44".repeat(16),
  });
  return { context, w, map, publicationRetries, changes };
}

for (const method of ["pay", "payMany", "giveGift"]) {
  test(`initial ${method} 507 is visible and is not resent by cycles or a reopened tab`, async () => {
    const b = browser({ w: wasmWallet({ pending: false }) });
    const args = method === "pay" ? ["request", 1] : method === "payMany" ? [[{ to: "request", amount: 1 }]] : [1, () => {}];
    if (method === "giveGift") assert.equal(await b.context[method](...args), "44".repeat(16));
    else await assert.rejects(b.context[method](...args), (error) => error.publisherCode === "PersistenceRequired");
    const failed = (await b.context.getHistory()).publicationFailure;
    assert.equal(typeof failed, "string", "the UI receives the operator-action failure");
    assert.ok(failed.length > 0);
    assert.equal(b.w.calls.publish, 1);
    for (let i = 0; i < 3; i++) await b.context.cycle();
    const reopened = browser({ w: b.w, map: b.map });
    await reopened.context.cycle();
    assert.equal(b.w.calls.publish, 1, "no automatic resubmission after a permanent refusal");
    assert.equal((await reopened.context.getHistory()).publicationFailure, failed);
    assert.equal(b.w.state.bytes, SECRET_BYTES);
    assert.equal(b.w.calls.deliver, 1, "an older confirmed payment is still delivered");
    assert.equal(b.w.calls.update, 4, "ledger maintenance is reached despite ratchet failure");
    assert.equal(b.w.calls.receive, 4, "courier work is reached; pending account credits remain deferred");
    assert.equal(b.w.state.pending, true);
    const saved = JSON.stringify([...b.map]);
    assert.ok(!saved.includes(SECRET_BYTES));
    assert.ok(!saved.includes("peer-controlled"));
  });
}

// Imported CLI publications can finalize a mint or received coin without
// creating any sent-history row. The pending sigil remains signed and saved.
for (const historyRows of [[], [{ id: 0, direction: "received", status: "confirmed", amount: 2, coin: "received-coin" }]]) {
  test(`an imported pending wallet with ${historyRows.length ? "received-only" : "empty"} history pauses and manually retries its saved publication`, async () => {
    const b = browser({ w: wasmWallet({ historyRows }) });
    const pending = b.w.pending_nullifier();
    assert.ok(b.w.ratchet_pending());
    assert.ok(b.w.history().every((row) => row.direction !== "sent"));
    for (let i = 0; i < 3; i++) await b.context.cycle();
    assert.equal(b.w.calls.publish, 1, "a permanent refusal stops automatic resubmission without a sent row");
    const failed = (await b.context.getHistory()).publicationFailure;
    assert.match(failed, /publisher needs durable storage/);
    assert.equal(b.map.size, 1);

    const reopened = browser({ w: b.w, map: b.map });
    await reopened.context.cycle();
    assert.equal(b.w.calls.publish, 1, "another tab reads the same publication pause");
    assert.equal((await reopened.context.getHistory()).publicationFailure, failed);
    await assert.rejects(reopened.context.retryPublication(), (e) => e.publisherCode === "PersistenceRequired");
    assert.equal(b.w.calls.publish, 2);
    await reopened.context.cycle();
    assert.equal(b.w.calls.publish, 2, "a failed manual retry keeps automatic resubmission paused");
    b.w.state.reject = null;
    await reopened.context.retryPublication();
    assert.equal(b.w.calls.publish, 3);
    assert.equal(b.w.pending_nullifier(), pending);
    assert.equal(b.w.state.bytes, SECRET_BYTES);
    assert.equal(b.w.calls.pay, 0);
    assert.equal(b.w.calls.give, 0);
    assert.equal((await reopened.context.getHistory()).publicationFailure, null);
    assert.equal(b.map.size, 0);
  });
}

test("a ratcheted imported publication without sent history removes its saved pause", async () => {
  const b = browser({ w: wasmWallet({ historyRows: [] }) });
  await b.context.cycle();
  assert.equal(b.map.size, 1);
  b.w.state.landed = true;
  // The proof may arrive independently after the refusal, without a new submit.
  await b.context.cycle();
  assert.equal(b.w.ratchet_pending(), false);
  assert.equal(b.w.pending_nullifier(), undefined);
  assert.equal((await b.context.getHistory()).publicationFailure, null);
  assert.equal(b.map.size, 0);
  assert.equal(b.w.calls.publish, 1);
});

test("a background 507 is submitted once, then remains visible while maintenance continues", async () => {
  const b = browser();
  for (let i = 0; i < 3; i++) await b.context.cycle().catch(() => {});
  assert.equal(b.w.calls.publish, 1);
  assert.equal(typeof (await b.context.getHistory()).publicationFailure, "string");
  assert.equal(b.w.calls.deliver, 1);
  assert.equal(b.w.calls.update, 3);
  assert.equal(b.w.calls.receive, 3);
  assert.equal(b.w.state.bytes, SECRET_BYTES);
});

test("a ratchet save failure after account mutation stops the unsafe cycle", async () => {
  const b = browser();
  b.w.ratchet = async () => {
    b.w.state.pending = false;
    throw new Error("could not durably save ratcheted account");
  };
  await assert.rejects(b.context.cycle(), /durably save/);
  assert.equal(b.w.calls.deliver, 0, "never hand off proofs from an unsaved account");
  assert.equal(b.w.calls.update, 0);
  assert.equal(b.w.calls.receive, 0);
});

test("transient backlog and untyped peer text do not disable automatic publication", async () => {
  for (const reject of [transientError, () => new Error("507 persistence-required")]) {
    const b = browser({ w: wasmWallet({ reject }) });
    for (let i = 0; i < 3; i++) await b.context.cycle().catch(() => {});
    assert.equal(b.w.calls.publish, 3);
    assert.equal(b.publicationRetries.failure(b.w), null);
  }
});

test("manual retry resubmits the existing publication once and clears failure only on success", async () => {
  const b = browser();
  await b.context.cycle();
  assert.ok(b.publicationRetries.failure(b.w));
  await assert.rejects(b.context.retryPublication(), (e) => e.publisherCode === "PersistenceRequired");
  assert.ok(b.publicationRetries.failure(b.w));
  assert.equal(b.w.calls.publish, 2);
  await b.context.cycle();
  assert.equal(b.w.calls.publish, 2);
  b.w.state.reject = () => new Error("network request failed");
  await assert.rejects(b.context.retryPublication(), /network request failed/);
  assert.ok(b.publicationRetries.failure(b.w), "a failed manual retry cannot silently resume polling");
  await b.context.cycle();
  assert.equal(b.w.calls.publish, 3);
  b.w.state.reject = null;
  await b.context.retryPublication();
  assert.equal(b.w.calls.publish, 4);
  assert.equal(b.publicationRetries.failure(b.w), null);
  assert.equal(b.w.calls.pay, 0);
  assert.equal(b.w.calls.give, 0);
  assert.equal(b.w.state.bytes, SECRET_BYTES);
  b.w.state.landed = true;
  await b.context.cycle();
  assert.equal(b.w.state.pending, false);
  assert.equal(b.w.calls.publish, 4, "the accepted publication is not sent again");
});

test("another tab's receipt or completed ratchet clears stale suppression", async () => {
  for (const completion of ["receipt", "landed"]) {
    const b = browser();
    b.publicationRetries.record(b.w, persistenceError());
    assert.ok(b.publicationRetries.failure(b.w));
    if (completion === "receipt") b.w.state.receipt = true;
    else {
      b.w.state.landed = true;
      await b.w.ratchet();
    }
    const other = browser({ w: b.w, map: b.map });
    assert.equal(other.publicationRetries.failure(b.w), null);
    await other.context.cycle();
    assert.equal(b.w.calls.publish, 0, "a receipt or completed ratchet prevents resubmission");
    if (completion === "receipt") b.w.state.receipt = false;
    assert.equal(b.publicationRetries.failure(b.w), null, "a cleared shared marker cannot survive in another tab");
  }
});

test("suppression belongs only to the same wallet, network and pending nullifier", () => {
  const b = browser();
  b.publicationRetries.record(b.w, persistenceError());
  assert.ok(b.publicationRetries.failure(b.w));
  assert.equal(b.publicationRetries.failure(wasmWallet({ identity: "wallet-b" })), null);
  const another = wasmWallet(); another.state.nullifier = "55".repeat(32);
  assert.equal(b.publicationRetries.failure(another), null);
  for (const change of [{ publisher: "https://other.example" }, { chain: "test" }, { validator: "66".repeat(32) }, { publisher_key: "77".repeat(32) }, { sequencing: "l1" }]) {
    const retries = createPublicationRetries({ storage: storage(b.map), network: { ...NETWORK, ...change } });
    assert.equal(retries.failure(b.w), null);
  }
  assert.equal(b.publicationRetries.failure(b.w), null, "a later pending key removes the obsolete pause");
  assert.equal(b.map.size, 0);
});

test("unavailable browser storage still suppresses retries for this session", async () => {
  const b = browser({ brokenStorage: true });
  for (let i = 0; i < 3; i++) await b.context.cycle();
  assert.equal(b.w.calls.publish, 1);
  assert.equal(typeof (await b.context.getHistory()).publicationFailure, "string");
  assert.equal(b.w.calls.deliver, 1);
});

test("submission errors are recorded while locked and do not poison the next queued call", async () => {
  const w = wasmWallet();
  const events = [];
  let held = false;
  let release;
  const waiting = new Promise((resolve) => { release = resolve; });
  const error = persistenceError();
  const driver = createWalletDriver({
    getWallet: () => w,
    locked: async (body) => {
      assert.equal(held, false);
      held = true;
      try { return await body(); } finally { held = false; }
    },
    publicationRetries: { record: (wallet, refusal) => {
      assert.equal(held, true, "capture belongs to the failed submission's wallet turn");
      assert.equal(wallet, w);
      assert.equal(refusal, error);
      events.push("recorded");
    } },
  });
  const first = driver.serialized(async () => {
    events.push("first");
    await waiting;
    throw error;
  });
  const second = driver.serialized(() => { events.push("second"); });
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(events, ["first"]);
  release();
  await assert.rejects(first, (e) => e === error);
  await second;
  assert.deepEqual(events, ["first", "recorded", "second"]);
  assert.equal(held, false);
});

test("a wallet replaced between locked cycle steps cannot receive the old cycle's writes", async () => {
  const original = wasmWallet();
  const replacement = wasmWallet({ identity: "wallet-b" });
  let current = original;
  let turns = 0;
  const driver = createWalletDriver({
    getWallet: () => current,
    locked: async (body) => {
      const result = await body();
      if (++turns === 1) current = replacement;
      return result;
    },
    publicationRetries: { record: () => assert.fail("replacement is not a publisher refusal") },
  });
  await assert.rejects(driver.cycle(), /Wallet was replaced/);
  for (const w of [original, replacement]) {
    assert.equal(w.calls.publish, 0);
    assert.equal(w.calls.ratchet, 0);
    assert.equal(w.calls.deliver, 0);
    assert.equal(w.calls.receive, 0);
  }
});


test("failed pending handoffs do not block settled delivery during a publication pause", async () => {
  const b = browser();
  b.w.deliver_pending = async () => {
    b.w.calls.pendingDeliveries++;
    throw new Error("courier unavailable");
  };
  await b.context.cycle();
  await b.context.cycle();
  assert.equal(b.w.calls.publish, 1);
  assert.equal(b.w.calls.pendingDeliveries, 2);
  assert.equal(b.w.calls.deliver, 1);
  assert.equal(b.w.history()[0].status, "delivered");
  assert.equal(b.w.state.bytes, SECRET_BYTES);
  assert.equal(typeof (await b.context.getHistory()).publicationFailure, "string");
});


test("a ratcheted pending handoff gets a completed proof once, including after reopening", async () => {
  const rows = [{ id: 0, direction: "sent", status: "delivered", confirmation: "confirmed", proof_delivered: false, courier: NETWORK.courier }];
  const w = wasmWallet({ pending: false, historyRows: rows });
  const b = browser({ w });
  await b.context.cycle();
  assert.equal(w.calls.deliver, 1);
  assert.equal(rows[0].proof_delivered, true);
  await browser({ w, map: b.map }).context.cycle();
  assert.equal(w.calls.deliver, 1);
});
