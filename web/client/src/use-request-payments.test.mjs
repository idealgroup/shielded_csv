import assert from "node:assert/strict";
import test from "node:test";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createRequestActions, createRequestHistory } from "./request-history.js";
import { useRequestPayments } from "./use-request-payments.js";
import { createWalletMetadata } from "./wallet-metadata.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const initial = [{ request: "owed", address: "owed-address", amount: 5, paid: 0 }];
const payment = { id: "alice-payment", direction: "INCOMING", status: "RECEIVED", counterparty: "owed-address", amount: 5 };

async function harness(failOn = "write", entries = initial, initialTransfers = [payment]) {
  let saved = JSON.stringify(entries);
  let failing = true;
  const storage = {
    getItem() {
      if (failing && failOn === "read") throw new DOMException("Storage blocked", "SecurityError");
      return saved;
    },
    setItem(key, value) {
      if (failing) throw new DOMException("Storage full", "QuotaExceededError");
      saved = value;
    },
  };
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  let history;
  let beforeAsk;
  function Wallet({ transfers }) {
    const [rows, setRows] = React.useState(entries);
    const [store] = React.useState(() => createRequestHistory({ storage, key: "requests", changed: setRows }));
    history = store;
    const { error, retry, flush } = useRequestPayments(store, transfers);
    beforeAsk = flush;
    return React.createElement("div", null,
      React.createElement("p", null, "Wallet remains open"),
      React.createElement("p", null, `Paid: ${rows[0].paid}`),
      error && React.createElement("div", { role: "alert" }, "Request history not saved",
        React.createElement("button", { onClick: retry }, "Retry saving")));
  }
  const render = async (transfers) => { await act(async () => { root.render(React.createElement(Wallet, { transfers })); }); };
  await render(initialTransfers);
  return {
    host, storage, history, render,
    actions: (wallet) => createRequestActions({ wallet, ready: Promise.resolve(), history, beforeAsk }),
    persisted: () => JSON.parse(saved),
    recover() { failing = false; },
    async retry() { await act(async () => host.querySelector("button").click()); },
    async close() { await act(async () => root.unmount()); host.remove(); },
  };
}

for (const failure of ["write", "read"]) {
  test(`real React: request history ${failure} failure is contained and can be retried`, async () => {
    const app = await harness(failure);
    try {
      assert.match(app.host.textContent, /Wallet remains open/);
      assert.match(app.host.querySelector('[role="alert"]').textContent, /Request history not saved/);
      assert.equal(app.persisted()[0].paid, 0);
      // Retain the observation after it leaves the SDK's latest history page.
      await app.render([]);
      assert.ok(app.host.querySelector('[role="alert"]'));
      app.recover();
      await app.retry();
      assert.equal(app.host.querySelector('[role="alert"]'), null);
      assert.match(app.host.textContent, /Paid: 5/);
      assert.equal(app.persisted()[0].paid, 5);
      // Reprocessing the same transfer never credits it twice.
      await app.render([{ ...payment }]);
      assert.equal(app.persisted()[0].paid, 5);
    } finally { await app.close(); }
  });
}

test("background reconciliation saves ordinary receipts without crediting or changing a faucet ask", async () => {
  const faucet = { request: "faucet", address: "shared-faucet-address", faucet: true, amount: 5, paid: 0,
    state: "recovering", payment_coins: ["missing-proof"], before: ["older-payment"] };
  const oldFaucetPayment = { ...payment, id: "older-payment", counterparty: faucet.address, amount: 100 };
  const app = await harness("write", [...initial, faucet], [payment, oldFaucetPayment]);
  try {
    app.recover();
    await app.retry();
    assert.equal(app.persisted()[0].paid, 5);
    assert.deepEqual(app.persisted()[1], faucet);
    assert.equal(app.host.querySelector('[role="alert"]'), null);
    await app.render([{ ...oldFaucetPayment }]);
    assert.deepEqual(app.persisted()[1], faucet, "later polls leave recovery to exact-coin matching");
  } finally { await app.close(); }
});

test("receipts arriving during an asynchronous save survive an overlapping failed save", async () => {
  let saved = initial;
  const writes = [];
  const history = {
    update: change => new Promise((resolve, reject) => {
      writes.push({ succeed() { saved = change(saved); resolve(saved); }, fail: reject });
    }),
  };
  const secondPayment = { ...payment, id: "bob-payment", amount: 2 };
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  function Wallet({ transfers }) {
    const { error } = useRequestPayments(history, transfers);
    return React.createElement("p", null, error ? "save failed" : "saved");
  }
  const render = async transfers => {
    await act(async () => { root.render(React.createElement(Wallet, { transfers })); });
  };
  try {
    await render([payment]);
    await render([secondPayment]);
    assert.equal(writes.length, 2);
    await act(async () => { writes[0].succeed(); });
    assert.equal(saved[0].paid, 5);
    await act(async () => { writes[1].fail(new Error("Storage full")); });
    assert.equal(host.textContent, "save failed");
    // Both receipts have rolled off the SDK page before storage recovers.
    await render([]);
    await act(async () => { writes[2].succeed(); });
    assert.equal(saved[0].paid, 7);
    assert.deepEqual(saved[0].payments, { "alice-payment": 5, "bob-payment": 2 });
    assert.equal(host.textContent, "saved");
  } finally { await act(async () => root.unmount()); host.remove(); }
});

