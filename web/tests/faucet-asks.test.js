import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test, { afterEach } from "node:test";
import { createHash } from "node:crypto";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { activityHistory } from "../client/src/activity.js";
import * as helpers from "../client/src/faucet-asks.js";
import * as attempts from "../client/src/faucet-attempts.js";
import { createFaucetActions } from "../client/src/get-coins.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const tick = () => new Promise((resolve) => setImmediate(resolve));
const code = transformSync(readFileSync(new URL("../client/src/use-faucet-asks.js", import.meta.url), "utf8"), { format: "cjs" }).code;
const address = "faucet-address";
const request = "saved-wallet-request";
const offers = { providers: ["github", "google"], welcome: true, amounts: { welcome: 5, claim: 100 } };
const coinId = (label) => createHash("sha256").update(label).digest("hex");
const receipt = (payment_status, payment_coins = []) => ({ payment_status, payment_coins: payment_coins.map(coinId) });
const coinAmount = (coin) => coin.includes("claim") ? 100 : 5;
const preconfirmed = (coin = "welcome-coin") => activityHistory({
  history: [], receipt: false, incoming: [{ coin: coinId(coin), amount: coinAmount(coin), address, timestamp: 1 }], requests: [],
}).transfers;
const received = (coin = "welcome-coin", id = 7) => activityHistory({
  history: [{ id, coin: coinId(coin), amount: coinAmount(coin), counterparty: address, direction: "received", status: "confirmed", confirmation: "confirmed", timestamp: 2 }],
  receipt: false, incoming: [], requests: [],
}).transfers;

const storedRows = (storage) => JSON.parse(storage.getItem("glass_requests") ?? "[]");
function session(initial = []) {
  const values = new Map(initial);
  return { getItem: (key) => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: (key) => values.delete(key) };
}

// Real browser tabs share a lock manager. Each request belongs to one tab;
// closing that page releases its held lock even if its HTTP promise is lost.
function browserLockManager() {
  let held = null;
  const waiters = new Set();
  const release = (token) => {
    if (held !== token) return;
    held = null;
    for (const wake of [...waiters]) wake();
  };
  return {
    forTab(owner) {
      return {
        async query() { return { held: held ? [{ name: held.name, mode: "exclusive" }] : [], pending: [] }; },
        async request(name, options, operation) {
          assert.equal(name, attempts.FAUCET_SUBMISSION_LOCK);
          if (options.ifAvailable) {
            if (held) return operation(null);
            const token = { name, owner };
            held = token;
            try { return await operation({ name, mode: "exclusive" }); }
            finally { release(token); }
          }
          assert.equal(options.mode, "shared");
          if (options.signal?.aborted) throw options.signal.reason;
          if (held) await new Promise((resolve, reject) => {
            const done = () => {
              if (held) return;
              waiters.delete(done);
              options.signal?.removeEventListener("abort", aborted);
              resolve();
            };
            const aborted = () => { waiters.delete(done); reject(options.signal.reason); };
            waiters.add(done);
            options.signal?.addEventListener("abort", aborted, { once: true });
          });
          return operation({ name, mode: "shared" });
        },
      };
    },
    close(owner) { if (held?.owner === owner) release(held); },
  };
}
const activeClosers = new Set();
afterEach(async () => { for (const close of [...activeClosers]) await close(); });
const browserLocks = new WeakMap();
const browserViews = new WeakMap();
function locksFor(storage) {
  if (!browserLocks.has(storage)) browserLocks.set(storage, browserLockManager());
  return browserLocks.get(storage);
}

