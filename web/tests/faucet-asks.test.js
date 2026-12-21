import * as faucetProviders from "../client/src/faucet-providers.js";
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
import * as faucetTab from "../client/src/faucet-tab.js";
import { createFaucetActions, createTokenStore, dailyClaimsOff, windowOf } from "../client/src/get-coins.js";
import { createWalletMetadata } from "../client/src/wallet-metadata.js";
import { createFaucetHistory } from "../client/src/faucet-history.js";
import { keepRequestHistory } from "../client/src/request-history.js";
import { makeView, requireView } from "../client/src/wallet-view.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const tick = () => new Promise((resolve) => setImmediate(resolve));
const code = transformSync(readFileSync(new URL("../client/src/use-faucet-asks.js", import.meta.url), "utf8"), { format: "cjs" }).code;
const faucetCode = transformSync(readFileSync(new URL("../client/src/faucet.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs" }).code;

// The actual callback reader, which the hook applies to what the faucet
// page returns.
function faucetModule() {
  const context = {
    module: { exports: {} }, URL, URLSearchParams,
    require(name) {
      if (name === "react") return React;
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { dailyClaimsOff, discoverFaucetActions() {} };
      if (name.includes("faucet-providers")) return faucetProviders;
      if (name.includes("faucet-attempts")) return attempts;
      if (name.includes("faucet-asks")) return helpers;
      if (name.includes("press-depth")) return { PressDepth() {} };
      if (name.includes("shell")) return { formatBtc: value => String(value) };
      throw new Error(`Unexpected faucet dependency ${name}`);
    },
  };
  vm.runInNewContext(faucetCode, context);
  return context.module.exports;
}
const address = "faucet-address";
const request = "saved-wallet-request";
let nextSignInRequest = 0;
const offers = { providers: ["github", "x"], welcome: true, amounts: { welcome: 5, claim: 100 } };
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
const atAddress = (transfers, address) => transfers.map(transfer => ({ ...transfer, counterparty: address }));

// The faucet's claim tokens: its status, and its HTTP API as the wallet
// calls it. `recorded` are the token requests a sign-in put on record, and
// `redeem` answers a redemption. A campaign in its second day: the first
// tokens' key, under day 0, and those of the days a daily token can be for.
const STATUS = { providers: ["github", "x"], issuer: "https://faucet.test", today: 20771,
  campaign: { start: 20770, days: 3 }, amount: 100, first_amount: 800,
  token_keys: [{ day: 0, key: "k0" }, { day: 20771, key: "k1" }, { day: 20772, key: "k2" }] };
function faucetApi({ recorded = [], redeem = () => [200, "paid"], status = STATUS } = {}) {
  const calls = [];
  const fetch = async (url, options) => {
    const body = options?.body && JSON.parse(options.body);
    calls.push({ url, body });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => status };
    if (url.endsWith("/tokens")) {
      return recorded.includes(body.tokens)
        ? { ok: true, status: 200, json: async () => ({ start: status.today, tokens: "answer" }) }
        : { ok: false, status: 404, json: async () => ({ error: "unknown" }) };
    }
    if (url.endsWith("/redeem")) { const [code, outcome] = redeem(body); return { ok: code === 200, status: code, json: async () => ({ outcome }) }; }
    throw new Error(`unexpected ${url}`);
  };
  return { fetch, calls };
}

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

// Run the production hook against the same wallet-scoped, asynchronous
// transactions used by the app, with independent tab session/lifecycle state.
async function harness({ rows = [], transfers = [], sdkTransfers, returned = null, submit = async () => "new", welcomed = null,
  storage: rawStorage = dom.window.localStorage, tabSession = session(), navigationType = "navigate", wallet = {}, offered = offers,
  failInitialWrite = false, deferActivation = false, locks = locksFor(rawStorage), owner = "wallet-a", network = ["test-chain", "publisher", "validator", "sequencer"],
  inspect = async () => { throw new Error("Faucet status is unavailable"); },
  // The faucet's read-only answer for a queued welcome's check.
  status = async () => { throw new Error("Faucet status is unavailable"); },
  // By default the faucet has every sign-in's token requests on record, so
  // a sign-in that returns goes on to be paid.
  api = faucetApi({ recorded: ["ask:github:3", "ask:x:3"] }), tokenStorage = session() } = {}) {
  const priorFetch = globalThis.fetch;
  globalThis.fetch = api.fetch;
  const submitted = [], navigations = [], welcomeUpdates = [], inspected = [], checked = [];
  // The faucet page's sign-in: the login address it would open, after the
  // ask is saved.
  const navigate = (url) => {
    const saved = storedRows(storage);
    assert.equal(saved.find((entry) => entry.faucet)?.state, "asked", "the sign-in ask is persisted before its sign-in opens");
    navigations.push(url);
  };
  const walletListeners = new Set();
  const faucetPage = faucetModule();
  const tabWindow = new dom.window.EventTarget();
  const tabIdentity = {};
  // Requests whose address the stored keyfile no longer holds.
  const missing = new Set();
  if (!browserViews.has(rawStorage)) browserViews.set(rawStorage, new Set());
  const tabView = { window: tabWindow, sync: null, welcome: null, token: null };
  let current, sdkHistory = sdkTransfers ?? transfers, uiHistory = transfers, suppliedOffers = offered;
  let failWrite = false, writesBlocked = false, failWriteCountdown = null, failWelcomeWrite = false, failRemovalWrite = false, refuseReads = null, replaceDuringActionRequest = false, beforeUpdate = null, heldWrite = null, queue = Promise.resolve(), bindingVersion = 0;
  let readyOpening;
  const opening = deferActivation ? new Promise(resolve => { readyOpening = resolve; }) : Promise.resolve();
  const durableStorage = {
    getItem(key) {
      if (refuseReads === "registry" && key.includes("registry:")) throw new Error("Could not read the wallet registry");
      if (refuseReads === "requests" && key.endsWith('"glass_requests"]')) throw new Error("Could not read request history");
      if (refuseReads === "welcome" && key.endsWith('"glass_faucet_welcome"]')) throw new Error("Could not read the welcome marker");
      return rawStorage.getItem(key);
    },
    removeItem: key => rawStorage.removeItem(key),
    setItem(key, value) {
      if (failWelcomeWrite && key.endsWith('"glass_faucet_welcome"]')) throw new Error("Could not save the welcome marker");
      if (failRemovalWrite && key.endsWith('"glass_requests"]') && !JSON.parse(value).some(entry => entry.faucet)) {
        throw new Error("Could not save settled requests");
      }
      rawStorage.setItem(key, value);
    },
  };
  const metadata = createWalletMetadata({ storage: durableStorage, scope: network, transact: (change) => {
    const apply = async () => {
      if (heldWrite) { const wait = heldWrite; heldWrite = null; await wait; }
      if (beforeUpdate) { const action = beforeUpdate; beforeUpdate = null; action(storage); }
      if (writesBlocked || failWrite || (failWriteCountdown !== null && --failWriteCountdown === 0)) {
        failWrite = false; failWriteCountdown = null;
        throw new Error("Could not save the faucet ask. Free browser storage and retry.");
      }
      return change();
    };
    const result = queue.then(apply, apply);
    queue = result.catch(() => {});
    return result;
  } });
  if (!deferActivation) metadata.activate(owner);
  const physicalKey = (key) => "glass_wallet_metadata:v1:" + JSON.stringify([network, metadata.identity ?? owner, key]);
  const owned = key => key === "glass_requests" || key === "glass_faucet_welcome";
  const storage = {
    getItem: (key) => owned(key) ? metadata.getItem(key) : rawStorage.getItem(key),
    // This facade is only for explicit external mutations in the fixtures;
    // production writes below always use the bound transaction adapter.
    setItem: (key, value) => rawStorage.setItem(owned(key) ? physicalKey(key) : key, value),
    removeItem: (key) => rawStorage.removeItem(owned(key) ? physicalKey(key) : key),
  };
  const initialToken = deferActivation ? JSON.stringify([network, owner, 1]) : metadata.bind().token;
  if (rawStorage.getItem(physicalKey("glass_requests")) === null) {
    const scopedRows = rows.map(row => row.scope ? row : { ...row, scope: initialToken });
    storage.setItem("glass_requests", JSON.stringify(scopedRows));
    const marker = attempts.readFaucetAttempt(tabSession);
    // A fixture's marker belongs to this wallet when its row is here, or
    // when the faucet page returns its sign-in (`returned`).
    if (marker && !marker.scope && (returned || rows.some(row => row.attempt === marker.attempt))) {
      tabSession.setItem(attempts.FAUCET_ATTEMPT_KEY, JSON.stringify({ ...marker, scope: initialToken }));
    }
  }
  if (welcomed && rawStorage.getItem(physicalKey("glass_faucet_welcome")) === null) {
    storage.setItem("glass_faucet_welcome", JSON.stringify({ address, created: welcomed }));
  }
  // `returned`: a sign-in's callback (its search) that the faucet page
  // brings back once this tab has loaded. Until then the faucet tab record
  // holds the sign-in, so this tab's startup leaves its marker to it.
  const marker = returned ? attempts.readFaucetAttempt(tabSession) : null;
  if (marker) tabSession.setItem(faucetTab.TAB_KEY, JSON.stringify({ scope: initialToken, session: "faucet-session",
    login: { id: "faucet-login", attempt: marker.attempt, scope: marker.scope }, returned: null }));
  failWrite = failInitialWrite;
  // Timers run when a test says time has passed (`elapse`), not by the
  // clock: the hook's only one is the wait before a stalled ask is retried.
  const timers = new Map();
  let timerId = 0;
  // The view of the wallet the tab shows (wallet-view.js), which the hook
  // passes to the wallet's calls of its own: the module the hook is given
  // takes it and passes the rest on, as client-wallet.js's bound calls do.
  const viewNow = () => makeView(metadata.identity ?? "no-wallet", "copy-1", metadata.generation);
  const boundModule = (module) => ({
    ...module,
    createRequest: (view, ...args) => { requireView(view); return module.createRequest(...args); },
    faucetTokens: Object.fromEntries(Object.entries(module.faucetTokens).map(([name, call]) => [name, (view, ...args) => { requireView(view); return call(...args); }])),
  });
  const vmContext = {
    module: { exports: {} }, window: tabWindow, sessionStorage: tabSession, localStorage: tokenStorage,
    setTimeout: (run, delay) => { timers.set(++timerId, { run, delay }); return timerId; },
    clearTimeout: (id) => { timers.delete(id); },
    navigator: { locks: locks?.forTab?.(tabIdentity) }, AbortController,
    performance: { getEntriesByType: () => [{ type: navigationType }] },
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom") return { flushSync };
      if (name.includes("client-wallet")) return boundModule({
        FAUCET: "/faucet", requireRequestHeld: async (request) => { if (missing.has(request)) throw Object.assign(new Error("The saved wallet no longer holds this request's receiving address"), { code: "RequestAddressMissing" }); }, faucetRequest: async ({ provider = null, reuse = null } = {}) => {
          if (!provider) return request;
          const key = `fixture_claim:${metadata.bind().token}:${provider}`;
          let cached = rawStorage.getItem(key) ?? reuse;
          const receivingAddress = cached?.replace(request, address);
          if (!cached || sdkHistory.some(transfer => transfer.direction === "INCOMING" && transfer.counterparty === receivingAddress)) {
            cached = `${request}-claim-${++nextSignInRequest}`;
          }
          rawStorage.setItem(key, cached);
          return cached;
        },
        parseRequest: async value => ({ address: value === request ? address : value.replace(request, address) }),
        createRequest: async () => `${request}-receive-${++nextSignInRequest}`,
        getHistory: async (limit) => { assert.equal(limit, Number.MAX_SAFE_INTEGER); return { transfers: sdkHistory }; },
        // The wallet's side of the claim tokens, as plain strings naming
        // what they were made for.
        faucetTokens: {
          owner: async () => owner,
          requests: async (issuer, provider, keys) => `ask:${provider}:${keys.length}`,
          finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
        },
        ...wallet,
        subscribeEvents(listener) { walletListeners.add(listener); return () => walletListeners.delete(listener); },
      });
      if (name.includes("captcha")) {
        const send = async (to) => { submitted.push(to); return submit(to); };
        return { CAPTCHA: "/create", retryWelcome: send, welcome: send,
          solve() { throw new Error("Inspection fixtures must not start a real captcha worker"); } };
      }
      if (name === "./faucet.jsx") return faucetPage;
      if (name === "./faucet-asks.js") return helpers;
      if (name === "./faucet-attempts.js") return attempts;
      if (name === "./faucet-providers.js") return faucetProviders;
      if (name === "./faucet-tab.js") return faucetTab;
      if (name === "./request-history.js") return { keepRequestHistory };
      if (name.includes("get-coins")) return { inspectFaucetPayment: async (request, _url, solve) => {
        assert.equal(typeof solve, "function", "the hook must supply its existing captcha worker solver");
        inspected.push(request); return inspect(request);
      }, readFaucetStatus: async (request, _url, solve) => {
        assert.equal(typeof solve, "function", "the hook must supply its existing captcha worker solver");
        checked.push(request); return status(request);
      }, createTokenStore, windowOf, createFaucetActions: (options) => createFaucetActions({
        ...options,
        request: async () => {
          const result = await options.request();
          if (replaceDuringActionRequest) {
            replaceDuringActionRequest = false;
            metadata.activate("wallet-b"); bindingVersion++;
            flushSync(() => root.render(React.createElement(App, { history: [] })));
          }
          return result;
        },
      }) };
      throw new Error(`Unexpected hook dependency ${name}`);
    },
  };
  vm.runInNewContext(code, vmContext);
  const { useFaucetAsks } = vmContext.module.exports;
  let boundContext;
  function App({ history }) {
    const [requests, setRequests] = React.useState(() => storedRows(storage));
    const [welcome, setWelcome] = React.useState(() => JSON.parse(storage.getItem("glass_faucet_welcome") ?? "null"));
    React.useEffect(() => {
      tabView.sync = () => { if (tabView.held) return; try { setRequests(storedRows(storage)); setWelcome(JSON.parse(storage.getItem("glass_faucet_welcome") ?? "null")); } catch {} };
      tabView.welcome = setWelcome;
      browserViews.get(rawStorage).add(tabView);
      return () => browserViews.get(rawStorage).delete(tabView);
    }, []);
    boundContext = React.useMemo(() => createFaucetHistory({
      storage: metadata.bind(),
      changed: (next) => {
        setRequests(previous => JSON.stringify(previous) === JSON.stringify(next) ? previous : next);
        for (const view of browserViews.get(rawStorage)) if (view !== tabView) view.sync?.();
      },
      welcomeChanged: (next) => {
        welcomeUpdates.push(next);
        setWelcome(next);
        for (const view of browserViews.get(rawStorage)) if (view !== tabView) view.welcome?.(next);
      },
    }), [bindingVersion]);
    React.useEffect(() => { setRequests(storedRows(storage)); setWelcome(JSON.parse(storage.getItem("glass_faucet_welcome") ?? "null")); }, [bindingVersion]);
    const hook = useFaucetAsks({ offers: suppliedOffers, requests, welcome, transfers: history, view: viewNow(),
      context: boundContext, openContext: async () => { await opening; return boundContext; } });
    current = { ...hook, requests, welcome };
    return React.createElement("pre", null, JSON.stringify({ requests, welcome, busy: hook.busy }));
  }
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  const render = async (history) => act(async () => { uiHistory = history; root.render(React.createElement(App, { history })); await tick(); });
  await render(transfers);
  // The faucet page's bridge hands a sign-in's result to `onReturn` with
  // the binding it was opened with, and clears its pending login once saved.
  const returnTo = (search, binding = attempts.readFaucetAttempt(tabSession)) => {
    const result = { error: null };
    result.done = current.onReturn({ search, attempt: binding?.attempt, scope: binding?.scope }).then(() => {
      if (tabSession.getItem(faucetTab.TAB_KEY)) tabSession.setItem(faucetTab.TAB_KEY, JSON.stringify({ ...JSON.parse(tabSession.getItem(faucetTab.TAB_KEY)), login: null }));
    }, (error) => { result.error = error; });
    return result;
  };
  const initialReturn = returned ? returnTo(returned, marker) : null;
  if (initialReturn && !deferActivation) await act(async () => { await initialReturn.done; await tick(); });
  const close = async () => {
    if (!activeClosers.delete(close)) return;
    await act(async () => { root.unmount(); locks?.close?.(tabIdentity); await tick(); });
    host.remove();
    globalThis.fetch = priorFetch;
  };
  activeClosers.add(close);
  return {
    // Why the initial `returned` result was not taken, or null.
    returnError: () => initialReturn?.error ?? null,
    async returnTo(search, binding) {
      const result = returnTo(search, binding);
      await act(async () => { await result.done; await tick(); });
      return result.error;
    },
    state: () => current, submitted, navigations, welcomeUpdates, inspected, checked, storage, rawStorage, tabSession, metadata,
    api, tokenStorage, missingRequests: missing,
    async settle() { await act(async () => { await tick(); await tick(); await tick(); }); },
    context: () => boundContext,
    // Asks come from the faucet page's bridge, which hands every ask its
    // `navigate`: a sign-in opens in that page's tab, never this one.
    async ask(options) { await act(async () => { await current.onAsk({ navigate, ...options }); await tick(); }); },
    async beginAsk(options) {
      let pending;
      await act(async () => { pending = current.onAsk({ navigate, ...options }); await tick(); });
      return { async finish() { await act(async () => { await pending; await tick(); }); } };
    },
    async history(history, fullHistory = history) { sdkHistory = fullHistory; await render(history); },
    async walletHistory(history, event = { type: "transfer_claimed" }) {
      sdkHistory = history;
      await act(async () => { for (const listener of [...walletListeners]) listener(event); await tick(); });
    },
    emitWalletEvent(event) { for (const listener of [...walletListeners]) listener(event); },
    // Let `ms` pass: run the timers due by then.
    async elapse(ms) {
      await act(async () => {
        for (const [id, timer] of [...timers]) {
          if (timer.delay > ms) continue;
          timers.delete(id);
          await timer.run();
        }
        await tick(); await tick();
      });
    },
    waiting: () => [...timers.values()].map((timer) => timer.delay),
    // Stop this tab from seeing what other tabs store, as a delayed storage event would.
    holdSync() { tabView.held = true; },
    async offers(next) { suppliedOffers = next; await render(uiHistory); },
    failNextWrite() { failWrite = true; },
    failWrites(value = true) { writesBlocked = value; },
    failNthWrite(n) { failWriteCountdown = n; },
    refuseReads(value) { refuseReads = value; },
    replaceBeforeActionRequestReturns() { replaceDuringActionRequest = true; },
    async activate() {
      metadata.activate(owner); bindingVersion++;
      await render(uiHistory);
      await act(async () => { readyOpening?.(); await tick(); });
    },
    failWelcomeWrites(value = true) { failWelcomeWrite = value; },
    failRemovalWrites(value = true) { failRemovalWrite = value; },
    holdNextWrite() { let release; heldWrite = new Promise(resolve => { release = resolve; }); return release; },
    replaceBeforeUpdate(next) { beforeUpdate = target => target.setItem("glass_requests", JSON.stringify(next)); },
    async replaceWallet(next = "wallet-b") { metadata.activate(next); bindingVersion++; await render([]); },
    async sameWalletNewGeneration() { const active = metadata.identity; metadata.activate("temporary-wallet"); metadata.activate(active); bindingVersion++; await render([]); },
    async pageshow(persisted) {
      await act(async () => {
        tabWindow.dispatchEvent(new dom.window.PageTransitionEvent("pageshow", { persisted }));
        await tick();
      });
    },
    async reconnect(type = "online") { await act(async () => { tabWindow.dispatchEvent(new dom.window.Event(type)); await tick(); }); },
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
    assert.equal(app.welcomeUpdates.length, 0);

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
    assert.equal(app.welcomeUpdates.length, 0);
    await app.history(preconfirmed());
    assert.equal(app.state().ask.state, "recovering", "an announcement is insufficient for proof recovery");
    await app.history(received());
    assert.equal(app.state().ask, null);
  } finally { await app.close(); }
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
    assert.equal(app.welcomeUpdates.length, 0);
    finish(receipt("redelivering", ["welcome-coin"]));
    await pending.finish();
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.welcomeUpdates.length, 0);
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
    assert.equal(app.welcomeUpdates.length, 0);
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
  const getItem = tabSession.getItem;
  let markerReads = 0;
  tabSession.getItem = (key) => {
    if (key === attempts.FAUCET_ATTEMPT_KEY) markerReads++;
    return getItem(key);
  };

  const returned = await harness({ tabSession, navigationType: "reload" });
  try {
    assert.equal(returned.state().ask.state, "failed");
    assert.match(returned.state().ask.note, /Sign-in did not finish/);
    assert.ok(markerReads > 0, "return processing reads the saved attempt");
    markerReads = 0;
    await returned.offers({ ...offers, amounts: { ...offers.amounts } });
    await returned.history([]);
    assert.equal(markerReads, 0, "ordinary rerenders must not reread the initial sign-in marker");
    await returned.ask({ provider: "x" });
    assert.equal(returned.navigations.length, 1);
    assert.match(returned.navigations[0], /login\/x/);
  } finally { await returned.close(); }
});