const oldAttempt = { ...initial[0], to: "Alice", askedFrom: "alice", memo: "daily", delivery: "unconfirmed" };
function askWallet() {
  const sent = [];
  let issued = 0;
  return {
    sent, issued: () => issued,
    parseRequest: async request => ({ address: request, courier: "https://courier.test" }),
    createRequest: async () => `new-${++issued}`,
    courier: () => ({ current: "https://courier.test" }),
    sendRequest: async (to, request) => { sent.push(request); },
  };
}

test("an ask stops on failed reconciliation, then saves retained payments before retrying", async () => {
  const app = await harness("write", [oldAttempt]);
  const wallet = askWallet();
  try {
    await act(async () => {
      await assert.rejects(app.actions(wallet).ask({ name: "Alice", request: "alice" }, 5, "daily"), { name: "QuotaExceededError" });
    });
    assert.equal(wallet.issued(), 0);
    assert.deepEqual(wallet.sent, []);
    assert.equal(app.persisted()[0].paid, 0);
    assert.match(app.host.textContent, /Wallet remains open/);
    // The receipt has left the latest page and storage recovers without
    // either the user clicking Retry saving or a new transfer arriving.
    await app.render([]);
    app.recover();
    await act(async () => { await app.actions(wallet).ask({ name: "Alice", request: "alice" }, 5, "daily"); });
    assert.deepEqual(wallet.sent, ["new-1"]);
    assert.equal(wallet.issued(), 1);
    assert.equal(app.persisted().find(row => row.request === "owed").paid, 5);
    assert.equal(app.persisted().find(row => row.request === "owed").delivery, "fulfilled");
    assert.equal(app.host.querySelector('[role="alert"]'), null);
  } finally { await app.close(); }
});

test("an ask waiting on request parsing reconciles payments observed by a later render", async () => {
  const app = await harness("write", [oldAttempt], []);
  const wallet = askWallet();
  const parse = wallet.parseRequest;
  let finish;
  let started;
  const parsing = new Promise(resolve => { started = resolve; });
  wallet.parseRequest = async request => {
    if (request === "alice") {
      started();
      await new Promise(resolve => { finish = resolve; });
    }
    return parse(request);
  };
  // Capture the controller before the payment is observed.
  const actions = app.actions(wallet);
  const pending = actions.ask({ name: "Alice", request: "alice" }, 5, "daily");
  try {
    await parsing;
    await app.render([payment]);
    app.recover();
    await act(async () => { finish(); await pending; });
    assert.deepEqual(wallet.sent, ["new-1"]);
    assert.equal(app.persisted().find(row => row.request === "owed").paid, 5);
  } finally { finish?.(); await pending.catch(() => {}); await app.close(); }
});

for (const sameWallet of [true, false]) {
  test(`rebinding history ${sameWallet ? "preserves receipts for the same wallet" : "discards receipts for a replaced wallet"}`, async () => {
    const saved = new Map();
    let blocked = false;
    const storage = {
      getItem: key => saved.get(key) ?? null,
      setItem(key, value) { if (blocked) throw new DOMException("Storage full", "QuotaExceededError"); saved.set(key, value); },
      removeItem: key => saved.delete(key),
    };
    const metadata = createWalletMetadata({ storage, scope: "local" });
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify(initial));
    const first = createRequestHistory({ storage: metadata.bind(), key: "glass_requests" });
    const host = document.createElement("div"); document.body.append(host);
    const root = createRoot(host);
    let latest;
    function Wallet({ history, transfers, scope }) {
      latest = useRequestPayments(history, transfers, scope);
      return React.createElement("p", null, latest.error ? "save failed" : "saved");
    }
    const render = async (history, transfers, scope) => {
      await act(async () => { root.render(React.createElement(Wallet, { history, transfers, scope })); });
    };
    try {
      blocked = true;
      await render(first, [payment], "wallet-a:0");
      const staleFlush = latest.flush;
      await render(first, [], "wallet-a:0"); // Receipt rolled off the SDK page.
      assert.equal(host.textContent, "save failed");
      blocked = false;
      if (!sameWallet) {
        metadata.activate("wallet-b");
        metadata.setItem("glass_requests", JSON.stringify(initial));
      }
      const recovered = createRequestHistory({ storage: metadata.bind(), key: "glass_requests" });
      await render(recovered, [], sameWallet ? "wallet-a:0" : "wallet-b:1");
      assert.equal(host.textContent, "saved");
      assert.equal(recovered.read()[0].paid, sameWallet ? 5 : 0);
      await assert.rejects(staleFlush(), /Wallet changed/);
      assert.equal(host.textContent, "saved", "a stale callback must not replace the recovered wallet's error");
      assert.equal(recovered.read()[0].paid, sameWallet ? 5 : 0, "a stale callback cannot change the recovered wallet's saved payments");
    } finally { await act(async () => root.unmount()); host.remove(); }
  });
}