// Run the production hook with independent per-tab session/lifecycle state.
// The checked updater reads shared storage synchronously, as main.jsx does.
async function harness({ rows = [], transfers = [], sdkTransfers, outcome = null, submit = async () => "new", welcomed = null,
  storage = dom.window.localStorage, tabSession = session(), navigationType = "navigate", wallet = {}, offered = offers, failInitialWrite = false, locks = locksFor(storage) } = {}) {
  if (!storage.getItem("glass_requests")) storage.setItem("glass_requests", JSON.stringify(rows));
  const submitted = [], navigations = [], contactUpdates = [];
  const tabWindow = new dom.window.EventTarget();
  const tabIdentity = {};
  if (!browserViews.has(storage)) browserViews.set(storage, new Set());
  const tabView = { window: tabWindow, sync: null };
  let current, sdkHistory = sdkTransfers ?? transfers, uiHistory = transfers, suppliedOffers = offered, failWrite = failInitialWrite, beforeUpdate = null;
  const context = {
    module: { exports: {} }, window: tabWindow, sessionStorage: tabSession,
    navigator: { locks: locks?.forTab?.(tabIdentity) }, AbortController,
    performance: { getEntriesByType: () => [{ type: navigationType }] },
    location: { assign: (url) => {
      const saved = JSON.parse(storage.getItem("glass_requests"));
      assert.equal(saved.find((entry) => entry.faucet)?.state, "asked", "the sign-in ask is persisted before navigating away");
      navigations.push(url);
    } },
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom") return { flushSync };
      if (name.includes("client-wallet")) return {
        FAUCET: "/faucet", faucetRequest: async () => request, parseRequest: async () => ({ address }),
        getHistory: async (limit) => { assert.equal(limit, Number.MAX_SAFE_INTEGER); return { transfers: sdkHistory }; }, ...wallet,
      };
      if (name.includes("captcha")) {
        const send = async (to) => { submitted.push(to); return submit(to); };
        return { CAPTCHA: "/create", retryWelcome: send, welcome: send };
      }
      if (name === "./faucet.jsx") return { faucetOutcome: outcome };
      if (name === "./faucet-asks.js") return helpers;
      if (name === "./faucet-attempts.js") return attempts;
      if (name.includes("get-coins")) return { createFaucetActions };
      throw new Error(`Unexpected hook dependency ${name}`);
    },
  };
  vm.runInNewContext(code, context);
  const { useFaucetAsks } = context.module.exports;
  function App({ history }) {
    const [requests, setRequests] = React.useState(() => JSON.parse(storage.getItem("glass_requests")));
    React.useEffect(() => {
      tabView.sync = setRequests;
      browserViews.get(storage).add(tabView);
      return () => browserViews.get(storage).delete(tabView);
    }, []);
    const [contacts, setContacts] = React.useState({ [address]: { name: "Faucet", faucet: true, ...(welcomed ? { welcomed } : {}) } });
    const updateRequests = (change) => {
      if (beforeUpdate) { const action = beforeUpdate; beforeUpdate = null; action(storage); }
      const list = storedRows(storage);
      const next = change(list);
      if (next === list) return true;
      if (failWrite) { failWrite = false; return false; }
      try { storage.setItem("glass_requests", JSON.stringify(next)); } catch { return false; }
      setRequests(next);
      for (const view of browserViews.get(storage)) {
        if (view === tabView) continue;
        view.sync(next);
        view.window.dispatchEvent(new dom.window.StorageEvent("storage", { key: "glass_requests", newValue: JSON.stringify(next) }));
      }
      return true;
    };
    const updateContact = (payee, patch) => {
      contactUpdates.push({ payee, patch });
      setContacts((all) => ({ ...all, [payee]: { ...all[payee], ...patch } }));
    };
    const hook = useFaucetAsks({ offers: suppliedOffers, requests, contacts, transfers: history, updateRequests, updateContact, openWallet: async () => {} });
    current = { ...hook, requests, contacts };
    return React.createElement("pre", null, JSON.stringify({ requests, contacts, busy: hook.busy }));
  }
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  const render = async (history) => act(async () => { uiHistory = history; root.render(React.createElement(App, { history })); await tick(); });
  await render(transfers);
  const close = async () => {
    if (!activeClosers.delete(close)) return;
    await act(async () => { root.unmount(); locks?.close?.(tabIdentity); await tick(); });
    host.remove();
  };
  activeClosers.add(close);
  return {
    state: () => current, submitted, navigations, contactUpdates, storage, tabSession,
    async ask(options) { await act(async () => { await current.onAsk(options); await tick(); }); },
    async beginAsk(options) {
      let pending;
      await act(async () => { pending = current.onAsk(options); await tick(); });
      return { async finish() { await act(async () => { await pending; await tick(); }); } };
    },
    async history(history, fullHistory = history) { sdkHistory = fullHistory; await render(history); },
    async offers(next) { suppliedOffers = next; await render(uiHistory); },
    failNextWrite() { failWrite = true; },
    replaceBeforeUpdate(next) { beforeUpdate = (target) => target.setItem("glass_requests", JSON.stringify(next)); },
    async pageshow(persisted) {
      await act(async () => {
        tabWindow.dispatchEvent(new dom.window.PageTransitionEvent("pageshow", { persisted }));
        await tick();
      });
    },
    close,
  };
}

test("redelivery admission remains retryable and never marks an uncredited wallet welcomed", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ submit: async () => receipt("redelivering", ["welcome-coin"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().busy, false);
    assert.equal(app.state().welcomed, null);
    assert.equal(JSON.parse(app.storage.getItem("glass_requests"))[0].state, "recovering");

    await app.ask();
    assert.deepEqual(app.submitted, [request, request], "a later attempt can restart expired backend recovery");
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.contactUpdates.length, 0);

    await app.history(received());
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed, "the faucet identified this exact recovered welcome and the wallet credited it");
  } finally { await app.close(); }
});