test("Back through the browser page cache restores an abandoned sign-in without replaying a callback", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request, created: "2026-01-01T00:00:00.000Z", amount: 100, before: [] });
  const app = await harness({ rows: [row], tabSession, returned: "?faucet=denied" });
  try {
    assert.equal(app.state().ask.note, "Sign-in cancelled", "the returned callback is saved on its ask");
    await app.ask({ provider: "x" });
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
  const app = await harness({ rows: [row], tabSession, returned: "?faucet=issued&provider=github" });
  try {
    await app.settle();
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
    const claimAddress = app.state().ask.address;
    await app.pageshow(true);
    assert.equal(app.state().ask.state, "failed");
    await app.history(received());
    assert.equal(app.state().ask.state, "failed", "the welcome's changing Activity ID cannot answer the new claim");
    assert.equal(app.welcomeUpdates.length, 0);
    await app.history([...atAddress(received("claim-coin", 8), claimAddress), ...received()]);
    assert.equal(app.state().ask, null);
    assert.equal(app.state().welcomed, null, "a sign-in payment is not a welcome");
  } finally { await app.close(); }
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

test("a callback whose ask is gone remains visible as a notice", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const old = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request,
    created: "2026-01-01T00:00:00.000Z", amount: 100, before: [] });
  // Another tab's newer ask for the same receiver replaced this tab's row.
  const newer = { ...old, attempt: "newer-tab-attempt", created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [newer], tabSession, returned: "?faucet=expired" });
  try {
    assert.equal(app.returnError(), null);
    assert.equal(app.state().ask.attempt, newer.attempt);
    assert.equal(app.state().ask.state, "asked", "the newer ask is not given the older callback's result");
    assert.equal(app.state().notice.description, "The sign-in expired");
  } finally { await app.close(); }
});

test("the SDK baseline excludes old payments not yet loaded in Activity", async () => {
  dom.window.localStorage.clear();
  // Older saved baselines used either the announcement alias or numeric
  // transfer ID before Activity exposed the stable coin identity separately.
  for (const before of [[`incoming-${coinId("welcome-coin")}`], ["7"]]) {
    assert.equal(helpers.faucetAskPayment({ address, before }, received()), null);
  }
  const app = await harness({ transfers: [], sdkTransfers: received() });
  try {
    await app.ask();
    await app.history(received());
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.welcomeUpdates.length, 0);
    await app.history([...received("new-welcome", 8), ...received()]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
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
    const newer = { ...app.state().ask, attempt: "newer-attempt", provider: "github", before: helpers.faucetPaymentIds(preconfirmed(), address) };
    app.replaceBeforeUpdate([newer]);
    await app.history(preconfirmed());
    assert.equal(storedRows(app.storage)[0].attempt, "newer-attempt");
    assert.equal(app.welcomeUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("a failed settlement write cannot stamp welcomed", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask();
    app.failWrites();
    await app.history(preconfirmed());
    assert.equal(storedRows(app.storage).length, 1);
    assert.equal(app.welcomeUpdates.length, 0);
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
  await second.ask({ provider: "x" });
  const newer = storedRows(second.storage)[0];
  const returned = await harness({ tabSession: oldSession, returned: "?faucet=denied" });
  try {
    assert.equal(returned.state().ask.attempt, newer.attempt);
    assert.equal(returned.state().ask.state, "asked");
    assert.equal(returned.state().notice, null, "the older outcome belongs to its retained row");
    assert.equal(storedRows(returned.storage).find(entry => entry.attempt === first.state().ask.attempt).note, "Sign-in cancelled");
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
      await returned.ask({ provider: "x" });
      assert.equal(returned.navigations.length, 1);
      assert.match(returned.navigations[0], /login\/x/);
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
    assert.equal(app.welcomeUpdates.length, 1);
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
    assert.equal(app.welcomeUpdates.length, 0);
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
      assert.equal(app.welcomeUpdates.length, 0);
      assert.equal(app.submitted.length, 1);
      assert.equal(storedRows(app.storage).some((row) => row.faucet), false);
    } finally { await app.close(); }
  }
});

test("a persisted accepted recovery is acknowledged once without hiding an unsaved callback", async () => {
  dom.window.localStorage.clear();
  const row = {
    faucet: true, provider: null, state: "recovering", recovery: true, payment_coins: null,
    request, address, attempt: "legacy-recovery", before: [], created: "2026-01-01T00:00:00.000Z",
  };
  for (const blockAmount of [false, true]) {
    dom.window.localStorage.clear();
    let removalBlocked = true;
    let requestWrites = 0;
    const recoveryStorage = {
      getItem: key => dom.window.localStorage.getItem(key),
      removeItem: key => dom.window.localStorage.removeItem(key),
      setItem(key, value) {
        if (key.endsWith('"glass_requests"]') && ++requestWrites > 1 && removalBlocked
          && (blockAmount || !JSON.parse(value).some(entry => entry.attempt === row.attempt))) {
          throw new Error("Browser storage quota exhausted");
        }
        dom.window.localStorage.setItem(key, value);
      },
    };
    const first = await harness({ rows: [row], transfers: received("daily-claim"), storage: recoveryStorage });
    try {
      assert.equal(first.state().notice?.error, true);
      assert.equal(first.state().notice.title, blockAmount ? "Could not save Faucet amount" : "Could not save Faucet result");
      assert.equal(first.state().ask.attempt, row.attempt);
      removalBlocked = false;
      await first.reconnect("focus");
      assert.equal(first.state().ask, null);
      assert.equal(first.state().notice.title, "Proof redelivery requested");
      assert.notEqual(first.state().notice.error, true, "saving the acknowledgement clears its own earlier error");
      assert.equal(first.submitted.length, 0);
      assert.equal(first.welcomeUpdates.length, 0);
      assert.equal(first.state().welcomed, null);
    } finally { await first.close(); }
    const reloaded = await harness();
    try {
      assert.equal(reloaded.state().ask, null);
      assert.equal(reloaded.state().notice, null, "the removed acknowledgement is not replayed on every reload");
      assert.equal(reloaded.submitted.length, 0);
    } finally { await reloaded.close(); }
  }

  const started = await harness();
  await started.ask({ provider: "github" });
  const claim = started.state().ask, tabSession = started.tabSession;
  await started.close();
  started.storage.setItem("glass_requests", JSON.stringify([claim, row]));
  let blocked = true;
  const storage = {
    getItem: key => dom.window.localStorage.getItem(key),
    removeItem: key => dom.window.localStorage.removeItem(key),
    setItem(key, value) {
      if (blocked && key.endsWith('"glass_requests"]')) throw new Error("Browser storage quota exhausted");
      dom.window.localStorage.setItem(key, value);
    },
  };
  const returned = await harness({ storage, tabSession, returned: "?faucet=issued&provider=github" });
  try {
    assert.match(returned.returnError()?.message ?? "", /quota/, "the faucet page is told the result was not saved");
    // Restored from the back-forward cache, the tab tries the unsaved result again.
    await returned.pageshow(true);
    const saveError = returned.state().notice;
    assert.equal(saveError?.error, true);
    assert.match(saveError.description, /Could not save the faucet result/);
    blocked = false;
    await returned.reconnect("focus");
    assert.deepEqual(storedRows(returned.storage).map(entry => entry.attempt), [claim.attempt], "the old recovery is acknowledged after storage recovers");
    assert.deepEqual(returned.state().notice, saveError, "an informational acknowledgement cannot hide the unsaved callback error");
    assert.equal(returned.state().ask.state, "asked");
    assert.equal(attempts.readFaucetAttempt(tabSession).attempt, claim.attempt);
    assert.deepEqual(returned.submitted, []);
  } finally { blocked = false; await returned.close(); }
  // The faucet page sends the result again to the reloaded wallet tab.
  const recovered = await harness({ storage, tabSession, returned: "?faucet=issued&provider=github", navigationType: "reload" });
  try {
    await recovered.settle();
    assert.equal(recovered.returnError(), null);
    assert.equal(recovered.state().ask.attempt, claim.attempt);
    assert.equal(recovered.state().ask.state, "queued");
    assert.equal(recovered.state().notice, null);
    assert.deepEqual(recovered.submitted, []);
  } finally { await recovered.close(); }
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
    assert.equal(app.welcomeUpdates.length, 0);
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
      assert.equal(app.welcomeUpdates.length, 0);
    } finally { await app.close(); }
  }
});

test("an unanswered welcome recovery is paid only by a received payment of the welcome amount", () => {
  const welcomeIds = helpers.faucetPaymentIds(received(), address);
  const unanswered = { faucet: true, provider: null, recovery: true, payment_coins: null, address, amount: 5 };
  for (const state of ["asked", "interrupted"]) {
    for (const before of [[], welcomeIds]) {
      const ask = { ...unanswered, state, before };
      assert.equal(helpers.faucetAskUnanswered(ask), true);
      assert.equal(helpers.faucetAskPayment(ask, received())?.coin, coinId("welcome-coin"),
        "a recovery asks about a welcome already paid, so one held from before the ask answers it");
      assert.equal(helpers.faucetAskPayment(ask, preconfirmed()), null, "a preconfirmation is not the proof");
      assert.equal(helpers.faucetAskPayment(ask, received("daily-claim")), null, "a daily claim is not the welcome");
      assert.equal(helpers.faucetAskPayment(ask, atAddress(received(), "other-address")), null);
      assert.equal(helpers.faucetAskPayment({ ...ask, amount: null }, received()), null, "without its amount it waits for Retry");
      assert.equal(helpers.faucetAskPayment({ ...ask, ambiguous: true }, received()), null);
    }
  }
  // An answered recovery names its coins: only those settle it.
  for (const state of ["recovering", "asked", "interrupted"]) {
    const named = { ...unanswered, state, before: [], payment_coins: [coinId("missing-welcome")] };
    assert.equal(helpers.faucetAskUnanswered(named), false);
    assert.equal(helpers.faucetAskPayment(named, received()), null, "a welcome-sized coin it did not name cannot answer it");
    assert.equal(helpers.faucetAskPayment(named, received("missing-welcome", 8))?.coin, coinId("missing-welcome"));
  }
  // A failed ask, or one not about a held welcome, keeps its own rules.
  assert.equal(helpers.faucetAskUnanswered({ ...unanswered, state: "failed" }), false);
  const fresh = { faucet: true, provider: null, recovery: false, address, amount: 5, state: "interrupted", before: welcomeIds };
  assert.equal(helpers.faucetAskUnanswered(fresh), false);
  assert.equal(helpers.faucetAskPayment(fresh, received()), null, "an older payment cannot answer a new welcome ask");
  // A new admission clears the coins a repeat ask kept.
  assert.equal(helpers.faucetAdmissionPatch({ ...unanswered, payment_coins: [coinId("welcome-coin")] }, "new").payment_coins, null);
});