test("a pending save failure from an old binding cannot replace the recovered wallet state", async () => {
  for (const sameWallet of [true, false]) {
    let failOld;
    const first = { update: () => new Promise((resolve, reject) => { failOld = reject; }) };
    let saved = initial;
    const recovered = { update: change => { saved = change(saved); return saved; } };
    const host = document.createElement("div"); document.body.append(host);
    const root = createRoot(host);
    function Wallet({ history, transfers, scope }) {
      const { error } = useRequestPayments(history, transfers, scope);
      return React.createElement("p", null, error ? "save failed" : "saved");
    }
    try {
      await act(async () => { root.render(React.createElement(Wallet, { history: first, transfers: [payment], scope: "old" })); });
      await act(async () => { root.render(React.createElement(Wallet, { history: recovered, transfers: [], scope: sameWallet ? "old" : "new" })); });
      assert.equal(saved[0].paid, sameWallet ? 5 : 0);
      await act(async () => { failOld(new Error("Old storage binding failed")); });
      assert.equal(host.textContent, "saved");
      assert.equal(saved[0].paid, sameWallet ? 5 : 0);
    } finally { await act(async () => root.unmount()); host.remove(); }
  }
});


test("unchanged payment reconciliation hydrates saved rows without taking the wallet lock", async () => {
  const paid = [{ ...initial[0], paid: 5, payments: { [payment.id]: 5 } }];
  let blocked = false;
  let locks = 0;
  let writes = 0;
  const storage = {
    getItem() { if (blocked) throw new Error("Read unavailable"); return JSON.stringify(paid); },
    setItem() { writes++; },
    transact(change) { locks++; return change(storage); },
  };
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  let flush;
  function Wallet({ transfers }) {
    const [rows, setRows] = React.useState([]);
    const [history] = React.useState(() => createRequestHistory({ storage, key: "requests", changed: setRows }));
    const state = useRequestPayments(history, transfers);
    flush = state.flush;
    return React.createElement("p", null, state.error ? state.error.message : `Paid: ${rows[0]?.paid ?? "loading"}`);
  }
  const render = async transfers => {
    await act(async () => { root.render(React.createElement(Wallet, { transfers })); });
  };
  try {
    await render([payment]);
    assert.equal(host.textContent, "Paid: 5");
    await act(async () => { await flush(); });
    assert.equal(locks, 0, "healthy no-op reads must not wait for the wallet lock");
    blocked = true;
    await render([{ ...payment }]);
    assert.equal(host.textContent, "Read unavailable");
    assert.equal(locks, 1, "a failed preflight retries through the SDK activation path");
    blocked = false;
    await render([]);
    assert.equal(host.textContent, "Paid: 5", "recovered no-op reads still clear errors and restore hydration");
    assert.equal(locks, 1, "recovered no-op reads must return to skipping the lock");
    assert.equal(writes, 0);
  } finally { await act(async () => root.unmount()); host.remove(); }
});

test("history changes re-read under the wallet lock and reject a replaced binding", async () => {
  for (const replace of [false, true]) {
    const values = new Map();
    const storage = {
      getItem: key => values.get(key) ?? null,
      setItem: (key, value) => values.set(key, value),
      removeItem: key => values.delete(key),
    };
    let release;
    let locks = 0;
    const metadata = createWalletMetadata({ storage, scope: "history-test", transact: change => {
      locks++;
      return new Promise((resolve, reject) => {
        release = () => { try { resolve(change()); } catch (error) { reject(error); } };
      });
    } });
    const other = createWalletMetadata({ storage, scope: "history-test" });
    metadata.activate("old"); other.activate("old");
    other.setItem("glass_requests", JSON.stringify(initial));
    const history = createRequestHistory({ storage: metadata.bind(), key: "glass_requests" });
    const added = { request: "new-request", paid: 0 };
    const pending = history.update(list => [...list, added]);
    assert.equal(locks, 1);
    assert.deepEqual(history.read(), initial, "the unlocked preview cannot write");
    if (replace) other.activate("replacement");
    const concurrent = { request: "saved-in-other-tab", paid: 0 };
    other.setItem("glass_requests", JSON.stringify([concurrent]));
    release();
    if (replace) {
      await assert.rejects(pending, /metadata changed/);
      assert.deepEqual(JSON.parse(other.getItem("glass_requests")), [concurrent]);
    } else {
      await pending;
      assert.deepEqual(history.read(), [concurrent, added], "the committed list must merge the latest saved rows");
    }
  }
});