test("recovery of a known preconfirmation finishes only when its proof credits the coin", async () => {
  dom.window.localStorage.clear();
  const welcomed = "2026-01-01T00:00:00.000Z";
  const app = await harness({ transfers: preconfirmed(), welcomed, submit: async () => receipt("redelivering", ["welcome-coin"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().welcomed, welcomed);
    assert.equal(app.contactUpdates.length, 0);
    await app.history(preconfirmed());
    assert.equal(app.state().ask.state, "recovering", "an announcement is insufficient for proof recovery");
    await app.history(received());
    assert.equal(app.state().ask, null);
  } finally { await app.close(); }
});

test("recovery of an already credited welcome settles without another payment", async () => {
  dom.window.localStorage.clear();
  const first = await harness({ transfers: received(), submit: async () => receipt("redelivering", ["welcome-coin"]) });
  await first.ask();
  assert.equal(first.state().ask, null, "the wallet already holds the proof it asked to recover");
  await first.close();

  const returned = await harness({ transfers: received(), submit: async () => receipt("redelivering", ["welcome-coin"]) });
  try {
    assert.equal(returned.state().ask, null);
    assert.equal(returned.state().welcomed, null, "this restored UI has no welcome provenance yet");
    await returned.ask();
    assert.equal(returned.submitted.length, 1);
    assert.equal(returned.state().ask, null);
    assert.ok(returned.state().welcomed, "the exact recovery receipt restores the welcome marker");
    await returned.history([...received("missing-coin", 8), ...received()]);
    assert.equal(returned.state().ask, null);
  } finally { await returned.close(); }
});

test("an announcement racing a redelivery response cannot finish recovery before receipt", async () => {
  dom.window.localStorage.clear();
  let finish;
  const app = await harness({ submit: () => new Promise((resolve) => { finish = resolve; }) });
  try {
    const pending = await app.beginAsk();
    assert.equal(app.state().ask.state, "asked");
    await app.history(preconfirmed());
    assert.equal(app.state().ask.state, "asked", "admission must classify the ask before an announcement can answer it");
    assert.equal(app.contactUpdates.length, 0);
    finish(receipt("redelivering", ["welcome-coin"]));
    await pending.finish();
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.contactUpdates.length, 0);
    await app.history(received());
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("a known welcome recovery keeps its receipt requirement when admission answers pending", async () => {
  dom.window.localStorage.clear();
  const welcomed = "2026-01-01T00:00:00.000Z";
  const app = await harness({ transfers: preconfirmed(), welcomed, submit: async () => receipt("pending", ["welcome-coin"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().ask.recovery, true);
    await app.history(preconfirmed());
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.contactUpdates.length, 0);
    await app.history(received());
    assert.equal(app.state().ask, null, "receipt of the already known coin answers the recovery");
  } finally { await app.close(); }
});

test("a welcome ask interrupted by reload can still settle when its payment arrives", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, {
    faucet: true, provider: null, state: "asked", address, request,
    created: "2026-01-01T00:00:00.000Z", amount: 5, before: [], receivedBefore: [],
  });
  const app = await harness({ rows: [row], tabSession, navigationType: "reload" });
  try {
    assert.equal(app.state().ask.state, "interrupted", "the owning tab can retry without claiming admission was refused");
    assert.equal(app.state().busy, false, "the previous page's POST is no longer active here");
    await app.history(received());
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed, "an actual payment can answer the interrupted welcome ask");
  } finally { await app.close(); }
});

test("reload without an OAuth callback restores a retryable persisted sign-in", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  assert.equal(first.navigations.length, 1);
  assert.equal(first.state().ask.state, "asked");
  const tabSession = first.tabSession;
  await first.close();

  const returned = await harness({ tabSession, navigationType: "reload" });
  try {
    assert.equal(returned.state().ask.state, "failed");
    assert.match(returned.state().ask.note, /Sign-in did not finish/);
    await returned.ask({ provider: "google" });
    assert.equal(returned.navigations.length, 1);
    assert.match(returned.navigations[0], /login\/google/);
  } finally { await returned.close(); }
});

test("Back through the browser page cache restores an abandoned sign-in without replaying a callback", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request, created: "2026-01-01T00:00:00.000Z", amount: 100, before: [] });
  const app = await harness({ rows: [row], tabSession, outcome: { state: "failed", note: "Sign-in cancelled" } });
  try {
    assert.equal(app.state().ask.note, "Sign-in cancelled", "the callback takes precedence on the initial load");
    await app.ask({ provider: "google" });
    assert.equal(app.state().ask.state, "asked");
    await app.pageshow(false);
    assert.equal(app.state().ask.state, "asked", "ordinary pageshow does not interrupt a live sign-in");
    await app.pageshow(true);
    assert.equal(app.state().ask.state, "failed");
    assert.match(app.state().ask.note, /Sign-in did not finish/);
    assert.notEqual(app.state().ask.note, "Sign-in cancelled", "the previous load's callback is not applied to the new ask");
    await app.ask({ provider: "github" });
    assert.equal(app.navigations.length, 2);
  } finally { await app.close(); }
});

test("a successful callback keeps its payment queued instead of interrupting the sign-in", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request, created: "2026-01-01T00:00:00.000Z", amount: 100, before: [] });
  const app = await harness({
    rows: [row], tabSession,
    outcome: { state: "queued", note: "" },
  });
  try {
    assert.equal(app.state().ask.state, "queued");
    await app.pageshow(true);
    assert.equal(app.state().ask.state, "queued");
  } finally { await app.close(); }
});

test("the welcome's receipt preserves a failed newer claim until a distinct payment arrives", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ transfers: preconfirmed() });
  try {
    await app.ask({ provider: "github" });
    await app.pageshow(true);
    assert.equal(app.state().ask.state, "failed");
    await app.history(received());
    assert.equal(app.state().ask.state, "failed", "the welcome's changing Activity ID cannot answer the new claim");
    assert.equal(app.contactUpdates.length, 0);
    await app.history([...received("claim-coin", 8), ...received()]);
    assert.equal(app.state().ask, null);
    assert.equal(app.state().welcomed, null, "a sign-in payment is not a welcome");
  } finally { await app.close(); }
});

test("an unrelated wallet tab cannot interrupt another tab's active OAuth sign-in", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const active = storedRows(first.storage)[0];
  const second = await harness();
  try {
    assert.equal(second.state().ask.state, "asked");
    assert.equal(storedRows(first.storage)[0].attempt, active.attempt);
    await second.pageshow(true);
    assert.equal(storedRows(first.storage)[0].state, "asked", "a foreign tab has no evidence that this sign-in was interrupted");
    assert.equal(attempts.readFaucetAttempt(second.tabSession), null);
  } finally { await second.close(); await first.close(); }
});