test("a repeat welcome ask keeps the coins the faucet named, so its lost answer still settles", async () => {
  dom.window.localStorage.clear();
  let calls = 0;
  const first = await harness({ submit: () => (++calls === 1 ? receipt("redelivering", ["welcome-coin"]) : new Promise(() => {})) });
  await first.ask();
  assert.equal(first.state().ask.state, "recovering");
  // Asked again, and the page goes away before the faucet answers.
  await first.beginAsk();
  const pending = storedRows(first.storage).find((entry) => entry.faucet);
  assert.equal(pending.state, "asked");
  assert.deepEqual(pending.payment_coins, [coinId("welcome-coin")]);
  const tabSession = first.tabSession;
  await first.close();
  const reloaded = await harness({ tabSession, navigationType: "reload", transfers: [] });
  try {
    assert.equal(reloaded.state().ask.state, "interrupted");
    assert.deepEqual([...reloaded.state().ask.payment_coins], [coinId("welcome-coin")]);
    await reloaded.history(received("other-welcome", 8));
    assert.equal(reloaded.state().ask.state, "interrupted", "only the named coin settles it");
    await reloaded.history(received());
    assert.equal(reloaded.state().ask, null);
    assert.equal(Boolean(reloaded.state().welcomed), true);
    assert.equal(reloaded.submitted.length, 0);
  } finally { await reloaded.close(); }
});

test("a stored welcome recovery whose answer was lost settles once the welcome is received", async () => {
  const shapes = [
    // Asked again by itself, then asked once more and cut short before any
    // payment showed.
    { welcomed: null, before: [], auto: true },
    // Asked again after a paid welcome, with that welcome in its baseline.
    { welcomed: "2026-01-01T00:00:00.000Z", before: ["0", ...helpers.faucetPaymentIds(received(), address)] },
  ];
  for (const { welcomed, before, auto } of shapes) {
    for (const state of ["interrupted", "asked"]) {
      dom.window.localStorage.clear();
      // Saved before its amount was filled in: the welcome offer supplies it.
      const row = { faucet: true, provider: null, state, recovery: true, payment_coins: null, request, address,
        attempt: `lost-${state}`, before, created: "2026-01-01T00:00:00.000Z", ...(auto ? { auto } : {}) };
      const app = await harness({ rows: [row], welcomed, transfers: preconfirmed() });
      try {
        assert.equal(app.state().ask.state, state, "a preconfirmation does not settle it");
        await app.history(received("daily-claim", 8));
        assert.equal(app.state().ask.state, state, "a daily claim at this address does not settle it");
        await app.history([...received(), ...received("daily-claim", 8)]);
        assert.equal(app.state().ask, null, "the received welcome settles the row");
        assert.equal(Boolean(app.state().welcomed), true);
        if (welcomed) assert.equal(app.state().welcomed, welcomed, "an existing welcome time is kept");
        assert.equal(app.submitted.length, 0);
        assert.equal(app.state().notice?.title === "Proof redelivery requested", false);
      } finally { await app.close(); }
    }
  }
});

test("a welcome recovery under submission is not settled from history until it is answered", async () => {
  dom.window.localStorage.clear();
  let finish;
  const app = await harness({ welcomed: "2026-01-01T00:00:00.000Z", transfers: received(),
    submit: () => new Promise((resolve) => { finish = resolve; }) });
  try {
    const pending = await app.beginAsk();
    assert.equal(app.state().busy, true);
    assert.equal(app.state().ask.recovery, true);
    await app.history(received());
    assert.equal(app.state().ask?.state, "asked", "the submission under way answers its own ask");
    finish(receipt("redelivering", ["welcome-coin"]));
    await pending.finish();
    assert.equal(app.state().ask, null);
  } finally { await app.close(); }
});

test("an answered recovery and a fresh ask keep their rules against a held welcome-sized payment", async () => {
  const rows = [
    { faucet: true, provider: null, state: "recovering", recovery: true, payment_coins: [coinId("missing-welcome")],
      request, address, attempt: "named-recovery", before: [], amount: 5, created: "2026-01-01T00:00:00.000Z" },
    { faucet: true, provider: null, state: "interrupted", recovery: false, payment_coins: null,
      request, address, attempt: "fresh-interrupted", before: helpers.faucetPaymentIds(received(), address), amount: 5,
      created: "2026-01-01T00:00:00.000Z" },
  ];
  for (const row of rows) {
    dom.window.localStorage.clear();
    const app = await harness({ rows: [row], transfers: received() });
    try {
      await app.settle();
      assert.equal(app.state().ask?.attempt, row.attempt);
      assert.equal(app.state().ask.state, row.state);
      assert.equal(app.welcomeUpdates.length, 0);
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
      assert.equal(app.welcomeUpdates.length, 0);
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
    assert.equal(app.welcomeUpdates.length, 0);
    assert.equal(app.state().welcomed, null);
    assert.equal(storedRows(app.storage).some((row) => row.faucet), false);
  } finally { await app.close(); }
});


test("welcome submission waits for its scoped request transaction to commit", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  const release = app.holdNextWrite();
  const pending = await app.beginAsk();
  try {
    assert.equal(app.submitted.length, 0, "HTTP must wait for durable Activity history");
    assert.equal(storedRows(app.storage).length, 0);
    assert.equal(app.state().busy, true);
    release();
    await pending.finish();
    assert.equal(app.submitted.length, 1);
    assert.equal(storedRows(app.storage)[0].state, "queued");
  } finally { release(); await app.close(); }
});

test("OAuth navigation waits for its scoped request transaction to commit", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  const release = app.holdNextWrite();
  const pending = await app.beginAsk({ provider: "github" });
  try {
    assert.equal(app.navigations.length, 0, "saving cannot be replaced by a synchronous React flush");
    assert.equal(storedRows(app.storage).length, 0);
    release();
    await pending.finish();
    assert.equal(app.navigations.length, 1);
    assert.equal(storedRows(app.storage)[0].provider, "github");
  } finally { release(); await app.close(); }
});

test("the shared submission lock remains held while its admission is saving", async () => {
  dom.window.localStorage.clear();
  let answer;
  const first = await harness({ submit: () => new Promise(resolve => { answer = resolve; }) });
  const pending = await first.beginAsk();
  const release = first.holdNextWrite();
  await act(async () => { answer("new"); await tick(); });
  const second = await harness();
  try {
    assert.equal(first.state().busy, true);
    assert.equal(second.state().busy, true, "another tab cannot retry before the admission write finishes");
    assert.equal(storedRows(first.storage)[0].state, "asked");
    release();
    await pending.finish();
    assert.equal(second.state().busy, false);
    assert.equal(storedRows(first.storage)[0].state, "queued");
  } finally { release(); await second.close(); await first.close(); }
});

for (const replace of ["replaceWallet", "sameWalletNewGeneration"]) {
  test(`an old welcome response cannot mutate the ${replace === "replaceWallet" ? "replacement wallet" : "same identity's new generation"}`, async () => {
    dom.window.localStorage.clear();
    let answer;
    const app = await harness({ submit: () => new Promise(resolve => { answer = resolve; }) });
    const pending = await app.beginAsk();
    const previousToken = app.context().token;
    await app[replace]();
    try {
      assert.notEqual(app.context().token, previousToken);
      answer(receipt("redelivering", ["welcome-coin"]));
      await pending.finish();
      assert.equal(storedRows(app.storage).length, 0);
      assert.equal(app.welcomeUpdates.length, 0);
      assert.equal(app.state().welcomed, null);
      assert.equal(app.state().notice, null, "an old callback cannot change the new wallet's notices");
      assert.equal(app.navigations.length, 0);
    } finally { await app.close(); }
  });
}

test("an OAuth marker from another wallet or network cannot restore its request", async () => {
  for (const scope of ["another-wallet", "another-network", "old-generation"]) {
    dom.window.localStorage.clear();
    const tabSession = session();
    attempts.rememberFaucetAttempt(tabSession, {
      faucet: true, provider: "github", state: "asked", address, request, amount: 100,
      created: "2026-01-01T00:00:00.000Z", before: [], scope,
    });
    const app = await harness({ tabSession, returned: "?faucet=issued&provider=github" });
    try {
      assert.match(app.returnError()?.message ?? "", /earlier wallet/);
      assert.equal(app.state().ask, null);
      assert.equal(storedRows(app.storage).length, 0);
      assert.equal(app.welcomeUpdates.length, 0);
      assert.equal(app.navigations.length, 0);
    } finally { await app.close(); }
  }
});


test("a failed welcome-marker write preserves the recovery ask and return record", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ sdkTransfers: received(), submit: async () => receipt("redelivering", ["welcome-coin"]) });
  app.failWelcomeWrites();
  try {
    await app.ask();
    assert.equal(storedRows(app.storage)[0].state, "recovering");
    assert.equal(app.state().welcomed, null);
    assert.equal(app.welcomeUpdates.length, 0);
    assert.ok(attempts.readFaucetAttempt(app.tabSession), "failed settlement must retain the owning attempt");
    assert.match(app.state().notice.description, /welcome marker/);
    assert.equal(app.state().notice.title, "Could not save Faucet payment");
    app.failWelcomeWrites(false);
    await app.history(received());
    assert.equal(storedRows(app.storage).length, 0);
    assert.ok(app.state().welcomed);
    assert.equal(app.state().notice, null, "the successful retry clears its own settlement error");
  } finally { await app.close(); }
});

test("a failed background settlement cannot hide an unsaved OAuth result", async () => {
  dom.window.localStorage.clear();
  const welcome = { faucet: true, state: "queued", address, request, attempt: "retained-welcome", before: [], created: "2026-01-02T00:00:00.000Z" };
  const started = await harness({ rows: [welcome] });
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  await started.close();

  let sdkHistory = [];
  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", failInitialWrite: true, wallet: { getHistory: async () => ({ transfers: sdkHistory }) } });
  try {
    assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
    // Restored from the back-forward cache, the tab's retry fails too.
    returned.failNextWrite();
    await returned.pageshow(true);
    const saveError = returned.state().notice;
    assert.match(saveError.description, /Could not save the faucet result/);
    returned.failWelcomeWrites();
    sdkHistory = received();
    await returned.walletHistory(sdkHistory);
    assert.equal(storedRows(returned.storage).some(entry => entry.attempt === welcome.attempt), true, "the welcome settlement did fail");
    assert.deepEqual(returned.state().notice, saveError, "the settlement failure cannot replace the unsaved callback");
    returned.failWelcomeWrites(false);
    await returned.walletHistory(sdkHistory);
    assert.equal(storedRows(returned.storage).some(entry => entry.attempt === welcome.attempt), false);
    assert.deepEqual(returned.state().notice, saveError, "a settled welcome cannot clear the unrelated save error");
  } finally { await returned.close(); }
});

test("a failed row removal preserves the durable welcome timestamp for settlement retry", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ sdkTransfers: received(), submit: async () => receipt("redelivering", ["welcome-coin"]) });
  app.failRemovalWrites();
  try {
    await app.ask();
    assert.equal(storedRows(app.storage)[0].state, "recovering");
    assert.ok(app.state().welcomed, "the timestamp was durable before the row removal failed");
    const firstTimestamp = app.state().welcomed;
    assert.ok(attempts.readFaucetAttempt(app.tabSession));
    assert.match(app.state().notice.description, /settled requests/);
    app.failRemovalWrites(false);
    await app.history(received());
    assert.equal(storedRows(app.storage).length, 0);
    assert.equal(app.state().welcomed, firstTimestamp);
    assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
  } finally { await app.close(); }
});


for (const part of ["requests", "registry"]) {
  test(`a refused ${part} read remains visible before a faucet submission`, async () => {
    dom.window.localStorage.clear();
    const app = await harness();
    try {
      app.refuseReads(part);
      await app.ask();
      assert.ok(app.state().notice?.error, "read failure must not be silently treated as wallet replacement");
      assert.equal(app.submitted.length, 0);
      assert.equal(app.navigations.length, 0);
    } finally { app.refuseReads(null); await app.close(); }
  });
}

test("an OAuth return waits for the initial wallet context to activate", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, {
    faucet: true, provider: "github", state: "asked", address, request,
    created: "2026-01-01T00:00:00.000Z", amount: 100, before: [],
  });
  const app = await harness({ deferActivation: true, rows: [row], tabSession, returned: "?faucet=issued&provider=github" });
  try {
    await app.settle();
    assert.equal(app.state().ask, null, "inactive metadata must not hydrate a previous wallet's request");
    assert.match(app.returnError()?.message ?? "", /earlier wallet/, "a result returned before the wallet opens is refused, to be sent again");
    assert.ok(attempts.readFaucetAttempt(tabSession), "the return marker must survive initial loading");
    await app.activate();
    assert.equal(app.state().ask.state, "asked", "the sign-in is still pending in the faucet tab");
    assert.equal(await app.returnTo("?faucet=issued&provider=github"), null);
    await app.settle();
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().ask.attempt, row.attempt);
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
  } finally { await app.close(); }
});

test("a wallet replacement during the action request prevents welcome HTTP submission", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    app.replaceBeforeActionRequestReturns();
    await app.ask();
    assert.equal(app.metadata.identity, "wallet-b");
    assert.equal(app.submitted.length, 0, "the final submit boundary must validate the captured wallet again");
    assert.equal(app.navigations.length, 0);
    assert.equal(storedRows(app.storage).length, 0);
    assert.equal(app.state().notice, null);
  } finally { await app.close(); }
});

test("an already handled OAuth outcome does not reappear after wallet replacement", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, {
    faucet: true, provider: "github", state: "asked", address, request,
    created: "2026-01-01T00:00:00.000Z", amount: 100, before: [],
  });
  const app = await harness({ rows: [row], tabSession, returned: "?faucet=denied" });
  try {
    assert.equal(app.state().ask.state, "failed");
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
    await app.replaceWallet();
    assert.equal(app.state().ask, null);
    assert.equal(app.state().notice, null, "the load's callback belongs only to its original wallet context");
  } finally { await app.close(); }
});

test("a request-history read refusal starting during the SDK baseline remains visible", async () => {
  dom.window.localStorage.clear();
  let app;
  app = await harness({ wallet: { getHistory: async () => {
    app.refuseReads("requests");
    return { transfers: [] };
  } } });
  try {
    await app.ask();
    assert.ok(app.state().notice?.error, "a read error after an SDK await must not disappear as a stale-wallet result");
    assert.match(app.state().notice.description, /Could not read request history/);
    assert.equal(app.submitted.length, 0);
    assert.equal(app.navigations.length, 0);
    assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
  } finally { app.refuseReads(null); await app.close(); }
});


for (const replace of ["replaceWallet", "sameWalletNewGeneration"]) {
  test(`welcome provenance is cleared for the ${replace === "replaceWallet" ? "replacement wallet" : "same identity's new generation"}`, async () => {
    dom.window.localStorage.clear();
    const app = await harness({ welcomed: "2026-11-15T00:00:00.000Z" });
    assert.ok(app.state().welcomed);
    await app[replace]();
    assert.equal(app.state().welcomed, null);
    assert.equal(app.storage.getItem("glass_faucet_welcome"), null, "cleanup includes the scoped welcome marker");
    assert.equal(app.context().welcome(address), null);
  });
}

test("welcome provenance is not shared with another pinned network", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ welcomed: "2026-11-15T00:00:00.000Z" });
  const original = app.state().welcomed;
  const elsewhere = await harness({ network: ["other-chain", "publisher", "validator", "sequencer"] });
  assert.equal(elsewhere.state().welcomed, null);
  assert.equal(elsewhere.context().welcome(address), null);
  assert.equal(elsewhere.storage.getItem("glass_faucet_welcome"), null);
  assert.equal(app.context().welcome(address), original, "the original network keeps its own provenance");
});

test("a refused welcome-marker read stops submission with a visible error", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  app.refuseReads("welcome");
  try {
    await app.ask();
    assert.equal(app.submitted.length, 0);
    assert.equal(storedRows(app.storage).length, 0);
    assert.equal(app.state().welcomed, null);
    assert.match(app.state().notice.description, /read the welcome marker/);
  } finally { app.refuseReads(null); }
});

test("a refused welcome-marker read retains a paid ask for settlement retry", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ submit: async () => receipt("new") });
  await app.ask();
  app.refuseReads("welcome");
  try {
    await app.history(preconfirmed());
    assert.equal(storedRows(app.storage)[0].state, "queued");
    assert.equal(app.state().welcomed, null);
    assert.equal(app.welcomeUpdates.length, 0);
    assert.match(app.state().notice.description, /read the welcome marker/);
  } finally { app.refuseReads(null); }
  await app.history(preconfirmed());
  assert.equal(storedRows(app.storage).length, 0);
  assert.ok(app.state().welcomed);
});

for (const lookup of ["faucetRequest", "parseRequest"]) {
  test(`a successful ask restores the active address after an initial ${lookup} failure`, async () => {
    dom.window.localStorage.clear();
    let unavailable = true;
    const app = await harness({ wallet: {
      [lookup]: async () => {
        if (unavailable) throw new Error("Could not read the faucet address");
        return lookup === "faucetRequest" ? request : { address };
      },
    } });
    try {
      assert.equal(app.state().address, null);
      assert.equal(app.state().welcomed, null);
      assert.match(app.state().notice.description, /Could not read the faucet address/);
      unavailable = false;
      await app.ask();
      assert.equal(app.state().address, address, "the successful preflight restores the contact without a reload");
      await app.history(preconfirmed());
      assert.equal(app.state().ask, null);
      assert.ok(app.context().welcome(address), "the retried welcome is durably recorded");
      assert.equal(app.state().welcomed, app.context().welcome(address), "Request now uses its received welcome state");
      assert.deepEqual(app.submitted, [request]);
    } finally { await app.close(); }
  });
}

test("a stale address lookup cannot replace the new wallet's active Faucet", async () => {
  dom.window.localStorage.clear();
  let unavailable = true, delayOldLookup = false, completeOldLookup;
  let app;
  const replacementAddress = "replacement-wallet-faucet-address";
  app = await harness({ wallet: {
    parseRequest: async () => {
      if (unavailable) throw new Error("Could not read the faucet address");
      if (delayOldLookup) {
        delayOldLookup = false;
        return new Promise(resolve => { completeOldLookup = resolve; });
      }
      return { address: app.metadata.identity === "wallet-b" ? replacementAddress : address };
    },
  } });
  try {
    unavailable = false;
    delayOldLookup = true;
    const pending = await app.beginAsk();
    assert.ok(completeOldLookup, "the old wallet's request is still being parsed");
    await app.replaceWallet();
    assert.equal(app.state().address, replacementAddress);
    completeOldLookup({ address });
    await pending.finish();
    assert.equal(app.state().address, replacementAddress, "a stale preflight cannot publish its old address");
    assert.equal(app.state().welcomed, null);
    assert.deepEqual(storedRows(app.storage), []);
    assert.equal(app.storage.getItem("glass_faucet_welcome"), null);
    assert.deepEqual(app.submitted, []);
    assert.deepEqual(app.navigations, []);
  } finally { completeOldLookup?.({ address }); await app.close(); }
});


for (const missingRow of [false, true]) {
  test(`a paid OAuth callback survives a failed save and is taken when sent again${missingRow ? " when its Activity row was removed" : ""}`, async () => {
    dom.window.localStorage.clear();
    const started = await harness();
    await started.ask({ provider: "github" });
    const tabSession = started.tabSession;
    const marker = attempts.readFaucetAttempt(tabSession);
    await started.close();
    if (missingRow) started.storage.setItem("glass_requests", "[]");

    const search = "?faucet=issued&provider=github";
    const failed = await harness({ tabSession, returned: search, failInitialWrite: true });
    assert.match(failed.returnError()?.message ?? "", /Could not save the faucet ask/, "the faucet page keeps the result to send again");
    assert.equal(failed.state().ask?.state ?? null, missingRow ? null : "asked");
    assert.equal(attempts.readFaucetAttempt(tabSession).attempt, marker.attempt);
    await failed.close();

    const returned = await harness({ tabSession, returned: search, navigationType: "reload" });
    await returned.settle();
    assert.equal(returned.returnError(), null);
    assert.equal(returned.state().ask.state, "queued", "a reported paid callback is not an unfinished sign-in");
    assert.equal(returned.state().ask.attempt, marker.attempt);
    assert.equal(storedRows(returned.storage)[0].state, "queued");
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
    assert.deepEqual(returned.submitted, []);
    assert.deepEqual(returned.navigations, []);
    await returned.close();

    const reloaded = await harness({ tabSession, navigationType: "reload" });
    assert.equal(reloaded.state().ask.state, "queued", "the consumed callback cannot turn a later reload into interruption");
    assert.equal(reloaded.state().notice, null);
    assert.deepEqual(reloaded.submitted, []);
  });
}


test("restarting after a failed callback save cannot replay the old paid outcome into the new attempt", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "old-shared-claim", before: [], created: "2026-01-01T00:00:00.000Z" };
  const queued = { faucet: true, state: "queued", ambiguous: true, address, request,
    attempt: "old-shared-welcome", before: [], created: "2026-01-02T00:00:00.000Z" };
  const started = await harness({ rows: [queued, legacy] });
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  const oldAttempt = started.state().ask.attempt;
  await started.close();

  let historyUnavailable = false, inspectionUnavailable = true, sdkHistory = [];
  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", failInitialWrite: true, wallet: { getHistory: async () => {
    if (historyUnavailable) throw new Error("Could not read wallet history");
    return { transfers: sdkHistory };
  } }, inspect: async () => {
    if (inspectionUnavailable) throw new Error("Status inspection unavailable");
    return [coinId("welcome-coin"), coinId("missing-proof")];
  } });
  assert.equal(returned.state().ask.attempt, oldAttempt);
  assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
  // Restored from the back-forward cache, the tab's retry fails too.
  returned.failNextWrite();
  await returned.pageshow(true);
  assert.match(returned.state().notice.description, /Could not save the faucet result/);
  const saveError = returned.state().notice;
  historyUnavailable = true;
  await returned.walletHistory([], { type: "balance_update" });
  assert.deepEqual(returned.state().notice, saveError, "a background read failure cannot hide the unsaved callback");
  historyUnavailable = false;
  await returned.walletHistory([], { type: "balance_update" });
  assert.deepEqual(returned.state().notice, saveError, "a healthy history read cannot clear an unrelated save error");
  sdkHistory = received();
  await returned.walletHistory(sdkHistory);
  assert.equal(returned.inspected.length, 1);
  assert.deepEqual(returned.state().notice, saveError, "a background inspection failure cannot hide the unsaved callback");
  inspectionUnavailable = false;
  await returned.reconnect();
  assert.equal(returned.inspected.length, 2);
  assert.equal(storedRows(returned.storage).find(entry => entry.attempt === queued.attempt).state, "recovering");
  assert.deepEqual(returned.state().notice, saveError, "a successful inspection cannot clear an unrelated save error");
  assert.equal(returned.state().ask.state, "asked");
  assert.equal(attempts.readFaucetAttempt(tabSession).attempt, oldAttempt);
  assert.deepEqual(returned.submitted, []);
  assert.deepEqual(returned.navigations, []);
  await returned.ask({ provider: "x" });
  const restarted = returned.state().ask;
  assert.notEqual(restarted.attempt, oldAttempt);
  assert.equal(restarted.state, "asked");
  assert.equal(restarted.provider, "x");
  assert.equal(storedRows(returned.storage).find(entry => entry.attempt === oldAttempt)?.state, "queued", "an explicit restart saves the older callback before its own sign-in");
  assert.equal(attempts.readFaucetAttempt(tabSession).attempt, restarted.attempt);
  await returned.close();

  const reloaded = await harness({ tabSession, navigationType: "reload" });
  assert.equal(reloaded.state().ask.attempt, restarted.attempt);
  assert.equal(reloaded.state().ask.state, "failed", "the unfinished new sign-in cannot inherit the older paid result");
  assert.match(reloaded.state().ask.note, /Sign-in did not finish/);
  assert.deepEqual(reloaded.submitted, []);
});


test("a superseded callback save failure cannot leak an error into the restarted sign-in", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  const oldAttempt = started.state().ask.attempt;
  await started.close();

  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", failInitialWrite: true });
  assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
  const release = returned.holdNextWrite();
  try {
    // Retry saving callback A, but keep that transaction waiting while the
    // user starts B. B must save A before recording its own replacement row.
    await returned.pageshow(true);
    returned.failNextWrite();
    const pending = await returned.beginAsk({ provider: "x" });
    const waiting = attempts.readFaucetAttempt(tabSession);
    assert.equal(waiting.attempt, oldAttempt, "the pending replacement keeps the original return record");
    assert.equal(returned.state().notice, null);
    assert.equal(returned.navigations.length, 0, "the new ask still waits for its durable write");
    release();
    await pending.finish();
    const restarted = attempts.readFaucetAttempt(tabSession);
    assert.notEqual(restarted.attempt, oldAttempt);
    assert.equal(restarted.provider, "x");
    assert.equal(returned.state().ask.attempt, restarted.attempt);
    assert.equal(returned.state().ask.state, "asked");
    assert.equal(returned.state().notice, null, "callback A's late save error belongs to the superseded attempt");
    assert.equal(attempts.readFaucetAttempt(tabSession).attempt, restarted.attempt);
    assert.equal(returned.navigations.length, 1);
    assert.match(returned.navigations[0], /login\/x/);
  } finally { release(); await returned.close(); }
});

test("a failed replacement save preserves the earlier paid callback for reload", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  const original = attempts.readFaucetAttempt(tabSession);
  await started.close();

  const search = "?faucet=issued&provider=github";
  const returned = await harness({ tabSession, returned: search, failInitialWrite: true });
  assert.equal(returned.state().ask.attempt, original.attempt);
  assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
  returned.failNextWrite();
  await returned.ask({ provider: "x" });
  assert.deepEqual(returned.navigations, [], "an unrecorded replacement cannot start OAuth");
  assert.deepEqual(returned.submitted, []);
  assert.equal(returned.state().ask.attempt, original.attempt, "the original row remains the durable active ask");
  const remembered = attempts.readFaucetAttempt(tabSession);
  assert.equal(remembered?.attempt, original.attempt, "the earlier return record stays usable");
  assert.equal(remembered.scope, original.scope);
  assert.equal(remembered.provider, original.provider);
  assert.equal(remembered.request, original.request);
  await returned.close();

  // The faucet page sends the unsaved result again to the reloaded tab.
  const reloaded = await harness({ tabSession, returned: search, navigationType: "reload" });
  await reloaded.settle();
  assert.equal(reloaded.returnError(), null);
  assert.equal(reloaded.state().ask.attempt, original.attempt);
  assert.equal(reloaded.state().ask.provider, "github");
  assert.equal(reloaded.state().ask.state, "queued", "the original paid callback can still be saved after storage recovers");
  assert.equal(attempts.readFaucetAttempt(tabSession), null);
  assert.deepEqual(reloaded.submitted, []);
  assert.deepEqual(reloaded.navigations, []);
});

test("a failed replacement after saving the previous callback retains its paid state", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  const original = started.state().ask;
  await started.close();

  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", failInitialWrite: true });
  assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
  // The old callback can now be saved and its sign-in goes on to be paid
  // (three writes: the callback, its step, and the payment), but recording
  // the replacement fails.
  returned.failNthWrite(4);
  await returned.ask({ provider: "x" });
  assert.equal(returned.state().ask.attempt, original.attempt);
  assert.equal(returned.state().ask.provider, "github");
  assert.equal(returned.state().ask.state, "queued", "the prior paid result was saved before replacement was attempted");
  assert.deepEqual(returned.navigations, []);
  assert.deepEqual(returned.submitted, []);
  assert.equal(attempts.readFaucetAttempt(tabSession), null);
  await returned.close();

  const reloaded = await harness({ tabSession, navigationType: "reload" });
  assert.equal(reloaded.state().ask.attempt, original.attempt);
  assert.equal(reloaded.state().ask.state, "queued");
  assert.deepEqual(reloaded.navigations, []);
  assert.deepEqual(reloaded.submitted, []);
});

test("a denied faucet lock cannot hide a concurrent callback save failure", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask({ provider: "github" });
  const tabSession = started.tabSession;
  const original = started.state().ask;
  await started.close();

  const sharedLocks = browserLockManager();
  let finishRefusal;
  const locks = {
    close(owner) { sharedLocks.close(owner); },
    forTab(owner) {
      const actual = sharedLocks.forTab(owner);
      return { ...actual, request: (name, options, operation) => actual.request(name, options, (lock) => {
        if (options.ifAvailable && !lock) {
          return new Promise(resolve => { finishRefusal = () => resolve(operation(null)); });
        }
        return operation(lock);
      }) };
    },
  };
  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", failInitialWrite: true, locks });
  assert.match(returned.returnError()?.message ?? "", /Could not save the faucet ask/);
  const releaseWrite = returned.holdNextWrite();
  let releaseOtherTab;
  const otherTab = sharedLocks.forTab({}).request(attempts.FAUCET_SUBMISSION_LOCK, { ifAvailable: true },
    () => new Promise(resolve => { releaseOtherTab = resolve; }));
  try {
    await returned.pageshow(true);
    returned.failNextWrite();
    const pending = await returned.beginAsk({ provider: "x" });
    assert.ok(finishRefusal, "the tap awaits the other tab's lock refusal");
    await act(async () => { releaseWrite(); await tick(); });
    assert.equal(returned.state().notice?.error, true);
    assert.match(returned.state().notice.description, /Could not save the faucet result/,
      "a tap that has not begun saving this outcome cannot suppress its failure");
    finishRefusal();
    await pending.finish();
    assert.equal(returned.state().notice?.error, true);
    assert.match(returned.state().notice.description, /Could not save the faucet result/,
      "lock contention cannot replace the save failure with an informational notice");
    assert.equal(returned.state().ask.attempt, original.attempt);
    assert.equal(attempts.readFaucetAttempt(tabSession).attempt, original.attempt);
    assert.deepEqual(returned.navigations, []);
    assert.deepEqual(returned.submitted, []);
  } finally {
    releaseWrite(); finishRefusal?.();
    await act(async () => { releaseOtherTab(); await otherTab; await tick(); });
    await returned.close();
  }
});