test("a fresh tab inheriting sessionStorage does not interrupt the opener's OAuth", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const cloned = session([[attempts.FAUCET_ATTEMPT_KEY, first.tabSession.getItem(attempts.FAUCET_ATTEMPT_KEY)]]);
  const second = await harness({ tabSession: cloned });
  try {
    assert.equal(second.state().ask.state, "asked");
    assert.equal(attempts.readFaucetAttempt(cloned), null, "normal navigation drops inherited ownership");
    assert.ok(attempts.readFaucetAttempt(first.tabSession));
    await second.pageshow(true);
    assert.equal(storedRows(first.storage)[0].state, "asked");
  } finally { await second.close(); await first.close(); }
});

test("reload during welcome submission offers retry of the same request", async () => {
  dom.window.localStorage.clear();
  const first = await harness({ submit: () => new Promise(() => {}) });
  await first.beginAsk();
  const tabSession = first.tabSession;
  assert.equal(first.state().ask.state, "asked");
  await first.close();
  const returned = await harness({ tabSession, navigationType: "reload" });
  try {
    assert.equal(returned.state().ask.state, "interrupted");
    assert.match(returned.state().ask.note, /Retry to check the same request/);
    await returned.ask();
    assert.deepEqual(returned.submitted, [request]);
    assert.equal(returned.state().ask.state, "queued");
  } finally { await returned.close(); }
});

test("a callback restores a removed row from its owning tab's saved attempt", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const tabSession = first.tabSession, attempt = first.state().ask.attempt;
  await first.close();
  first.storage.setItem("glass_requests", "[]");
  const returned = await harness({ tabSession, outcome: { state: "failed", note: "Sign-in cancelled" } });
  try {
    assert.equal(returned.state().ask.attempt, attempt);
    assert.equal(returned.state().ask.state, "failed");
    assert.equal(returned.state().ask.note, "Sign-in cancelled");
    assert.equal(storedRows(returned.storage).length, 1);
  } finally { await returned.close(); }
});

test("a callback with no saved ask remains visible as a notice", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ outcome: { state: "failed", note: "The sign-in expired" } });
  try {
    assert.equal(app.state().ask, null);
    assert.equal(app.state().notice.description, "The sign-in expired");
  } finally { await app.close(); }
});

test("a new welcome payment alone records the welcome time", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask();
    await app.history(preconfirmed());
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
    assert.equal(app.contactUpdates.length, 1);
  } finally { await app.close(); }
});