test("a delayed welcome settles its retained ask after a cancelled sign-in and reload", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask();
  const welcomeAsk = started.state().ask;
  await started.ask({ provider: "github" });
  const claimAsk = started.state().ask;
  assert.notEqual(claimAsk.address, welcomeAsk.address, "an unobserved earlier payout needs a distinct receiving address");
  assert.equal(storedRows(started.storage).length, 2);
  const tabSession = started.tabSession;
  await started.close();

  const cancelled = await harness({ tabSession, returned: "?faucet=denied" });
  assert.equal(cancelled.state().ask.attempt, claimAsk.attempt);
  assert.equal(cancelled.state().ask.state, "failed");
  assert.equal(storedRows(cancelled.storage).find(entry => entry.attempt === welcomeAsk.attempt).state, "queued");
  await cancelled.close();

  const reloaded = await harness({ navigationType: "reload", transfers: [], sdkTransfers: received() });
  try {
    assert.equal(reloaded.state().ask.attempt, claimAsk.attempt);
    assert.equal(reloaded.state().ask.state, "failed", "the welcome cannot pay the cancelled claim");
    assert.deepEqual(storedRows(reloaded.storage).map(entry => entry.attempt), [claimAsk.attempt]);
    assert.deepEqual(JSON.parse(reloaded.storage.getItem("glass_faucet_welcome")), { address, created: received()[0].created });
    assert.equal(reloaded.state().address, address, "sign-in addresses cannot change welcome provenance");
    assert.deepEqual(reloaded.submitted, [], "a credited welcome outside Activity settles on reload without another ask");
  } finally { await reloaded.close(); }
});

test("a sign-in paid before a retained welcome settles only its own address", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask();
    const welcomeAsk = app.state().ask;
    await app.ask({ provider: "github" });
    const claimAsk = app.state().ask;
    const claim = atAddress(received("claim-coin", 8), claimAsk.address);
    await app.history(claim);
    assert.equal(app.state().ask.attempt, welcomeAsk.attempt);
    assert.equal(app.state().welcomed, null, "a claim never stamps the separate welcome");
    await app.history([...received(), ...claim]);
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("an earlier sign-in payment cannot settle a later cancelled sign-in", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask({ provider: "github" });
    const first = app.state().ask;
    await app.ask({ provider: "x" });
    const second = app.state().ask;
    await app.pageshow(true);
    const payment = atAddress(received("earlier-claim"), first.address);
    await app.history(payment);
    assert.deepEqual(storedRows(app.storage).map(entry => entry.attempt), [second.attempt]);
    assert.equal(app.state().ask.state, "failed");
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("a retained older recovery still reloads its exact targets from full SDK history", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ submit: async () => receipt("redelivering", ["older-welcome"]) });
  try {
    await app.ask();
    const welcomeAsk = app.state().ask;
    await app.ask({ provider: "github" });
    const claimAsk = app.state().ask;
    assert.equal(storedRows(app.storage).length, 2);
    await app.history([], received("older-welcome"));
    assert.deepEqual(storedRows(app.storage).map(entry => entry.attempt), [claimAsk.attempt]);
    assert.ok(app.state().welcomed, "an older row's recovery is not hidden by the latest sign-in");
    assert.equal(app.state().address, welcomeAsk.address);
  } finally { await app.close(); }
});

test("legacy shared-address asks do not guess ownership and exact recovery reserves every target", async () => {
  dom.window.localStorage.clear();
  const claim = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const welcomeAsk = { ...claim, provider: null, state: "queued", attempt: "legacy-welcome" };
  const payments = [...received("welcome-one", 7), ...received("welcome-two", 8)];
  const app = await harness({ rows: [claim, welcomeAsk], transfers: payments,
    submit: async () => receipt("redelivering", ["welcome-one", "welcome-two"]) });
  try {
    assert.equal(storedRows(app.storage).length, 2, "unknown overlapping legacy payments cannot settle by arrival order");
    assert.equal(app.state().welcomed, null);
    await app.ask();
    assert.deepEqual(storedRows(app.storage).map(entry => entry.attempt), [claim.attempt]);
    assert.ok(app.state().welcomed);
    await app.history(payments);
    assert.equal(app.state().ask.attempt, claim.attempt, "all recovered identities are excluded from the remaining claim");
    assert.equal(app.state().ask.state, "failed");
  } finally { await app.close(); }
});

test("a removed sign-in row can be restored by its callback alongside a retained welcome", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask();
  const welcomeAsk = started.state().ask;
  await started.ask({ provider: "github" });
  const claimAsk = started.state().ask;
  const tabSession = started.tabSession;
  started.storage.setItem("glass_requests", JSON.stringify(storedRows(started.storage).filter(entry => entry.attempt !== claimAsk.attempt)));
  await started.close();

  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github" });
  try {
    await returned.settle();
    const rows = storedRows(returned.storage);
    assert.equal(rows.find(entry => entry.attempt === claimAsk.attempt)?.state, "queued");
    assert.equal(rows.find(entry => entry.attempt === welcomeAsk.attempt)?.state, "queued");
    assert.equal(returned.state().notice, null);
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
    await returned.history(atAddress(received("restored-claim"), claimAsk.address));
    assert.deepEqual(storedRows(returned.storage).map(entry => entry.attempt), [welcomeAsk.attempt]);
    assert.equal(returned.state().welcomed, null);
  } finally { await returned.close(); }
});

test("late advertised amounts update every retained ask", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ offered: { ...offers, amounts: { welcome: null, claim: null } } });
  try {
    await app.ask();
    const welcomeAsk = app.state().ask;
    await app.ask({ provider: "github" });
    const claimAsk = app.state().ask;
    await app.offers(offers);
    const rows = storedRows(app.storage);
    assert.equal(rows.find(entry => entry.attempt === welcomeAsk.attempt).amount, offers.amounts.welcome);
    assert.equal(rows.find(entry => entry.attempt === claimAsk.attempt).amount, offers.amounts.claim);
  } finally { await app.close(); }
});

test("an unknown-target welcome acknowledgement cannot release an overlapping legacy claim", async () => {
  dom.window.localStorage.clear();
  const legacyClaim = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim-awaiting-payment", before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [legacyClaim], submit: async () => ({}) });
  try {
    await app.ask();
    assert.equal(app.state().ask.attempt, legacyClaim.attempt);
    assert.equal(app.state().notice.title, "Faucet request accepted");
    assert.equal(app.state().ask.ambiguous, true);
  } finally { await app.close(); }

  const reloaded = await harness();
  try {
    await reloaded.history(received());
    assert.equal(reloaded.state().ask.attempt, legacyClaim.attempt,
      "removing an acknowledged welcome does not make its delayed coin belong to a legacy claim");
    assert.equal(reloaded.state().ask.state, "failed");
    assert.equal(reloaded.state().welcomed, null);
  } finally { await reloaded.close(); }
});

test("removing a shared-address welcome keeps the surviving legacy claim ambiguous", async () => {
  dom.window.localStorage.clear();
  const claim = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const welcomeAsk = { ...claim, provider: null, state: "queued", attempt: "legacy-welcome" };
  const app = await harness({ rows: [claim, welcomeAsk] });
  try {
    await act(async () => { await app.context().update(list => ({ rows: list.filter(entry => entry.attempt !== welcomeAsk.attempt) })); await tick(); });
    await app.history(received());
    assert.equal(app.state().ask.attempt, claim.attempt);
    assert.equal(app.state().ask.ambiguous, true);
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("an older shared-address return marker cannot infer exclusive payment ownership after its row is removed", async () => {
  dom.window.localStorage.clear();
  const tabSession = session();
  const row = attempts.rememberFaucetAttempt(tabSession, { faucet: true, provider: "github", state: "asked", address, request,
    attempt: "old-shared-marker", before: [], created: "2026-01-02T00:00:00.000Z" });
  const started = await harness({ rows: [row], tabSession });
  // A normal page visit releases inherited ownership. Recreate the legacy
  // marker at the point this tab would actually leave for its provider.
  attempts.rememberFaucetAttempt(tabSession, storedRows(started.storage)[0], row.attempt);
  started.storage.setItem("glass_requests", "[]");
  await started.close();
  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github" });
  try {
    await returned.settle();
    assert.equal(returned.state().ask.state, "queued", "the result is still recorded");
    await returned.history(received());
    assert.equal(returned.state().ask.attempt, row.attempt, "an unknown earlier payout cannot settle the restored shared-address claim");
    assert.equal(returned.state().ask.ambiguous, true);
    assert.equal(returned.state().welcomed, null);
  } finally { await returned.close(); }
});

test("a paid sign-in callback settles from full SDK history outside the Activity window", async () => {
  dom.window.localStorage.clear();
  const started = await harness();
  await started.ask({ provider: "github" });
  const claim = started.state().ask;
  const tabSession = started.tabSession;
  await started.close();
  const newer = Array.from({ length: 20 }, (_, i) => ({
    ...received(`newer-${i}`, i + 100)[0], counterparty: `other-address-${i}`,
  }));
  const fullHistory = [...newer, ...atAddress(received("paid-claim"), claim.address)];
  const returned = await harness({ tabSession, returned: "?faucet=issued&provider=github", transfers: newer });
  try {
    await returned.settle();
    assert.equal(returned.returnError(), null);
    assert.equal(returned.state().ask.state, "queued");
    await returned.walletHistory(fullHistory);
    await returned.settle();
    assert.equal(returned.state().ask, null, "a credited claim outside the latest 20 rows still answers its own ask");
    assert.equal(returned.state().welcomed, null);
    assert.deepEqual(returned.submitted, []);
    assert.deepEqual(returned.navigations, []);
  } finally { await returned.close(); }
});

test("a wallet receipt event settles an older ordinary payment without changing Activity's rows", async () => {
  dom.window.localStorage.clear();
  const app = await harness();
  try {
    await app.ask({ provider: "github" });
    const claim = app.state().ask;
    const newer = Array.from({ length: 20 }, (_, i) => ({
      ...received(`newer-${i}`, i + 100)[0], counterparty: `other-address-${i}`,
    }));
    await app.history(newer);
    assert.equal(app.state().ask.attempt, claim.attempt);
    await app.walletHistory([...newer, ...atAddress(received("late-claim"), claim.address)]);
    assert.equal(app.state().ask, null, "the full snapshot refreshes even when the visible twenty rows remain identical");
    assert.equal(app.state().welcomed, null);
  } finally { await app.close(); }
});

test("full-history reconciliation still excludes a welcome's older baseline payments", async () => {
  dom.window.localStorage.clear();
  const old = received("old-welcome");
  const started = await harness({ transfers: [], sdkTransfers: old });
  await started.ask();
  const original = started.state().ask;
  await started.close();
  const returned = await harness({ transfers: [], sdkTransfers: old });
  try {
    assert.equal(returned.state().ask.attempt, original.attempt);
    assert.equal(returned.state().welcomed, null, "full history is not permission to reuse an old payment");
    await returned.walletHistory([...received("new-welcome", 8), ...old]);
    assert.equal(returned.state().ask, null);
    assert.ok(returned.state().welcomed);
  } finally { await returned.close(); }
});

test("a failed full-history read retries on return without another ask or changed Activity", async () => {
  dom.window.localStorage.clear();
  const paid = received();
  let reads = 0, failure = "Could not read wallet history", credited = false;
  const queued = { faucet: true, state: "queued", address, request, attempt: "queued-welcome",
    before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [queued], transfers: paid, wallet: { getHistory: async () => {
    reads++;
    if (failure) throw new Error(failure);
    return { transfers: credited ? paid : [] };
  } } });
  try {
    assert.equal(app.state().ask.state, "queued", "the display cache cannot establish receipt after the SDK read fails");
    assert.equal(app.state().welcomed, null);
    assert.match(app.state().notice.title, /check.*faucet.*payment/i);
    await app.history(paid);
    assert.equal(reads, 1, "healthy Activity polling can preserve the exact same rows");
    await act(async () => { app.state().dismissNotice(); await tick(); });
    await app.walletHistory([], { type: "balance_update" });
    assert.equal(app.state().notice, null, "a repeated wallet-event failure stays dismissed");
    await app.reconnect("focus");
    await app.reconnect();
    assert.equal(app.state().notice, null, "returning and reconnecting cannot reopen the same dismissed failure");
    failure = "Wallet history is temporarily unavailable";
    await app.walletHistory([], { type: "balance_update" });
    assert.equal(app.state().notice.description, failure, "a different history failure remains visible");
    await act(async () => { app.state().dismissNotice(); await tick(); });
    failure = null;
    await app.reconnect();
    assert.equal(app.state().ask.state, "queued", "a healthy read still requires the SDK proof to credit the welcome");
    failure = "Wallet history is temporarily unavailable";
    await app.walletHistory([], { type: "balance_update" });
    assert.equal(app.state().notice.description, failure, "a new failure after recovery is reported again");
    failure = null;
    credited = true;
    await app.reconnect("focus");
    assert.equal(app.state().ask, null);
    assert.ok(app.state().welcomed, "returning retries the authoritative SDK snapshot");
    assert.equal(app.state().notice, null, "a successful retry clears its background read failure");
    assert.deepEqual(app.submitted, [], "checking receipt never submits another challenged ask");
  } finally { await app.close(); }
});

test("only settleable asks read history and publication cleanup cannot trigger recursive reads", async () => {
  dom.window.localStorage.clear();
  let reads = 0;
  const legacy = { faucet: true, provider: "github", state: "failed", ambiguous: true, address, request,
    attempt: "unmatchable-legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  let app;
  app = await harness({ rows: [legacy], wallet: { getHistory: async () => {
    reads++;
    // A snapshot checks publication retry metadata. An obsolete pause that
    // storage cannot remove emits this event on every read; cap the fixture
    // so the regressed refresh loop terminates and produces an assertion.
    if (reads < 8) app?.emitWalletEvent({ type: "publication_changed" });
    return { transfers: [] };
  } } });
  try {
    assert.equal(reads, 0, "an ambiguous legacy provider without exact targets cannot settle");
    await app.walletHistory([], { type: "balance_update" });
    await app.walletHistory([], { type: "wallet_changed" });
    await app.reconnect();
    assert.equal(reads, 0, "retaining that row does not require full snapshots on wallet events or return");
    await app.ask({ provider: "github" });
    assert.equal(reads, 2, "one baseline and one reconciliation snapshot must not feed their own metadata event back into history");
    await app.walletHistory([], { type: "publication_changed" });
    assert.equal(reads, 2, "publication metadata alone cannot change an incoming faucet payment");
  } finally { await app.close(); }
});

test("legacy payment inspection waits for every exact proof including older SDK targets", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [legacy], inspect: async () => [coinId("welcome-coin"), coinId("other-target")] });
  try {
    await app.ask();
    await app.history(received());
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().welcomed, null);
    await app.walletHistory([...received(), ...received("other-target", 8)]);
    assert.ok(app.state().welcomed);
    assert.deepEqual(storedRows(app.storage).map(entry => entry.attempt), [legacy.attempt]);
    assert.equal(app.inspected.length, 1);
    assert.equal(app.submitted.length, 1);
  } finally { await app.close(); }
});

test("a successful newer inspection clears its ask's earlier failure without another submission", async () => {
  dom.window.localStorage.clear();
  let failure = "Faucet status service is unavailable";
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [legacy], inspect: async () => {
    if (failure) throw new Error(failure);
    return [coinId("welcome-coin"), coinId("welcome-two")];
  } });
  try {
    await app.ask();
    await app.history(received());
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().ask.ambiguous, true);
    assert.match(app.state().notice.description, /status service/);
    await app.walletHistory(received());
    assert.equal(app.inspected.length, 1, "the same receipt cannot cause repeated status polling");
    await act(async () => { app.state().dismissNotice(); await tick(); });
    await app.reconnect();
    assert.equal(app.inspected.length, 2, "returning may check whether the status service recovered");
    assert.equal(app.state().notice, null, "the same dismissed failure stays dismissed when the old endpoint remains unavailable");
    await app.reconnect("focus");
    assert.equal(app.state().notice, null, "focusing the window also preserves that dismissal");
    failure = "The faucet did not identify this payment";
    await app.reconnect();
    assert.equal(app.state().notice.description, failure, "a different failure is still visible");
    failure = null;
    await app.history([...received("welcome-two", 8), ...received()]);
    assert.ok(app.state().welcomed);
    assert.equal(app.state().notice, null, "a successful read clears only its own earlier failure");
    assert.equal(app.inspected.length, 5);
    assert.equal(app.submitted.length, 1);
  } finally { await app.close(); }
});

test("retries reuse an unfinished provider request and its original baseline across reload", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const original = first.state().ask;
  for (let i = 0; i < 10; i++) {
    await first.pageshow(true);
    await first.ask({ provider: "github" });
    assert.equal(first.state().ask.request, original.request);
    assert.equal(first.state().ask.created, original.created);
    assert.deepEqual(first.state().ask.before, original.before);
    assert.notEqual(first.state().ask.attempt, original.attempt, "OAuth routing still has a new attempt guard");
    assert.equal(storedRows(first.storage).length, 1);
  }
  await first.close();
  const reloaded = await harness();
  try {
    await reloaded.ask({ provider: "x" });
    const google = reloaded.state().ask;
    assert.notEqual(google.address, original.address);
    await reloaded.ask({ provider: "github" });
    assert.equal(reloaded.state().ask.address, original.address);
    assert.equal(storedRows(reloaded.storage).length, 2);
    await reloaded.history(atAddress(received("claim-coin"), original.address));
    assert.deepEqual(storedRows(reloaded.storage).map(entry => entry.attempt), [google.attempt]);
    await reloaded.ask({ provider: "github" });
    const next = reloaded.state().ask;
    assert.notEqual(next.address, original.address, "a paid logical claim retires its receiver");
    await reloaded.pageshow(true);
    await reloaded.history([...atAddress(received("claim-coin"), original.address), ...atAddress(received("late-second-claim", 8), original.address)]);
    assert.equal(reloaded.state().ask.attempt, next.attempt, "a second late payment to the retired receiver cannot pay the new claim");
    assert.equal(reloaded.state().ask.state, "failed");
  } finally { await reloaded.close(); }
});

test("a failed claim row save reuses its cached receiver after reload", async () => {
  dom.window.localStorage.clear();
  const before = nextSignInRequest;
  const app = await harness();
  app.failNextWrite();
  await app.ask({ provider: "github" });
  assert.equal(nextSignInRequest, before + 1);
  assert.equal(app.state().ask, null);
  assert.equal(app.navigations.length, 0);
  await app.close();
  const reloaded = await harness();
  try {
    await reloaded.ask({ provider: "github" });
    assert.equal(nextSignInRequest, before + 1, "the unsuccessful Activity write cannot burn another issued address");
    assert.equal(reloaded.navigations.length, 1);
  } finally { await reloaded.close(); }
});

test("another wallet tab retries the same unfinished provider request", async () => {
  dom.window.localStorage.clear();
  const first = await harness();
  await first.ask({ provider: "github" });
  const original = first.state().ask;
  const issued = nextSignInRequest;
  const second = await harness();
  try {
    await second.ask({ provider: "github" });
    assert.equal(nextSignInRequest, issued);
    assert.equal(second.state().ask.request, original.request);
    assert.equal(second.state().ask.created, original.created);
    assert.deepEqual(second.state().ask.before, original.before);
    assert.notEqual(second.state().ask.attempt, original.attempt);
    assert.equal(storedRows(second.storage).length, 1);
    assert.equal(first.state().ask.attempt, second.state().ask.attempt, "both tabs observe the latest OAuth attempt for the same claim");
  } finally { await second.close(); await first.close(); }
});

test("a failed legacy target save retries the durable write without repeating the lookup", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [legacy], inspect: async () => [coinId("welcome-coin")] });
  try {
    await app.ask();
    app.failWrites(true);
    await app.history(received());
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().welcomed, null);
    assert.equal(app.inspected.length, 1);
    app.failWrites(false);
    await app.walletHistory(received());
    assert.ok(app.state().welcomed);
    assert.equal(app.inspected.length, 1);
    assert.equal(app.submitted.length, 1);
  } finally { app.failWrites(false); await app.close(); }
});

test("a late read-only target lookup cannot settle a replacement wallet", async () => {
  dom.window.localStorage.clear();
  let finish;
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  const app = await harness({ rows: [legacy], inspect: () => new Promise(resolve => { finish = resolve; }) });
  try {
    await app.ask();
    await app.history(received());
    assert.ok(finish);
    await app.replaceWallet();
    await act(async () => { finish([coinId("welcome-coin")]); await tick(); });
    assert.equal(app.state().ask, null);
    assert.equal(app.state().welcomed, null);
  } finally { finish?.([coinId("welcome-coin")]); await app.close(); }
});

test("a delayed inspection cannot replace newer larger recovery targets", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-inspection-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  let finishOlder, finishNewer, calls = 0;
  const older = new Promise(resolve => { finishOlder = resolve; });
  const newer = new Promise(resolve => { finishNewer = resolve; });
  const targets = [coinId("welcome-one"), coinId("welcome-two"), coinId("missing-third")];
  const app = await harness({ rows: [legacy], inspect: () => ++calls === 1 ? older : newer });
  try {
    await app.ask();
    const welcomeAttempt = app.state().ask.attempt;
    await app.history(received("welcome-one", 7));
    assert.equal(calls, 1);
    await app.history([...received("welcome-two", 8), ...received("welcome-one", 7)]);
    assert.equal(calls, 2, "new proof evidence starts a current inspection");
    await act(async () => { finishNewer(targets); await tick(); });
    assert.equal(app.state().ask.state, "recovering");
    assert.deepEqual(Array.from(app.state().ask.payment_coins), targets);
    await act(async () => { finishOlder([coinId("welcome-one")]); await tick(); });
    assert.equal(app.state().ask.attempt, welcomeAttempt, "the missing third proof keeps the welcome pending");
    assert.deepEqual(Array.from(app.state().ask.payment_coins), targets);
    assert.equal(app.state().welcomed, null);
  } finally { finishOlder([]); finishNewer([]); await app.close(); }
});

test("reconnect supersedes an identical-evidence lookup and ignores its late error", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-reconnect-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  let failOlder, finishNewer, calls = 0;
  const older = new Promise((_, reject) => { failOlder = reject; });
  const newer = new Promise(resolve => { finishNewer = resolve; });
  const targets = [coinId("welcome-one"), coinId("missing-second")];
  const app = await harness({ rows: [legacy], inspect: () => ++calls === 1 ? older : newer });
  try {
    await app.ask();
    await app.history(received("welcome-one", 7));
    await app.reconnect();
    assert.equal(calls, 2, "reconnect replaces the pending promise even though evidence is unchanged");
    await act(async () => { finishNewer(targets); await tick(); });
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().notice, null);
    await act(async () => { failOlder(new Error("Superseded inspection failed")); await tick(); });
    assert.equal(app.state().notice, null, "an older inspection cannot report failure after the replacement succeeded");
    assert.deepEqual(Array.from(app.state().ask.payment_coins), targets);
    assert.equal(app.state().welcomed, null);
  } finally { failOlder(new Error("Test finished")); finishNewer([]); await app.close(); }
});

test("a queued older inspection write cannot commit after a newer lookup starts", async () => {
  dom.window.localStorage.clear();
  const legacy = { faucet: true, provider: "github", state: "failed", address, request,
    attempt: "legacy-queued-inspection-claim", before: [], created: "2026-01-02T00:00:00.000Z" };
  let finishOlder, finishNewer, calls = 0, releaseOlder = () => {}, releaseNewer = () => {};
  const older = new Promise(resolve => { finishOlder = resolve; });
  const newer = new Promise(resolve => { finishNewer = resolve; });
  const targets = [coinId("welcome-one"), coinId("welcome-two"), coinId("missing-third")];
  const app = await harness({ rows: [legacy], inspect: () => ++calls === 1 ? older : newer });
  try {
    await app.ask();
    const welcomeAttempt = app.state().ask.attempt;
    await app.history(received("welcome-one", 7));
    releaseOlder = app.holdNextWrite();
    await act(async () => { finishOlder([coinId("welcome-one")]); await tick(); });
    assert.equal(app.state().ask.state, "queued", "the older result is waiting to save");
    await app.history([...received("welcome-two", 8), ...received("welcome-one", 7)]);
    assert.equal(calls, 2);
    releaseNewer = app.holdNextWrite();
    await act(async () => { finishNewer(targets); await tick(); releaseOlder(); await tick(); });
    const saved = storedRows(app.storage).find(entry => entry.attempt === welcomeAttempt);
    assert.equal(saved.state, "queued", "the superseded write must recheck ownership under the wallet transaction");
    assert.equal(saved.payment_coins ?? null, null);
    // Even if the current result cannot be saved, the old single-coin result
    // must not become durable and let the wallet claim a missing proof.
    app.failNextWrite();
    await act(async () => { releaseNewer(); await tick(); });
    assert.equal(app.state().ask.attempt, welcomeAttempt);
    assert.equal(app.state().welcomed, null);
  } finally { finishOlder([]); finishNewer([]); releaseOlder(); releaseNewer(); await app.close(); }
});

// Claim tokens: a sign-in pays nothing itself, and its ask goes on after it.
const withTokens = { ...offers, amounts: { ...offers.amounts, first: 800 }, status: STATUS };
// This tab's sign-in ask, on record and in its session, as it stands when
// the browser comes back from the provider.
function signedIn(provider, tabSession = session()) {
  const entry = attempts.rememberFaucetAttempt(tabSession, {
    request, address, amount: 800, memo: "", created: new Date().toISOString(), paid: 0, to: "Faucet", faucet: true,
    provider, isolated: true, recovery: false, state: "asked", before: [],
  });
  return { entry, tabSession };
}
// What the faucet page returns from a sign-in that went through.
const issuedSearch = (provider) => `?faucet=issued&provider=${provider}`;

test("a separate faucet page resumes only the saved attempt and redeems in the wallet tab", async () => {
  dom.window.localStorage.clear();
  const recorded = [];
  const app = await harness({ offered: withTokens, api: faucetApi({ recorded }) });
  let binding, login;
  try {
    await app.ask({ provider: "github", navigate: (url, value) => { login = url; binding = value; } });
    assert.equal(app.navigations.length, 0, "the wallet tab never navigates away");
    assert.match(login, /login\/github\?tokens=/);
    assert.equal(binding.attempt, app.state().ask.attempt);
    const search = "?faucet=issued&provider=github";
    await assert.rejects(app.state().onReturn({ ...binding, attempt: "old-attempt", search }), /earlier wallet/);
    await assert.rejects(app.state().onReturn({ ...binding, search: "?faucet=issued&provider=x" }), /earlier wallet/);
    assert.equal(app.api.calls.some(call => call.url.endsWith("/redeem")), false);
    recorded.push("ask:github:3");
    await act(async () => { await app.state().onReturn({ ...binding, search }); await tick(); });
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().ask.attempt, binding.attempt);
    const redeemed = app.api.calls.filter(call => call.url.endsWith("/redeem"));
    assert.deepEqual(redeemed.map(call => call.body), [{ token: "github-0", request: app.state().ask.request }]);
    assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
    assert.equal(app.state().welcomed, null, "token redemption is not proof receipt or a welcome");
  } finally { await app.close(); }
});

test("a sign-in's return redeems nothing for a request the stored keyfile no longer holds", async () => {
  dom.window.localStorage.clear();
  const recorded = [];
  const app = await harness({ offered: withTokens, api: faucetApi({ recorded }) });
  let binding;
  try {
    await app.ask({ provider: "github", navigate: (url, value) => { binding = value; } });
    const { request } = app.state().ask;
    // While the user signed in, an older file of the same wallet was
    // restored in another tab: the same identity, without this address.
    app.missingRequests.add(request);
    recorded.push("ask:github:3");
    await act(async () => { await app.state().onReturn({ ...binding, search: "?faucet=issued&provider=github" }); await tick(); });
    assert.equal(app.api.calls.some(call => call.url.endsWith("/redeem")), false);
    assert.equal(app.state().ask.state, "failed");
    assert.match(app.state().ask.note, /no longer holds/);
  } finally { await app.close(); }
});

test("a separate-page return is answered once its outcome is saved, and its claim goes on after", async () => {
  dom.window.localStorage.clear();
  const recorded = ["ask:github:3"];
  const api = faucetApi({ recorded });
  let releaseRedeem, redeeming;
  const reached = new Promise(resolve => { redeeming = resolve; });
  const gate = new Promise(resolve => { releaseRedeem = resolve; });
  const fetch = api.fetch;
  api.fetch = async (url, options) => {
    if (url.endsWith("/redeem")) { redeeming(); await gate; }
    return fetch(url, options);
  };
  const app = await harness({ offered: withTokens, api });
  let binding;
  try {
    await app.ask({ provider: "github", navigate: (_url, value) => { binding = value; } });
    let answered = false;
    await act(async () => {
      await app.state().onReturn({ ...binding, search: "?faucet=issued&provider=github" });
      answered = true;
      await reached;
    });
    assert.equal(answered, true, "the return resolves while the claim waits at the faucet");
    assert.equal(app.state().ask.state, "asked");
    assert.equal(app.state().ask.step, "claiming");
    assert.equal(app.state().busy, true, "the wallet still shows the claim under way");
    await act(async () => { releaseRedeem(); for (let i = 0; i < 10; i++) await tick(); });
    assert.equal(app.state().ask.state, "queued");
    assert.equal(api.calls.filter(call => call.url.endsWith("/redeem")).length, 1);
  } finally { releaseRedeem(); await app.close(); }
});

// The wallet tab reloads while the user is at the provider: its faucet tab
// record (written by the faucet-tab controller) still holds the sign-in.
const faucetTabRecord = (binding, login = { id: "login-a", attempt: binding.attempt, scope: binding.scope }) =>
  JSON.stringify({ scope: binding.scope, session: "faucet-session", login, returned: null });

test("a sign-in still pending in the faucet page survives the wallet tab's reload and its result is taken", async () => {
  dom.window.localStorage.clear();
  const first = await harness({ offered: withTokens });
  let binding;
  await first.ask({ provider: "github", navigate: (_url, value) => { binding = value; } });
  assert.equal(first.state().ask.state, "asked");
  const tabSession = first.tabSession;
  tabSession.setItem(faucetTab.TAB_KEY, faucetTabRecord(binding));
  await first.close();

  const reloaded = await harness({ offered: withTokens, tabSession, navigationType: "reload" });
  try {
    await reloaded.settle();
    assert.equal(reloaded.state().ask.state, "asked", "the wallet's own reload does not end a sign-in pending elsewhere");
    assert.equal(reloaded.state().ask.attempt, binding.attempt);
    assert.equal(attempts.readFaucetAttempt(tabSession)?.attempt, binding.attempt, "its marker is kept for the result");
    assert.equal(reloaded.context().token, binding.scope, "the reloaded wallet has the binding's token");
    await act(async () => { await reloaded.state().onReturn({ ...binding, search: "?faucet=issued&provider=github" }); await tick(); });
    await reloaded.settle();
    assert.equal(reloaded.state().ask.state, "queued", "the result is accepted and the claim goes on");
    assert.equal(reloaded.state().ask.attempt, binding.attempt);
    assert.equal(reloaded.api.calls.filter(call => call.url.endsWith("/redeem")).length, 1);
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
  } finally { await reloaded.close(); }
});

test("without a pending sign-in in the faucet tab record, a reload still ends the abandoned sign-in", async () => {
  for (const record of ["none", "other-attempt", "no-login", "other-scope"]) {
    dom.window.localStorage.clear();
    const first = await harness({ offered: withTokens });
    let binding;
    await first.ask({ provider: "github", navigate: (_url, value) => { binding = value; } });
    const tabSession = first.tabSession;
    if (record === "other-attempt") tabSession.setItem(faucetTab.TAB_KEY, faucetTabRecord(binding, { id: "login-a", attempt: "older-attempt", scope: binding.scope }));
    if (record === "no-login") tabSession.setItem(faucetTab.TAB_KEY, faucetTabRecord(binding, null));
    if (record === "other-scope") tabSession.setItem(faucetTab.TAB_KEY, JSON.stringify({ ...JSON.parse(faucetTabRecord(binding)), scope: "another-wallet" }));
    await first.close();

    const reloaded = await harness({ offered: withTokens, tabSession, navigationType: "reload" });
    try {
      await reloaded.settle();
      assert.equal(reloaded.state().ask.state, "failed", record);
      assert.match(reloaded.state().ask.note, /Sign-in did not finish/, record);
      assert.equal(attempts.readFaucetAttempt(tabSession), null, `${record}: the marker is forgotten`);
      await assert.rejects(reloaded.state().onReturn({ ...binding, search: "?faucet=issued&provider=github" }), /earlier wallet/, record);
    } finally { await reloaded.close(); }
  }
});