test("the SDK baseline excludes old payments not yet loaded in Activity", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ transfers: [], sdkTransfers: received() });
  try {
    await app.ask({ provider: "github" });
    await app.history(received());
    assert.equal(app.state().ask.state, "asked");
    assert.equal(app.contactUpdates.length, 0);
    await app.history([...received("new-claim", 8), ...received()]);
    assert.equal(app.state().ask, null);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("already received recovery settles even when that coin is outside the Activity window", async () => {
  dom.window.localStorage.clear();
  const welcomed = "2026-01-01T00:00:00.000Z";
  const app = await harness({ transfers: [], sdkTransfers: received(), welcomed, submit: async () => receipt("redelivering", ["welcome-coin"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask, null, "the full wallet already holds the proof, even though Activity omits it");
    assert.equal(storedRows(app.storage).length, 0);
    assert.equal(app.state().welcomed, welcomed, "proof recovery preserves the original welcome time");
    assert.equal(app.contactUpdates.length, 1, "verified recovery updates the welcome marker");
  } finally { await app.close(); }
});

test("pre-row wallet and baseline failures are reported without submitting", async () => {
  for (const wallet of [
    { faucetRequest: async () => { throw new Error("Could not prepare the faucet request"); } },
    { parseRequest: async () => { throw new Error("Could not read the faucet request"); } },
    { getHistory: async () => { throw new Error("Could not read wallet history"); } },
  ]) {
    dom.window.localStorage.clear();
    const app = await harness({ wallet });
    try {
      await app.ask({ provider: "github" });
      assert.match(app.state().notice.description, /Could not/);
      assert.equal(app.state().ask, null);
      assert.equal(app.state().busy, false);
      assert.equal(app.submitted.length, 0);
      assert.equal(app.navigations.length, 0);
    } finally { await app.close(); }
  }
});

test("failed ask persistence stops submission and navigation with a visible error", async () => {
  for (const options of [undefined, { provider: "github" }]) {
    dom.window.localStorage.clear();
    const app = await harness();
    try {
      app.failNextWrite();
      await app.ask(options);
      assert.match(app.state().notice.description, /Could not save the faucet ask/);
      assert.equal(app.submitted.length, 0);
      assert.equal(app.navigations.length, 0);
      assert.equal(app.state().busy, false);
      assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
    } finally { await app.close(); }
  }
});

test("a declined latest-row settlement cannot stamp welcomed", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask();
    const newer = { ...app.state().ask, attempt: "newer-attempt", provider: "github" };
    app.replaceBeforeUpdate([newer]);
    await app.history(preconfirmed());
    assert.equal(storedRows(app.storage)[0].attempt, "newer-attempt");
    assert.equal(app.contactUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("a failed settlement write cannot stamp welcomed", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask();
    app.failNextWrite();
    await app.history(preconfirmed());
    assert.equal(storedRows(app.storage).length, 1);
    assert.equal(app.contactUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("a second tab cannot replace a live welcome submission or label it interrupted", async () => {
  dom.window.localStorage.clear();
  let finish;
  const first = await harness({ submit: () => new Promise((resolve) => { finish = resolve; }) });
  const pending = await first.beginAsk();
  const original = storedRows(first.storage)[0];
  const second = await harness();
  try {
    assert.equal(second.state().busy, true, "Web Locks report the first tab's live HTTP operation");
    assert.equal(attempts.faucetAskIsUncertain(second.state().ask, second.state().busy), false);
    assert.equal(second.state().ask.state, "asked");
    await second.ask({ provider: "github" });
    assert.equal(second.navigations.length, 0, "a sign-in cannot replace the live welcome");
    assert.equal(second.submitted.length, 0);
    assert.equal(storedRows(second.storage)[0].attempt, original.attempt);
    finish("new"); await pending.finish();
    assert.equal(second.state().busy, false, "the other tab is woken when submission finishes");
    assert.equal(second.state().ask.state, "queued");
    assert.equal(storedRows(second.storage)[0].attempt, original.attempt);
  } finally { await second.close(); await first.close(); }
});

test("an older OAuth callback cannot overwrite another tab's newer ask", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const oldSession = first.tabSession;
  await first.close();
  const second = await harness();
  await second.ask({ provider: "google" });
  const newer = storedRows(second.storage)[0];
  const returned = await harness({ tabSession: oldSession, outcome: { state: "failed", note: "Sign-in cancelled" } });
  try {
    assert.equal(returned.state().ask.attempt, newer.attempt);
    assert.equal(returned.state().ask.state, "asked");
    assert.equal(returned.state().notice.description, "Sign-in cancelled");
  } finally { await returned.close(); await second.close(); }
});

test("a permanent welcome refusal reaches the offer suppression callback", async () => {
  dom.window.localStorage.clear();
  const blocked = [];
  const app = await harness({ offered: { ...offers, onUnavailable: (reason) => blocked.push(reason) }, submit: async () => {
    const error = new Error("This faucet cannot pay this request"); error.reason = "request"; error.permanent = true; throw error;
  } });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "failed");
    assert.deepEqual(blocked, ["request"]);
  } finally { await app.close(); }
});

test("retrying an interrupted welcome recognizes a known preconfirmation without a welcome marker", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ transfers: [], sdkTransfers: preconfirmed(), submit: async () => receipt("pending", ["welcome-coin"]) });
  try {
    await app.ask();
    assert.equal(app.state().welcomed, null);
    assert.equal(app.state().ask.recovery, true, "the SDK knows this payment even though the earlier welcome row was lost");
    await app.history(received());
    assert.equal(app.state().ask, null, "receipt of the existing coin must finish the retry");
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("session marker persistence failure is reported before an OAuth redirect", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ tabSession: { getItem: () => null, setItem() { throw new Error("Session storage is unavailable"); } } });
  try {
    await app.ask({ provider: "github" });
    assert.equal(app.state().notice.description, "Session storage is unavailable");
    assert.equal(app.state().ask, null);
    assert.equal(app.navigations.length, 0);
    assert.equal(app.state().busy, false);
  } finally { await app.close(); }
});

test("a callback whose Activity write fails remains visible and retains its return record", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request, amount: 100, before: [] });
  const app = await harness({ rows: [row], tabSession, failInitialWrite: true, outcome: { state: "failed", note: "Sign-in cancelled" } });
  try {
    assert.equal(app.state().ask.state, "asked");
    assert.equal(app.state().notice.description, "Sign-in cancelled");
    assert.equal(attempts.readFaucetAttempt(tabSession).attempt, row.attempt, "the outcome can be associated with this attempt again");
  } finally { await app.close(); }
});

test("a permanent refusal blocks welcome retries until capability discovery enables them again", async () => {
  dom.window.localStorage.clear();
  let calls = 0;
  const app = await harness({ submit: async () => {
    if (++calls === 1) { const error = new Error("Bad faucet configuration"); error.reason = "request"; error.permanent = true; throw error; }
    return receipt("pending");
  } });
  try {
    await app.ask();
    assert.equal(app.state().ask.unavailable, "request");
    await app.offers({ ...offers, welcome: false });
    await app.ask();
    assert.equal(calls, 1);
    assert.match(app.state().notice.description, /unavailable/);
    await app.offers({ ...offers, welcome: true });
    await app.ask();
    assert.equal(calls, 2);
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().ask.unavailable, undefined);
  } finally { await app.close(); }
});

test("abandoned OAuth can be explicitly restarted after normal navigation or a markerless hand-off", async () => {
  for (const sameSession of [true, false]) {
    dom.window.localStorage.clear();
    const first = await harness();
    await first.ask({ provider: "github" });
    const original = storedRows(first.storage)[0];
    const tabSession = sameSession ? first.tabSession : session();
    await first.close();
    const returned = await harness({ tabSession, navigationType: "navigate" });
    try {
      assert.equal(returned.state().ask.state, "asked", "a missing callback must not invent a refusal");
      assert.equal(attempts.faucetAskIsUncertain(returned.state().ask, returned.state().busy), true, "typed URLs, bookmarks, new tabs and hand-offs retain an explicit restart");
      await returned.ask({ provider: "google" });
      assert.equal(returned.navigations.length, 1);
      assert.match(returned.navigations[0], /login\/google/);
      assert.notEqual(storedRows(returned.storage)[0].attempt, original.attempt);
    } finally { await returned.close(); }
  }
});