test("a separate-page callback stays retryable after a failed durable save", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ offered: withTokens });
  let binding;
  try {
    await app.ask({ provider: "github", navigate: (_url, value) => { binding = value; } });
    app.failNextWrite();
    await act(async () => {
      await assert.rejects(app.state().onReturn({ ...binding, search: "?faucet=denied" }), /save/i);
      await tick();
    });
    assert.equal(attempts.readFaucetAttempt(app.tabSession).attempt, binding.attempt);
    await act(async () => { await app.state().onReturn({ ...binding, search: "?faucet=denied" }); await tick(); });
    assert.equal(app.state().ask.state, "failed");
    assert.equal(app.state().ask.note, "Sign-in cancelled");
    // Marked as the callback's refusal, so the pane leaves it to the faucet
    // tab and Activity.
    assert.equal(app.state().ask.refused, true);
    assert.equal(storedRows(app.storage).find(row => row.attempt === binding.attempt).refused, true);
    assert.notEqual(app.state().notice?.title, "Opening sign-in…");
    assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
    assert.equal(app.api.calls.some(call => call.url.endsWith("/redeem")), false);
  } finally { await app.close(); }
});

test("a sign-in asked without the faucet page's navigation is reported and leaves nothing behind", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ offered: withTokens });
  try {
    await app.ask({ provider: "github", navigate: undefined });
    assert.equal(app.state().notice.description, "Open Faucet to sign in.");
    assert.equal(app.state().notice.error, true);
    assert.equal(app.state().ask, null, "no ask is written");
    assert.equal(attempts.readFaucetAttempt(app.tabSession), null);
    assert.equal(app.state().busy, false);
    assert.deepEqual(app.navigations, []);
    assert.equal(app.api.calls.some((call) => call.url.endsWith("/redeem")), false);
  } finally { await app.close(); }
});

test("a sign-in sends the wallet's token requests and no payment request", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ offered: withTokens });
  try {
    await app.ask({ provider: "github" });
    assert.deepEqual(app.navigations, ["/faucet/login/github?tokens=ask:github:2&first=20771"]);
    const ask = app.state().ask;
    assert.deepEqual([ask.state, ask.provider], ["asked", "github"]);
    assert.ok(attempts.readFaucetAttempt(app.tabSession), "the tab keeps its marker while it is away");
    assert.ok(!app.api.calls.some((call) => JSON.stringify(call.body ?? "").includes(ask.request)), "the receiver is not sent to the faucet");
  } finally { await app.close(); }
});

test("back from a sign-in the ask goes on: its tokens are fetched and the first is redeemed", async () => {
  dom.window.localStorage.clear();
  const { entry, tabSession } = signedIn("github");
  const app = await harness({ rows: [entry], tabSession, offered: withTokens, api: faucetApi({ recorded: ["ask:github:3"] }), returned: issuedSearch("github") });
  try {
    await app.settle();
    // The faucet has the ask once the first token is redeemed, as a queued
    // welcome; the payment arriving is what settles it.
    assert.equal(app.state().ask.state, "queued");
    assert.equal(app.state().busy, false);
    const redeemed = app.api.calls.filter((call) => call.url.endsWith("/redeem")).map((call) => call.body);
    assert.deepEqual(redeemed, [{ token: "github-0", request }]);
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
    // How the ask went on is not written into its record.
    assert.ok(!("resume" in storedRows(app.storage)[0]));
    assert.equal(storedRows(app.storage)[0].step, null);
    // Tomorrow's token is kept; GitHub is not offered again meanwhile.
    assert.deepEqual(app.state().claims, { claimable: false, first: false, provider: null, enrolled: true, signable: ["x"], tokens: {}, covered: ["github"], renew: [], daily: true });
    await app.history(received("claim-coin", 9));
    await app.settle();
    assert.equal(app.state().ask, null, "the payment settles the ask");
    assert.deepEqual(app.welcomeUpdates, [], "a claim is not a welcome");
  } finally { await app.close(); }
});

test("a claim the faucet could not pay fails the ask and keeps its token to claim later", async () => {
  dom.window.localStorage.clear();
  const { entry, tabSession } = signedIn("github");
  let answer = [503, "empty"];
  const tokenStorage = session();
  const api = faucetApi({ recorded: ["ask:github:3"], redeem: () => answer });
  const app = await harness({ rows: [entry], tabSession, tokenStorage, offered: withTokens, api, returned: issuedSearch("github") });
  try {
    await app.settle();
    assert.equal(app.state().ask.state, "failed");
    assert.match(app.state().ask.note, /too few coins/);
    // Not a sign-in's refusal: the pane shows why under the sign-in's name.
    assert.notEqual(app.state().ask.refused, true);
    assert.notEqual(storedRows(app.storage)[0].refused, true);
    assert.deepEqual(app.state().claims, { claimable: true, first: true, provider: "github", enrolled: true, signable: ["x"], tokens: { github: "first" }, covered: ["github"], renew: [], daily: true });
    // Claimed again from the pane: the sign-in's own ask, with no sign-in
    // and no navigation, for what a first claim pays.
    answer = [200, "paid"];
    await app.ask({ claim: true });
    await app.settle();
    const ask = app.state().ask;
    assert.deepEqual([ask.state, ask.provider, ask.claim, ask.amount], ["queued", "github", true, 800]);
    assert.deepEqual(app.navigations, []);
    assert.equal(attempts.readFaucetAttempt(tabSession), null);
    assert.deepEqual(app.state().claims, { claimable: false, first: false, provider: null, enrolled: true, signable: ["x"], tokens: {}, covered: ["github"], renew: [], daily: true });
    // Nothing left today: a further claim says so and asks nothing.
    const calls = api.calls.length;
    await app.ask({ claim: true });
    assert.equal(app.state().notice.title, "Nothing to claim today");
    assert.equal(api.calls.length, calls);
  } finally { await app.close(); }
});

// A wallet holding a first token for GitHub only, fetched from what the
// faucet has on record for it.
async function claimableGitHub() {
  dom.window.localStorage.clear();
  const app = await harness({ offered: withTokens, api: faucetApi({ recorded: ["ask:github:3"] }) });
  await app.settle();
  assert.deepEqual(app.state().claims.tokens, { github: "first" });
  return app;
}
const redeems = (app) => app.api.calls.filter((call) => call.url.endsWith("/redeem")).map((call) => call.body.token);

test("a claim naming a sign-in with nothing to claim is refused, never paid with another's token", async () => {
  const app = await claimableGitHub();
  try {
    const rows = storedRows(app.storage).length;
    await app.ask({ claim: true, provider: "x" });
    await app.settle();
    assert.deepEqual(redeems(app), [], "GitHub's token is not spent for X's button");
    assert.equal(storedRows(app.storage).length, rows, "no ask is written");
    assert.equal(app.state().ask, null);
    const { title, description, error } = app.state().notice;
    assert.deepEqual([title, description, error], ["Nothing to claim today", "X has no coins to claim now. Check the Faucet again.", true]);
    assert.deepEqual(app.state().claims.tokens, { github: "first" }, "the token is kept");
  } finally { await app.close(); }
});

test("a claim naming a sign-in with a token redeems that sign-in's", async () => {
  const app = await claimableGitHub();
  try {
    await app.ask({ claim: true, provider: "github" });
    await app.settle();
    assert.deepEqual(redeems(app), ["github-0"]);
    const ask = app.state().ask;
    assert.deepEqual([ask.state, ask.provider, ask.claim, ask.amount], ["queued", "github", true, 800]);
  } finally { await app.close(); }
});

test("a claim naming no sign-in takes the default one's token", async () => {
  const app = await claimableGitHub();
  try {
    await app.ask({ claim: true });
    await app.settle();
    assert.deepEqual(redeems(app), ["github-0"]);
    assert.equal(app.state().ask.provider, "github");
  } finally { await app.close(); }
});

// This tab's sign-in, whose row another tab's newer ask for the same
// receiver has since replaced: its result returns to no ask of this tab's.
function replacedSignIn() {
  const { entry, tabSession } = signedIn("github");
  return { tabSession, newer: { ...entry, attempt: "newer-tab-attempt" } };
}

test("a sign-in that returns to no ask of this tab's has its tokens fetched to claim from the Faucet", async () => {
  dom.window.localStorage.clear();
  // Earlier today, before the sign-in, the faucet had answered that it had
  // none of this wallet's tokens on record.
  const tokenStorage = session();
  createTokenStore({ storage: tokenStorage }).answered("wallet-a", STATUS.issuer, "github", STATUS.today, windowOf(STATUS));
  const { tabSession, newer } = replacedSignIn();
  const app = await harness({ rows: [newer], tabSession, offered: withTokens, tokenStorage, api: faucetApi({ recorded: ["ask:github:3"] }), returned: issuedSearch("github") });
  try {
    await app.settle();
    assert.equal(app.returnError(), null);
    assert.equal(app.state().ask.attempt, newer.attempt);
    assert.equal(app.state().ask.state, "asked", "the newer ask is not claimed for by this sign-in");
    assert.equal(app.state().notice.title, "Signed in");
    assert.deepEqual(app.state().claims, { claimable: true, first: true, provider: "github", enrolled: true, signable: ["x"], tokens: { github: "first" }, covered: ["github"], renew: [], daily: true });
    assert.deepEqual(app.api.calls.filter((call) => call.url.endsWith("/redeem")), [], "nothing is claimed without an ask");
  } finally { await app.close(); }
});

test("a wallet opened after the page loads then fetches the tokens it has on record", async () => {
  dom.window.localStorage.clear();
  // On the sign-in screen no wallet is open yet.
  const app = await harness({ deferActivation: true, offered: withTokens, api: faucetApi({ recorded: ["ask:github:3"] }) });
  try {
    await app.settle();
    assert.deepEqual(app.api.calls.filter((call) => call.url.endsWith("/tokens")), []);
    assert.equal(app.state().claims, null);
    await app.activate();
    await app.settle();
    assert.deepEqual(app.api.calls.filter((call) => call.url.endsWith("/tokens")).map((call) => call.body.tokens), ["ask:github:3", "ask:x:3"]);
    assert.deepEqual(app.state().claims, { claimable: true, first: true, provider: "github", enrolled: true, signable: ["x"], tokens: { github: "first" }, covered: ["github"], renew: [], daily: true });
  } finally { await app.close(); }
});

// A wallet left open while the faucet moves to new keys (a new window, or
// new keys from the same first day) asks for that window's tokens; a status
// read again under the same window asks nothing.
// The clock is held still and moved on before the keys change: two saves
// of one sign-in's tokens in the same millisecond cannot be ordered, so the
// second would be left to be asked again rather than kept at once.
test("a wallet left open across a change of the faucet's keys fetches the new window's tokens", async () => {
  dom.window.localStorage.clear();
  const realNow = Date.now;
  let clock = realNow();
  Date.now = () => clock;
  const app = await harness({ offered: withTokens, api: faucetApi({ recorded: ["ask:github:3"] }) });
  const lookups = () => app.api.calls.filter((call) => call.url.endsWith("/tokens")).map((call) => call.body.tokens);
  try {
    await app.settle();
    assert.deepEqual(lookups(), ["ask:github:3", "ask:x:3"]);
    // The same window, read again.
    await app.offers({ ...withTokens, status: { ...STATUS } });
    await app.settle();
    assert.deepEqual(lookups(), ["ask:github:3", "ask:x:3"]);
    // New keys from the same first day, and the faucet holds the sign-in.
    const rekeyed = { ...STATUS, campaign: { start: 20770, days: 5, repeat: true },
      token_keys: [{ day: 0, key: "n0" }, { day: 20771, key: "n1" }, { day: 20772, key: "n2" }] };
    clock += 1;
    await app.offers({ ...withTokens, status: rekeyed });
    await app.settle();
    assert.deepEqual(lookups(), ["ask:github:3", "ask:x:3", "ask:github:3", "ask:x:3"]);
    assert.deepEqual(app.state().claims.covered, ["github"]);
    assert.equal(app.state().claims.tokens.github, "first");
    // And once fetched, not again for that window.
    await app.offers({ ...withTokens, status: { ...rekeyed } });
    await app.settle();
    assert.equal(lookups().length, 4);
  } finally { await app.close(); Date.now = realNow; }
});

test("a returned sign-in is not claimed with another wallet's tokens once the wallet is replaced", async () => {
  dom.window.localStorage.clear();
  const { entry, tabSession } = signedIn("github");
  // The faucet's status is slow: the sign-in is going on when wallet B
  // takes the browser over.
  let release;
  const slow = new Promise((resolve) => { release = resolve; });
  const faucet = faucetApi({ recorded: ["ask:github:3"] });
  const api = { calls: faucet.calls, fetch: async (url, options) => { if (url.endsWith("/status")) await slow; return faucet.fetch(url, options); } };
  let open = "wallet-a";
  const asked = [];
  const tokenStorage = session();
  const app = await harness({ rows: [entry], tabSession, tokenStorage, offered: offers, api, returned: issuedSearch("github"), wallet: { faucetTokens: {
    owner: async () => open,
    requests: async (issuer, provider, keys) => { asked.push(open); return `ask:${provider}:${keys.length}`; },
    finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${open}-${provider}-${day}` })),
  } } });
  try {
    await app.settle();
    open = "wallet-b";
    await app.replaceWallet();
    release();
    await app.settle();
    // Nothing of wallet B's was asked for, kept or spent, and A's receiver
    // was paid nothing on the strength of it.
    assert.deepEqual(asked, []);
    assert.deepEqual(api.calls.filter((call) => /\/(tokens|redeem)$/.test(call.url)), []);
    assert.equal(tokenStorage.getItem("glass_faucet_tokens"), null);
    assert.equal(app.state().busy, false);
  } finally { release(); await app.close(); }
});

test("a sign-in that returns before the faucet's status is known still has its tokens fetched", async () => {
  dom.window.localStorage.clear();
  const tokenStorage = session();
  createTokenStore({ storage: tokenStorage }).answered("wallet-a", STATUS.issuer, "github", STATUS.today, windowOf(STATUS));
  const { tabSession, newer } = replacedSignIn();
  // The page has only just loaded: what the faucet offers is not read yet.
  const app = await harness({ rows: [newer], tabSession, offered: offers, tokenStorage, api: faucetApi({ recorded: ["ask:github:3"] }), returned: issuedSearch("github") });
  try {
    await app.settle();
    assert.equal(app.returnError(), null);
    assert.equal(app.state().notice.title, "Signed in");
    assert.deepEqual(app.api.calls.filter((call) => call.url.endsWith("/tokens")), []);
    await app.offers(withTokens);
    await app.settle();
    assert.deepEqual(app.state().claims, { claimable: true, first: true, provider: "github", enrolled: true, signable: ["x"], tokens: { github: "first" }, covered: ["github"], renew: [], daily: true });
  } finally { await app.close(); }
});

// A sign-in's ask as a reload leaves it: back from the provider, its coins
// being collected, and no session marker any more.
const collecting = (overrides = {}) => ({
  faucet: true, request, address, attempt: "collecting", provider: "github", isolated: true, amount: 800, memo: "", paid: 0,
  to: "Faucet", created: new Date().toISOString(), recovery: false, state: "asked", step: "claiming", before: [], ...overrides,
});

test("a sign-in cut short by a reload while collecting its coins carries on by itself", async () => {
  dom.window.localStorage.clear();
  // The first try's redemption had gone through at the faucet.
  const app = await harness({ rows: [collecting()], navigationType: "reload", offered: withTokens,
    api: faucetApi({ recorded: ["ask:github:3"], redeem: () => [409, "spent"] }) });
  try {
    await app.settle();
    assert.equal(app.state().ask.state, "queued", "the claim was made: its payment is awaited, with nothing asked of the user");
    assert.equal(app.state().notice, null);
    assert.equal(app.state().busy, false);
    assert.deepEqual(app.navigations, []);
    await app.history(received("claim-coin", 9));
    await app.settle();
    assert.equal(app.state().ask, null);
  } finally { await app.close(); }
});

test("a claim or a sign-in that never came back is not taken up by itself", async () => {
  dom.window.localStorage.clear();
  for (const row of [collecting({ claim: true }), collecting({ step: undefined })]) {
    dom.window.localStorage.clear();
    const app = await harness({ rows: [row], navigationType: "reload", offered: withTokens, api: faucetApi({ recorded: ["ask:github:3"] }) });
    try {
      await app.settle();
      assert.equal(app.state().ask.state, "asked");
      assert.deepEqual(app.api.calls.filter((call) => call.url.endsWith("/redeem")), []);
    } finally { await app.close(); }
  }
});


const queuedRow = (overrides = {}) => ({
  faucet: true, request, address, attempt: "stalled", state: "queued", amount: 5, provider: null, before: [],
  to: "Faucet", memo: "", paid: 0, created: new Date(Date.now() - 30 * 60_000).toISOString(), ...overrides,
});

test("a queued ask whose payment has not arrived is asked again once, by itself", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ rows: [queuedRow()], submit: async () => receipt("redelivering", ["welcome-coin"]) });
  try {
    assert.equal(app.submitted.length, 0, "nothing is asked until the wait is over");
    await app.elapse(0);
    assert.deepEqual(app.submitted, [request]);
    // The faucet had paid: the wallet now waits for that payment's proof.
    assert.equal(app.state().ask.state, "recovering");
    assert.equal(app.state().ask.auto, true);
    assert.equal(app.state().busy, false);
    // Asked once: time passing does not ask again.
    await app.elapse(60 * 60_000);
    assert.equal(app.submitted.length, 1);
    await app.history(received());
    assert.equal(app.state().ask, null, "the recovered payment settles the ask");
    assert.ok(app.state().welcomed);
  } finally { await app.close(); }
});

test("a welcome ask is stalled after three minutes, or twenty while the faucet holds it", () => {
  const now = Date.parse("2026-12-19T12:00:00Z");
  let n = 0;
  const ask = (minutes, overrides = {}) => ({ state: "queued", provider: null, attempt: `stall-${++n}`, request,
    created: new Date(now - minutes * 60_000).toISOString(), ...overrides });
  assert.equal(helpers.WELCOME_STALLED, 20 * 60_000);
  assert.equal(helpers.STALLED, 3 * 60_000);
  // Not asked about, or found lost or paid: three minutes, as any ask.
  assert.equal(helpers.faucetAskStalled(ask(2), now), false);
  assert.equal(helpers.faucetAskStalled(ask(3), now), true);
  const lost = ask(3);
  helpers.noteFaucetAskCheck(lost, "checked");
  assert.equal(helpers.faucetAskStalled(lost, now), true);
  assert.equal(helpers.faucetAskHeld(lost), false);
  // Being asked about, it does not read as stalled meanwhile.
  const checking = ask(5);
  helpers.noteFaucetAskCheck(checking, "checking");
  assert.equal(helpers.faucetAskStalled(checking, now), false);
  assert.equal(helpers.faucetAskHeld(checking), false);
  // Held in the faucet's queue: twenty minutes from when it was asked.
  for (const [minutes, stalled] of [[5, false], [15, false], [20, true]]) {
    const held = ask(minutes);
    helpers.noteFaucetAskCheck(held, "held");
    assert.equal(helpers.faucetAskHeld(held), true);
    assert.equal(helpers.faucetAskStalled(held, now), stalled, `held ${minutes} min`);
  }
  // A sign-in's ask and a claim are not asked about.
  for (const extra of [{ provider: "github" }, { provider: "github", claim: true }]) {
    const signIn = ask(3, extra);
    helpers.noteFaucetAskCheck(signIn, "held");
    assert.equal(helpers.faucetAskStalled(ask(2, extra), now), false);
    assert.equal(helpers.faucetAskStalled(signIn, now), true);
    assert.equal(helpers.faucetAskHeld(signIn), false);
  }
  // The wallet's own retry spent, a welcome is stalled at once, as before.
  assert.equal(helpers.faucetAskStalled(ask(0, { auto: true }), now), true);
  assert.equal(helpers.faucetAskStalled(ask(30, { state: "recovering" }), now), false);
});

test("a welcome the faucet still has queued is held, and asked again after twenty minutes", async () => {
  dom.window.localStorage.clear();
  const app = await harness({ rows: [queuedRow({ attempt: "held-welcome", created: new Date().toISOString() })],
    status: async () => ({ payment_coins: [], queued: true }), submit: async () => receipt("pending") });
  try {
    // Nothing is checked until the three minutes are nearly up.
    assert.deepEqual(app.checked, []);
    assert.ok(app.waiting().some((delay) => delay > helpers.STALLED - helpers.WELCOME_CHECK_AHEAD - 1_000 && delay <= helpers.STALLED - helpers.WELCOME_CHECK_AHEAD));
    await app.elapse(3 * 60_000);
    assert.deepEqual(app.checked, [request], "the faucet is asked once");
    assert.equal(helpers.faucetAskHeld(app.state().ask), true);
    assert.equal(app.submitted.length, 0, "a held welcome is not asked again at three minutes");
    // Asked again, once, at twenty minutes; the faucet is not polled meanwhile.
    await app.elapse(15 * 60_000);
    assert.equal(app.submitted.length, 0);
    assert.ok(app.waiting().some((delay) => delay > 15 * 60_000 && delay <= 20 * 60_000));
    await app.elapse(20 * 60_000);
    assert.equal(app.submitted.length, 1);
    assert.deepEqual([app.state().ask.state, app.state().ask.auto], ["queued", true]);
    assert.deepEqual(app.checked, [request]);
    await app.elapse(60 * 60_000);
    assert.equal(app.submitted.length, 1);
    // A manual retry keeps the mark, so it does not earn another automatic one.
    await app.ask();
    assert.equal(app.submitted.length, 2);
    assert.deepEqual([app.state().ask.state, app.state().ask.auto], ["queued", true]);
    await app.elapse(60 * 60_000);
    assert.equal(app.submitted.length, 2);
    assert.deepEqual(app.checked, [request], "an ask already asked again is not checked");
  } finally { await app.close(); }
  // A payment that arrives first leaves nothing to ask again.
  dom.window.localStorage.clear();
  const paid = await harness({ rows: [queuedRow({ attempt: "held-paid", created: new Date().toISOString() })],
    status: async () => ({ payment_coins: [], queued: true }) });
  try {
    await paid.history(received());
    assert.equal(paid.state().ask, null);
    await paid.elapse(60 * 60_000);
    assert.equal(paid.submitted.length, 0);
  } finally { await paid.close(); }
});

test("a welcome the faucet lost, paid, or cannot say of, is asked again at three minutes", async () => {
  const coin = "ab".repeat(32);
  for (const [name, status] of [
    ["lost", async () => ({ payment_coins: [], queued: false })],
    ["paid", async () => ({ payment_coins: [coin], queued: false })],
    ["paid while queued", async () => ({ payment_coins: [coin], queued: true })],
    ["older faucet", async () => ({ payment_coins: [] })],
    ["unavailable", async () => { throw new Error("Faucet status is unavailable"); }],
  ]) {
    dom.window.localStorage.clear();
    const app = await harness({ rows: [queuedRow({ attempt: `checked-${name}`, created: new Date().toISOString() })],
      status, submit: async () => receipt("pending") });
    try {
      await app.elapse(2 * 60_000);
      assert.equal(app.submitted.length, 0, name);
      await app.elapse(3 * 60_000);
      assert.deepEqual(app.checked, [request], name);
      assert.equal(helpers.faucetAskHeld(app.state().ask), false, name);
      // Its wait is still the three minutes (the clock here stands still).
      assert.ok(app.waiting().some((delay) => delay > 2 * 60_000 && delay <= 3 * 60_000), name);
      await app.elapse(3 * 60_000);
      assert.equal(app.submitted.length, 1, `${name}: asked again at three minutes`);
      assert.equal(app.state().ask.auto, true, name);
    } finally { await app.close(); }
  }
});

test("a welcome found past its three minutes, as after a reload, is checked before it is asked again", async () => {
  dom.window.localStorage.clear();
  let answer;
  const app = await harness({ rows: [queuedRow({ attempt: "reloaded-welcome", created: new Date(Date.now() - 10 * 60_000).toISOString() })],
    status: () => new Promise((resolve) => { answer = resolve; }), submit: async () => receipt("pending") });
  try {
    // The check began as the ask was first shown: it never read as stalled.
    assert.deepEqual(app.checked, [request]);
    assert.equal(helpers.faucetAskStalled(app.state().ask), false);
    await app.elapse(5 * 60_000);
    assert.equal(app.submitted.length, 0, "nothing is asked again while the check is under way");
    await app.settle();
    answer({ payment_coins: [], queued: true });
    await app.settle();
    assert.equal(helpers.faucetAskHeld(app.state().ask), true);
    assert.equal(helpers.faucetAskStalled(app.state().ask), false);
    // Twenty minutes from when it was asked, ten of them gone.
    assert.ok(app.waiting().some((delay) => delay > 9 * 60_000 && delay <= 10 * 60_000));
    await app.elapse(10 * 60_000);
    assert.equal(app.submitted.length, 1);
  } finally { await app.close(); }
});

test("a stalled sign-in's ask is not asked again by itself", async () => {
  dom.window.localStorage.clear();
  // Its receiver is its own: the welcome route would take it for a new wallet.
  const app = await harness({ rows: [queuedRow({ provider: "github", amount: 100, isolated: true })], welcomed: "2026-01-01T00:00:00Z" });
  try {
    await app.elapse(60 * 60_000);
    assert.deepEqual(app.submitted, []);
    assert.deepEqual(app.navigations, [], "no provider is visited");
    const ask = app.state().ask;
    assert.deepEqual([ask.state, ask.provider, ask.amount, ask.auto], ["queued", "github", 100, undefined]);
  } finally { await app.close(); }
});

test("nothing is asked again where the retry route is unavailable, or after the one try failed", async () => {
  dom.window.localStorage.clear();
  const none = await harness({ rows: [queuedRow()], offered: { ...offers, welcome: false } });
  try {
    await none.elapse(60 * 60_000);
    assert.equal(none.submitted.length, 0);
    assert.equal(none.state().ask.state, "queued");
  } finally { await none.close(); }
  dom.window.localStorage.clear();
  const failing = await harness({ rows: [queuedRow()], submit: async () => { throw new Error("offline"); } });
  try {
    await failing.elapse(0);
    assert.equal(failing.submitted.length, 1);
    // It failed, visibly, and is left for the user to retry.
    assert.equal(failing.state().ask.state, "failed");
    await failing.elapse(60 * 60_000);
    assert.equal(failing.submitted.length, 1);
  } finally { await failing.close(); }
});

test("a try that fails before its ask is saved is still the one automatic try", async () => {
  dom.window.localStorage.clear();
  let reads = 0;
  const app = await harness({ rows: [queuedRow()], wallet: { getHistory: async () => { reads += 1; throw new Error("Could not read wallet history"); } } });
  try {
    await app.elapse(0);
    const afterFirst = reads;
    assert.ok(afterFirst > 0, "the try began");
    assert.equal(app.submitted.length, 0);
    assert.equal(app.state().ask.auto, undefined, "the mark was never saved");
    for (let i = 0; i < 3; i += 1) await app.elapse(60 * 60_000);
    assert.equal(reads, afterFirst, "the overdue, unmarked ask is not tried again");
    assert.equal(app.submitted.length, 0);
  } finally { await app.close(); }
});

test("a tab that has not yet seen another tab's automatic try does not make a second", async () => {
  dom.window.localStorage.clear();
  const first = await harness({ rows: [queuedRow()], submit: async () => receipt("pending") });
  const second = await harness({ submit: async () => receipt("pending") });
  try {
    second.holdSync();
    await first.elapse(0);
    assert.equal(first.submitted.length, 1);
    assert.equal(second.state().ask.auto, undefined, "the second tab still renders the unmarked ask");
    await second.elapse(0);
    await second.elapse(60 * 60_000);
    assert.equal(second.submitted.length, 0, "the stored ask is checked under the submission lock");
  } finally { await first.close(); await second.close(); }
});

test("a try that finds another tab submitting is not spent, and is made once that tab is done", async () => {
  dom.window.localStorage.clear();
  const real = locksFor(dom.window.localStorage);
  // This tab does not see the lock as held, as when its busy state lags.
  let denied = 0;
  const unseen = { ...real, forTab: (owner) => { const tab = real.forTab(owner); return { ...tab, query: async () => ({ held: [], pending: [] }),
    // Answered a moment later, as a browser does, so the hook's own busy state is rendered meanwhile.
    request: async (name, options, operation) => { if (options.ifAvailable) await tick(); return tab.request(name, options, (lock) => { if (options.ifAvailable && !lock) denied += 1; return operation(lock); }); } }; } };
  const app = await harness({ rows: [queuedRow()], locks: unseen, submit: async () => receipt("pending") });
  let release;
  const other = real.forTab("other-tab").request(attempts.FAUCET_SUBMISSION_LOCK, { ifAvailable: true },
    () => new Promise((resolve) => { release = resolve; }));
  try {
    await app.elapse(0);
    assert.equal(app.submitted.length, 0, "the other tab holds the submission lock");
    assert.equal(app.state().notice, null, "a try nobody pressed says nothing");
    // Its own busy change does not bring the next look forward.
    for (let i = 0; i < 3; i += 1) await app.elapse(0);
    assert.equal(denied, 1, "the next look waits five seconds");
    assert.deepEqual(app.waiting().filter((delay) => delay < 5_000), []);
    release(); await other;
    await app.elapse(5_000);
    assert.equal(app.submitted.length, 1, "the try is still owed, and made");
    assert.equal(app.state().ask.auto, true);
    await app.elapse(60 * 60_000);
    assert.equal(app.submitted.length, 1);
  } finally { release?.(); await app.close(); }
});

test("a claim uses the address shown for its method and refuses a stale address before saving", async () => {
  const faucet = await harness({ owner: "wallet-prefill" });
  try {
    const github = await faucet.state().onDestination("github");
    const x = await faucet.state().onDestination("x");
    assert.notEqual(github, x);
    assert.equal(faucet.state().asks.length, 0);
    // The faucet page's own claims get an address no ask is paid to.
    const direct = await faucet.state().onDestination("direct");
    assert.ok(![github, x].includes(direct));
    assert.notEqual(await faucet.state().onDestination("direct"), direct);
    assert.equal(faucet.state().asks.length, 0);

    await assert.rejects(faucet.ask({ provider: "github", expectedAddress: x }), /receiving address changed/);
    assert.equal(faucet.navigations.length, 0);
    assert.equal(faucet.state().asks.length, 0);

    await faucet.ask({ provider: "github", expectedAddress: github });
    assert.equal(faucet.navigations.length, 1);
    assert.equal(faucet.state().asks[0].address, github);
  } finally {
    await faucet.close();
  }
});