test("closing the live welcome owner makes the shared ask retryable without replacing it early", async () => {
  dom.window.localStorage.clear();
  const first = await harness({ submit: () => new Promise(() => {}) });
  await first.beginAsk();
  const original = storedRows(first.storage)[0];
  const second = await harness();
  try {
    assert.equal(second.state().busy, true);
    assert.equal(attempts.faucetAskIsUncertain(second.state().ask, second.state().busy), false);
    await first.close();
    assert.equal(second.state().busy, false, "closing the page releases its submission lock");
    assert.equal(attempts.faucetAskIsUncertain(second.state().ask, second.state().busy), true);
    assert.equal(storedRows(second.storage)[0].attempt, original.attempt);
    await second.ask();
    assert.equal(second.submitted.length, 1);
    assert.equal(second.state().ask.state, "queued");
  } finally { await second.close(); }
});

test("a fresh faucet admission is a welcome even when the wallet holds an older sign-in claim", async () => {
  dom.window.localStorage.clear();
  // A faucet reset/replacement can answer new despite the older faucet's
  // claim in this wallet; admission is authoritative over client guesses.
  const claim = received("older-claim", 7);
  assert.equal(claim[0].amount, 100);
  const app = await harness({ transfers: claim, submit: async () => receipt("new") });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "queued");
    assert.equal(Boolean(app.state().ask.recovery), false);
    assert.equal(app.state().welcomed, null);
    await app.history(claim);
    assert.equal(app.state().ask.state, "queued", "the old claim cannot answer the fresh welcome");
    await app.history([...received("new-welcome", 8), ...claim]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("an already received exact welcome restores the welcome marker in a browser with no provenance", async () => {
  dom.window.localStorage.clear();
  const app = await harness({
    transfers: [], sdkTransfers: received("restored-welcome", 7),
    submit: async () => receipt("redelivering", ["restored-welcome"]),
  });
  try {
    assert.equal(app.state().welcomed, null);
    await app.ask();
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed, "the exact admitted welcome proof is already credited");
    assert.equal(app.contactUpdates.length, 1);
  } finally { await app.close(); }
});

test("a completed daily claim cannot settle recovery of a different welcome", async () => {
  dom.window.localStorage.clear();
  const claim = received("daily-claim", 7);
  const app = await harness({ transfers: claim, submit: async () => receipt("redelivering", ["missing-welcome"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    assert.deepEqual([...app.state().ask.payment_coins], [coinId("missing-welcome")]);
    assert.equal(app.state().welcomed, null);
    await app.history([...preconfirmed("missing-welcome"), ...claim]);
    assert.equal(app.state().ask.state, "recovering", "a preconfirmation is not the recovered proof");
    await app.history([...received("missing-welcome", 8), ...claim]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("all explicitly recovered coins must be credited before a multi-payment recovery settles", async () => {
  dom.window.localStorage.clear();
  const claim = received("daily-claim", 7);
  const app = await harness({ transfers: claim, submit: async () => receipt("redelivering", ["daily-claim", "missing-welcome"]) });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    await app.history(claim);
    assert.equal(app.state().ask.state, "recovering", "one completed claim does not satisfy the other recovery target");
    await app.history([...received("missing-welcome", 8), ...claim]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("legacy recovery is acknowledged without a permanent pending row or invented credit", async () => {
  dom.window.localStorage.clear();
  const claim = received("daily-claim", 7);
  const app = await harness({ transfers: claim, submit: async () => "redelivering" });
  try {
    await app.ask();
    assert.equal(app.state().ask, null);
    assert.equal(app.state().notice.title, "Proof redelivery requested");
    assert.match(app.state().notice.description, /cannot|not identify|not report|track/i);
    assert.equal(app.state().welcomed, null, "request acknowledgement cannot establish receipt of a welcome");
    assert.equal(app.contactUpdates.length, 0);
    assert.equal(app.state().busy, false);
    assert.equal(app.submitted.length, 1);
    await app.history([...claim, ...received("later-welcome", 8)]);
    assert.equal(app.state().ask, null, "an actual later payment does not resurrect the acknowledged command");
    assert.equal(app.state().welcomed, null);
    assert.equal(app.submitted.length, 1, "receiving a proof requires no extra captcha");
  } finally { await app.close(); }
});

test("a failed shared-busy probe does not block an atomic submission that can still acquire the lock", async () => {
  dom.window.localStorage.clear();
  const manager = browserLockManager();
  const locks = {
    forTab(owner) {
      const tab = manager.forTab(owner);
      return { ...tab, query: async () => { throw new Error("Could not inspect browser locks"); } };
    },
    close: (owner) => manager.close(owner),
  };
  const app = await harness({ locks });
  try {
    assert.equal(app.state().busy, false, "a failed probe cannot leave the initial checking state locked");
    assert.match(app.state().notice.description, /Could not inspect browser locks/);
    await app.ask();
    assert.equal(app.submitted.length, 1, "the actual lock request remains the authority for admitting a submission");
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().busy, false);
  } finally { await app.close(); }
});

test("recovery combines an old credited SDK target with a later proof outside the same Activity window", async () => {
  dom.window.localStorage.clear();
  const oldClaim = received("old-daily-claim", 7);
  const app = await harness({
    transfers: [], sdkTransfers: oldClaim,
    submit: async () => receipt("redelivering", ["old-daily-claim", "late-welcome"]),
  });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering", "the old claim alone cannot answer the missing proof");
    // The full snapshot retains the old target even when Activity's latest
    // window contains only the newly received welcome.
    await app.history(received("late-welcome", 8));
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("recovery reloads full history when target identities arrive after the proofs", async () => {
  dom.window.localStorage.clear();
  const welcomed = "2026-01-01T00:00:00.000Z";
  const oldWelcome = received("old-welcome", 7);
  const lateClaim = received("late-claim", 8);
  let finish;
  const app = await harness({ welcomed, transfers: [], sdkTransfers: oldWelcome,
    submit: () => new Promise((resolve) => { finish = resolve; }) });
  try {
    const pending = await app.beginAsk();
    assert.equal(app.state().ask.recovery, true);
    assert.equal(app.state().ask.payment_coins, undefined);
    // Activity contains only the last proof; the old proof remains in SDK
    // history. No further history change follows the admission response.
    await app.history(lateClaim, [...oldWelcome, ...lateClaim]);
    finish(receipt("redelivering", ["old-welcome", "late-claim"]));
    await pending.finish();
    assert.equal(app.state().ask, null, "the late target list must trigger a complete history lookup");
    assert.equal(app.state().welcomed, welcomed);
    assert.equal(app.submitted.length, 1, "settlement needs no reload or additional captcha");
  } finally { await app.close(); }
});

test("a persisted multi-target recovery reloads full SDK history when Activity omits an old target", async () => {
  dom.window.localStorage.clear();
  const oldClaim = received("old-daily-claim", 7);
  const first = await harness({
    transfers: [], sdkTransfers: oldClaim,
    submit: async () => receipt("redelivering", ["old-daily-claim", "late-welcome"]),
  });
  await first.ask();
  assert.equal(first.state().ask.state, "recovering");
  const savedAttempt = first.state().ask.attempt;
  await first.close();
  const restored = await harness({
    transfers: received("late-welcome", 8),
    sdkTransfers: [...oldClaim, ...received("late-welcome", 8)],
  });
  try {
    assert.equal(restored.state().ask, null, "both exact proofs are in the wallet despite its short Activity view");
    assert.ok(restored.state().welcomed);
    assert.equal(storedRows(restored.storage).some((entry) => entry.attempt === savedAttempt), false);
    assert.equal(restored.submitted.length, 0, "reloading an already fulfilled recovery needs no new captcha");
  } finally { await restored.close(); }
});

test("recovery retains credited targets that leave Activity before the final missing proof arrives", async () => {
  dom.window.localStorage.clear();
  const firstProof = received("old-daily-claim", 7);
  const secondProof = received("earlier-welcome", 8);
  const finalProof = received("final-welcome", 9);
  const app = await harness({
    transfers: [], sdkTransfers: firstProof,
    submit: async () => receipt("redelivering", ["old-daily-claim", "earlier-welcome", "final-welcome"]),
  });
  try {
    await app.ask();
    assert.equal(app.state().ask.state, "recovering");
    await app.history(secondProof, [...firstProof, ...secondProof]);
    assert.equal(app.state().ask.state, "recovering", "two of the three exact targets are credited");
    // Other activity can evict the second proof before the last proof is
    // credited. The wallet's full history still retains that received coin.
    await app.history([], [...firstProof, ...secondProof]);
    assert.equal(app.state().ask.state, "recovering");
    await app.history(finalProof, [...firstProof, ...secondProof, ...finalProof]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("oversized and statusless accepted recoveries finish as acknowledgements without new credit", async () => {
  const welcomed = "2026-01-01T00:00:00.000Z";
  const responses = [
    { payment_status: "redelivering", payment_coins: Array(10_001).fill(coinId("welcome-coin")) },
    undefined,
  ];
  for (const response of responses) {
    dom.window.localStorage.clear();
    const app = await harness({ welcomed, transfers: received(), submit: async () => response });
    try {
      await app.ask();
      assert.equal(app.state().ask, null, "unknown recovery targets cannot leave an impossible pending ask");
      assert.equal(app.state().notice.title, "Proof redelivery requested");
      assert.match(app.state().notice.description, /cannot|not identify|not report|track/i);
      assert.equal(app.state().welcomed, welcomed);
      assert.equal(app.contactUpdates.length, 0);
      assert.equal(app.submitted.length, 1);
      assert.equal(storedRows(app.storage).some((row) => row.faucet), false);
    } finally { await app.close(); }
  }
});

test("a persisted accepted recovery without targets is acknowledged once without another captcha", async () => {
  dom.window.localStorage.clear();
  const row = {
    faucet: true, provider: null, state: "recovering", recovery: true, payment_coins: null,
    request, address, attempt: "legacy-recovery", before: [], created: "2026-01-01T00:00:00.000Z",
  };
  const first = await harness({ rows: [row], transfers: received("daily-claim") });
  try {
    assert.equal(first.state().ask, null);
    assert.equal(first.state().notice.title, "Proof redelivery requested");
    assert.equal(first.submitted.length, 0);
    assert.equal(first.contactUpdates.length, 0);
    assert.equal(first.state().welcomed, null);
  } finally { await first.close(); }
  const reloaded = await harness();
  try {
    assert.equal(reloaded.state().ask, null);
    assert.equal(reloaded.state().notice, null, "the removed acknowledgement is not replayed on every reload");
    assert.equal(reloaded.submitted.length, 0);
  } finally { await reloaded.close(); }
});

test("an unknown recovery acknowledgement cannot remove a newer tab's ask", async () => {
  dom.window.localStorage.clear();
  let finish;
  const app = await harness({ submit: () => new Promise((resolve) => { finish = resolve; }) });
  try {
    const pending = await app.beginAsk();
    const newer = { ...app.state().ask, attempt: "newer-tab-attempt", provider: "github" };
    app.replaceBeforeUpdate([newer]);
    finish("redelivering");
    await pending.finish();
    assert.equal(storedRows(app.storage)[0].attempt, newer.attempt);
    assert.equal(app.contactUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("interrupted and failed recovery attempts are not acknowledged as accepted commands", async () => {
  for (const state of ["asked", "failed"]) {
    dom.window.localStorage.clear();
    const row = {
      faucet: true, provider: null, state, recovery: true, payment_coins: null,
      request, address, attempt: `unaccepted-${state}`, before: [], created: "2026-01-01T00:00:00.000Z",
    };
    const app = await harness({ rows: [row], transfers: received("daily-claim") });
    try {
      assert.equal(app.state().ask.state, state);
      assert.equal(storedRows(app.storage)[0].attempt, row.attempt);
      assert.equal(app.state().notice?.title === "Proof redelivery requested", false);
      assert.equal(app.submitted.length, 0);
      assert.equal(app.contactUpdates.length, 0);
    } finally { await app.close(); }
  }
});

test("missing or incomplete Web Locks disables faucet submissions instead of silently dropping the cross-tab guard", async () => {
  let lockOperations = 0;
  const partialManagers = [
    null,
    { forTab: () => ({ query: async () => ({ held: [] }) }) },
    { forTab: () => ({ request: async (_name, _options, operation) => { lockOperations += 1; return operation({}); } }) },
  ];
  for (const locks of partialManagers) {
    dom.window.localStorage.clear();
    const row = {
      faucet: true, provider: null, state: "asked", request, address,
      attempt: "other-live-welcome", created: "2026-01-01T00:00:00.000Z", before: [],
    };
    const first = await harness({ rows: [row], locks });
    const second = await harness({ locks });
    try {
      for (const app of [first, second]) {
        assert.equal(app.state().coordinationAvailable, false);
        assert.equal(app.state().notice, null, "opening a read-only wallet does not raise an action error");
        assert.equal(app.state().busy, false);
        for (const options of [undefined, { first: true }, { provider: "github" }]) {
          await app.ask(options);
          assert.ok(app.state().notice, "an attempted submission explains why coordination is required");
          assert.match(`${app.state().notice.title} ${app.state().notice.description}`, /Web Locks|coordination|secure|HTTPS|browser/i);
        }
        assert.equal(app.submitted.length, 0);
        assert.equal(app.navigations.length, 0);
        assert.equal(storedRows(app.storage)[0].attempt, row.attempt, "the live shared ask is never replaced");
      }
      assert.equal(lockOperations, 0);
    } finally { await second.close(); await first.close(); }
  }
});

test("ambiguous legacy acceptance without a welcome stamp completes as a request acknowledgement", async () => {
  for (const response of [undefined, "pending"]) {
    dom.window.localStorage.clear();
    const app = await harness({ transfers: received("daily-claim"), submit: async () => response });
    try {
      await app.ask();
      assert.equal(app.state().ask, null, "unknown accepted payment targets cannot create a permanent queued row");
      assert.equal(app.state().notice.title, "Faucet request accepted");
      assert.match(app.state().notice.description, /accepted|identify|track/i);
      assert.equal(app.state().welcomed, null, "acceptance and an older claim do not establish a new welcome");
      assert.equal(app.contactUpdates.length, 0);
      assert.equal(app.submitted.length, 1);
      await app.history([...received("daily-claim"), ...received("later-welcome", 8)]);
      assert.equal(app.state().ask, null);
      assert.equal(app.state().welcomed, null, "an acknowledged command is not retrospectively converted into a tracked payment");
      assert.equal(app.submitted.length, 1);
    } finally { await app.close(); }
  }
});

test("a persisted ambiguous acceptance is acknowledged without another submission", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ rows: [{
    faucet: true, provider: null, state: "acknowledged", recovery: false, payment_coins: null,
    request, address, attempt: "accepted-without-targets", before: [], created: "2026-01-01T00:00:00.000Z",
  }], transfers: received("daily-claim") });
  try {
    assert.equal(app.state().ask, null);
    assert.equal(app.state().notice.title, "Faucet request accepted");
    assert.equal(app.submitted.length, 0);
    assert.equal(app.contactUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
    assert.equal(storedRows(app.storage).some((row) => row.faucet), false);
  } finally { await app.close(); }
});
