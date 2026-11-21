import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { webcrypto } from "node:crypto";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createWalletMetadata } from "../client/src/wallet-metadata.js";
import { restoreAsked, restoreQuestion, restoreSaved } from "../client/src/tips.js";
import { createWalletDriver } from "../client/src/wallet-driver.js";
import { createFaucetActions, createTokenStore } from "../client/src/get-coins.js";
import { createFaucetHistory } from "../client/src/faucet-history.js";
import * as faucetAttempts from "../client/src/faucet-attempts.js";
import * as faucetTab from "../client/src/faucet-tab.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
window.HTMLCanvasElement.prototype.getContext = () => ({ fillRect() {}, fill() {}, drawImage() {} });
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h" }).code;
const tipBatchCode = transformSync(readFileSync(new URL("../client/src/tip-batch.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h" }).code;
const faucetHookCode = transformSync(readFileSync(new URL("../client/src/use-faucet-asks.js", import.meta.url), "utf8"), { format: "cjs" }).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const motionTags = new Map();
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, element(tag));
  return motionTags.get(tag);
} });
const request = (id, memo, amount = 7) => ({ request: id, address: id, memo, amount, paid: 0, created: "2026-11-14T00:00:00.000Z" });
const paymentFailure = (message, outcome = "not-made") => Object.assign(new Error(message), { paymentOutcome: outcome });
const queuedWithAmount = (app, amount) => [...app.host.querySelectorAll('button[aria-label="Queued payment"]')]
  .find(button => button.closest("li")?.textContent.includes(`₿ ${amount}`));

function boundNames(names, view, metadata) {
  names.refused ??= [];
  return Object.fromEntries(Object.entries(names).map(([key, call]) => [key, typeof call !== "function" ? call : async (...args) => {
    if (!view?.owner || view.owner !== metadata.identity || view.epoch !== metadata.epoch) {
      names.refused.push([key, ...args]);
      throw Object.assign(new Error("The wallet changed since this began"), { walletReplaced: true, walletChanged: true });
    }
    return call(...args);
  }]));
}

async function harness({ initiallyActive = null, seed = () => {}, blockReads = false, blockRemovals = false, blockCardReads = false, blockRegistryWrites = false, transact = null, faucet = null, newWallet = false, controlSendTransition = false, controlPaymentLinkTimeout = false, onPaymentLinkWatch = null, names = null, clock = null, stored: shared = null } = {}) {
  // A `stored` map shared with an earlier harness is the same browser
  // reopened, or another tab of it.
  const stored = shared ?? new Map();
  const sessionValues = new Map();
  const tabSession = { getItem: key => sessionValues.get(key) ?? null, setItem: (key, value) => sessionValues.set(key, value), removeItem: key => sessionValues.delete(key) };
  const faucetSubmissions = [], faucetRequests = [], faucetNavigations = [], faucetPages = [];
  let faucetPage;
  let faucetHook, realFaucetHook, heldFaucetLock = false, storedWallet = !newWallet;
  const faucetWaiters = new Set();
  const locks = {
    query: async () => ({ held: heldFaucetLock ? [{ name: faucetAttempts.FAUCET_SUBMISSION_LOCK, mode: "exclusive" }] : [] }),
    async request(name, options, operation) {
      assert.equal(name, faucetAttempts.FAUCET_SUBMISSION_LOCK);
      if (options.ifAvailable) {
        if (heldFaucetLock) return operation(null);
        heldFaucetLock = true;
        try { return await operation({ name }); }
        finally { heldFaucetLock = false; for (const wake of faucetWaiters) wake(); faucetWaiters.clear(); }
      }
      if (heldFaucetLock) await new Promise(resolve => faucetWaiters.add(resolve));
      return operation({ name });
    },
  };
  let readsBlocked = blockReads;
  let removalsBlocked = blockRemovals;
  let cardReadsBlocked = blockCardReads;
  let registryWritesBlocked = blockRegistryWrites;
  let queueWritesBlocked = false;
  let owedWritesBlocked = false;
  let restoreWritesBlocked = false;
  const storage = {
    getItem(key) {
      if (readsBlocked || (cardReadsBlocked && key.includes("glass_contact_card"))) throw new DOMException("Storage read blocked", "SecurityError");
      return stored.get(key) ?? null;
    },
    setItem(key, value) {
      if ((registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) || (queueWritesBlocked && key.includes("glass_queued")) || (owedWritesBlocked && key.includes("glass_x_owed")) || (restoreWritesBlocked && key.includes("glass_x_restore"))) {
        throw new DOMException("Storage write blocked", "QuotaExceededError");
      }
      stored.set(key, value);
    },
    removeItem(key) { if (removalsBlocked) throw new DOMException("Storage removal blocked", "SecurityError"); stored.delete(key); },
  };
  const metadata = createWalletMetadata({ storage, scope: ["app-test"], transact });
  const seeder = createWalletMetadata({ storage: { ...storage, getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value) }, scope: ["app-test"] });
  seed({ stored, metadata: seeder, session: tabSession });
  // Fixtures may contain an unrelated saved namespace; seeding its payload
  // does not declare that it was this browser's last active wallet.
  for (const key of stored.keys()) if (key.startsWith("glass_wallet_metadata:v1:registry:")) stored.delete(key);
  if (initiallyActive) metadata.activate(initiallyActive);
  let finishOpen;
  const opening = new Promise(resolve => { finishOpen = resolve; });
  let issued = 0, faucetIssued = 0;
  const providerRequests = new Map();
  const sentRequests = [];
  const subscriptions = new Set();
  // Hold only the short Send-to-Activity transition. A pending wallet call
  // or payment-link timeout must not determine whether this timer exists.
  const sendTransitions = new Map();
  const paymentLinkTimeouts = new Map();
  const appSetTimeout = (callback, delay, ...args) => {
    if (controlPaymentLinkTimeout && delay === 10 * 60 * 1000) {
      const id = Symbol("Payment link timeout");
      paymentLinkTimeouts.set(id, () => callback(...args));
      return id;
    }
    if (!controlSendTransition || delay !== 450) return setTimeout(callback, delay, ...args);
    const id = Symbol("Send transition");
    sendTransitions.set(id, () => callback(...args));
    return id;
  };
  const appClearTimeout = id => {
    if (!sendTransitions.delete(id) && !paymentLinkTimeouts.delete(id)) clearTimeout(id);
  };
  const wallet = {
    metadata, cleanupMetadata: async () => { metadata.activate(metadata.identity); return metadata.cleanup(); }, DEMO_STARTING_BALANCE: 5, FAUCET: faucet ? "/faucet" : null,
    hasStoredWallet: () => storedWallet, unlockStored: () => opening,
    createWallet: async () => { await opening; return true; },
    takeWallet: async () => { storedWallet = true; return true; },
    // The wallet's side of the claim tokens, as plain strings.
    faucetTokens: {
      owner: async () => "wallet",
      requests: async (issuer, provider, keys) => `ask:${provider}:${keys.length}`,
      finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
    },
    faucetRequest: async ({ provider = null, reuse = null } = {}) => {
      assert.ok(metadata.identity, "faucetRequest needs an active wallet");
      let value = `faucet-${metadata.identity}`;
      if (provider) {
        const key = JSON.stringify([metadata.bind().token, provider]);
        const { transfers } = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
        const cached = providerRequests.get(key) ?? reuse;
        const paid = cached && transfers.some(transfer => transfer.direction === "INCOMING" && transfer.counterparty === cached);
        value = cached && cached !== value && !paid ? cached : `claim-${metadata.identity}-${++faucetIssued}`;
        providerRequests.set(key, value);
      }
      faucetRequests.push(value);
      return value;
    },
    pendingGifts: () => [], isGiftSecret: () => false,
    // No bridge on this network: Activity offers no withdrawal.
    withdrawals: { available: false },
    // A names service (tips to X handles) only where a test gives one. Its
    // calls bound to a wallet (`as`) are refused, as the adapter's are,
    // unless that wallet's identity and session (`epoch`) are current: each
    // refusal is recorded in `names.refused`.
    ...(names ? { names: { available: true, ...names, as: view => boundNames(names, view, metadata) } } : {}),
    getBalance: async () => { metadata.activate(metadata.identity); return { available: 5 }; },
    getHistory: async () => ({ transfers: [], requested: [], publicationFailure: null }),
    backupError: () => null,
    pay: async () => {}, payMany: async () => {}, deliverPending: async () => {},
    subscribeEvents(listener) { subscriptions.add(listener); return () => subscriptions.delete(listener); },
    courier: () => ({ current: "https://courier.test", standard: "https://courier.test", known: [] }),
    createRequest: async (amount, memo) => `request-${metadata.identity}-${++issued}`,
    parseRequest: async request => ({ address: request, courier: "https://courier.test" }),
    takeIssuedRequest: () => `any-${metadata.identity}`,
    contactRequest: async request => request,
    sendRequest: async (to, request) => { sentRequests.push({ to, request }); },
  };
  const tabs = ["Activity", "Request", "Send"].map(label => ({ label, value: label.toLowerCase() }));
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { userAgent: "Test", storage: { persist: async () => false }, ...(faucet ? { locks } : {}) }, localStorage: storage,
    sessionStorage: tabSession, AbortController,
    matchMedia: () => ({ matches: false }), URL, URLSearchParams, setTimeout: appSetTimeout, clearTimeout: appClearTimeout, setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    addEventListener: window.addEventListener.bind(window), removeEventListener: window.removeEventListener.bind(window),
    fetch: async () => ({ json: async () => ({ USD: 100 }) }),
    ResizeObserver: class { observe() {} disconnect() {} },
    // The app's clock, moved on by a test that gives one.
    ...(clock ? { Date: class extends Date { static now() { return clock(); } } } : {}),
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "./rendezvous.js") return {
        post: async () => {},
        watch: (secret, role, receive, signal) => onPaymentLinkWatch?.({ secret, role, receive, signal }),
      };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name.includes("given-gifts")) return { createGivenGiftStore: () => ({ list: () => [], handlesStorageEvent: () => false }) };
      if (name.includes("captcha")) return {
        GATED: true, CAPTCHA: faucet ? "/create" : null, askCreate: async () => null,
        welcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
        retryWelcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
      };
      if (name === "./login.jsx" && newWallet) return { Login: ({ onCreate }) => React.createElement("button", { onClick: () => onCreate() }, "Create new wallet") };
      if (name === "./faucet.jsx") return {
        useFaucetOffers: () => ({ providers: faucet ? ["github"] : [], welcome: Boolean(faucet), amounts: faucet ? { welcome: 5, claim: 100 } : {} }),
        FaucetPane: () => null, faucetLine: () => "", faucetPays: () => "", useFaucetStalled() {},
      };
      if (name === "./use-faucet-asks.js" && faucet) return { useFaucetAsks: args => { faucetHook = realFaucetHook(args); return faucetHook; } };
      if (name === "./use-faucet-asks.js") return { useFaucetAsks: () => ({
        ask: null, welcomed: null, busy: false, coordinationAvailable: false,
        onAsk: async () => {}, notice: null, dismissNotice() {},
      }) };
      if (name === "./use-faucet-tab.js") return { useFaucetTab: props => { faucetPage = props; return { open: () => faucetPages.push(props), error: null, dismiss() {} }; } };
      if (name.includes("metrics")) return { milestone() {} };
      if (name.includes("qr-draw")) return { qrShield: () => ({}), drawQr: (text, size, canvas) => ({ canvas, count: 1 }), drawn: () => true };
      if (name.includes("press-depth")) return {
        PressDepth: ({ children, onClick, disabled, className, type, ...props }) => React.createElement("button", { onClick, disabled, className, type: type ?? "button", "aria-label": props["aria-label"] }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, trailing, readOnly }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, readOnly, onChange: event => onChange?.(event.target.value) }), trailing) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy() {}, status: "" }) };
      if (name.includes("modal")) return { Modal: ({ open, children }) => open ? React.createElement("section", null, children) : null };
      if (name.includes("popover")) return { Popover: ({ open, onOpenChange, trigger, children }) => React.createElement(React.Fragment, null,
        trigger && React.cloneElement(trigger, { onClick: () => onOpenChange(!open) }), open ? React.createElement("section", null, children) : null) };
      if (name.includes("collapsible-banner")) return { CollapsibleBanner: ({ title, description, action, onDismiss, dismissLabel, dismissible = true }) => React.createElement("section", { role: "alert" }, title, description, action,
        dismissible && onDismiss && React.createElement("button", { onClick: onDismiss }, dismissLabel ?? "Dismiss notice")) };
      if (name.includes("segmented-control")) return { SegmentedControl: () => null };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel }) => {
        const [confirmed, setConfirmed] = React.useState(false);
        return React.createElement("button", {
          "aria-label": label,
          "data-confirmed-label": confirmed ? confirmedLabel : undefined,
          onClick: () => { if (onConfirm() !== false) setConfirmed(true); },
        }, confirmed ? confirmedLabel : label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: element("div") };
      if (name === "./shell.jsx") return {
        TABS: tabs, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {},
        WalletFrame: ({ top, foot, children, onSelect }) => React.createElement("main", null, top, children, foot,
          React.createElement("nav", null, tabs.map(tab => React.createElement("button", { key: tab.value, onClick: () => onSelect(tab.value) }, tab.label)))),
        ActivityLayout: ({ top, history }) => React.createElement("section", null, top, history),
        Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`),
        NoTransactions: () => React.createElement("p", null, "No transactions yet"),
        WalletCorners: () => null, BackupWordsButton: () => null, ExplorerLink: () => null, WithdrawButton: () => null,
      };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./tip-batch.jsx") {
        const batchContext = { ...context, module: { exports: {} } };
        vm.runInNewContext(tipBatchCode, batchContext);
        return batchContext.module.exports;
      }
      if (name === "./invites.js") return require("../client/src/invites.js");
      if (name === "./tip-batch.js") return require("../client/src/tip-batch.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./request-history.js") return require("../client/src/request-history.js");
      if (name === "./faucet-history.js") return require("../client/src/faucet-history.js");
      if (name === "./faucet-asks.js") return require("../client/src/faucet-asks.js");
      if (name === "./faucet-attempts.js") return faucetAttempts;
      if (name === "./faucet-tab.js") return faucetTab;
      if (name === "./get-coins.js") return { createFaucetActions, createTokenStore, inspectFaucetPayment: async request => {
        if (!faucet?.inspect) throw new Error("Faucet status unavailable");
        return faucet.inspect(request);
      } };
      if (name === "./use-request-payments.js") return require("../client/src/use-request-payments.js");
      if (name === "./wallet-metadata.js") return require("../client/src/wallet-metadata.js");
      return {};
    },
  };
  if (faucet) {
    const hookContext = { ...context, module: { exports: {} } };
    vm.runInNewContext(faucetHookCode, hookContext);
    realFaucetHook = hookContext.module.exports.useFaucetAsks;
  }
  vm.runInNewContext(code, context);
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  let commits = 0;
  await act(async () => { root.render(React.createElement(React.Profiler, { id: "wallet", onRender: () => { commits++; } }, React.createElement(context.module.exports.App))); await tick(); });
  const app = {
    host, metadata, stored, wallet, commits: () => commits, sentRequests, issued: () => issued,
    faucetSubmissions, faucetRequests, faucetNavigations, faucetPages,
    // The faucet page's bridge: where a sign-in it is handed would open.
    faucetNavigate: url => { faucetNavigations.push(url); }, faucetPage: () => faucetPage, session: tabSession, faucetState: () => faucetHook,
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    card() { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label")?.startsWith("Change the amount or message")); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async activate(identity) { await act(async () => { metadata.activate(identity); finishOpen(); await tick(); }); },
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"], textarea[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // Send's first step: Paste, where the clipboard cannot be read, opens
    // a field to type the request in.
    async payTo(value) { await this.click("Paste"); await this.fill(wallet.withdrawals.available ? "Request or address" : "Payment request", value); await this.click("Done"); },
    pendingSendTransitions: () => sendTransitions.size,
    async finishSendTransition() {
      await act(async () => {
        for (const [id, callback] of [...sendTransitions]) {
          sendTransitions.delete(id);
          callback();
        }
        await tick();
      });
    },
    async expirePaymentLinks() {
      await act(async () => {
        for (const [id, callback] of [...paymentLinkTimeouts]) {
          paymentLinkTimeouts.delete(id);
          callback();
        }
        await tick();
      });
    },
    async emit(event = { type: "balance_update" }, delay = 310) {
      await act(async () => {
        for (const listener of subscriptions) listener(event);
        await new Promise(resolve => setTimeout(resolve, delay));
        await tick();
      });
    },
    recover() { readsBlocked = false; removalsBlocked = false; cardReadsBlocked = false; registryWritesBlocked = false; queueWritesBlocked = false; owedWritesBlocked = false; restoreWritesBlocked = false; },
    blockQueueWrites() { queueWritesBlocked = true; },
    blockRegistryWrites() { registryWritesBlocked = true; },
    blockOwedWrites() { owedWritesBlocked = true; },
    blockRestoreWrites() { restoreWritesBlocked = true; },
    block() { readsBlocked = true; removalsBlocked = true; },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async close() { finishOpen(); await act(async () => { root.unmount(); await tick(); }); host.remove(); },
  };
  return app;
}

test("real App: identity activation hydrates its stored requests and selected QR without overwriting it", async () => {
  const selected = request("selected", "NEW WALLET REQUEST");
  const app = await harness({ seed({ metadata }) {
    metadata.activate("new-wallet");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  try {
    assert.doesNotMatch(app.host.textContent, /NEW WALLET REQUEST/);
    await app.activate("new-wallet");
    assert.match(app.host.textContent, /NEW WALLET REQUEST/);
    assert.equal(app.metadata.getItem("glass_shown_request"), '"selected"');
    await app.click("Request");
    assert.match(app.card().getAttribute("aria-label"), /₿ 7, NEW WALLET REQUEST/);
    assert.equal(app.metadata.getItem("glass_shown_request"), '"selected"');
  } finally { await app.close(); }
});

for (const blockedReads of [false, true]) {
  test(`real App: replacement wallet stays isolated and cleanup recovers after ${blockedReads ? "read and removal" : "removal"} failure`, async () => {
    const old = request("old-owned-request", "OLD WALLET REQUEST", 9);
    const app = await harness({ initiallyActive: "old-wallet", blockRemovals: true, seed({ stored, metadata }) {
      metadata.activate("old-wallet");
      metadata.setItem("glass_requests", JSON.stringify([old]));
      metadata.setItem("glass_contact_card", JSON.stringify({ request: "old-card" }));
      stored.set("glass_requests", JSON.stringify([request("legacy-old-request", "LEGACY OLD REQUEST")]));
      stored.set("glass_contact_card", JSON.stringify({ request: "legacy-old-card" }));
    } });
    let cleanupCalls = 0;
    const cleanupMetadata = app.wallet.cleanupMetadata;
    app.wallet.cleanupMetadata = async () => { cleanupCalls++; return cleanupMetadata(); };
    try {
      assert.match(app.host.textContent, /OLD WALLET REQUEST/);
      if (blockedReads) app.block();
      await app.activate("new-wallet");
      assert.doesNotMatch(app.host.textContent, /OLD WALLET REQUEST|LEGACY OLD REQUEST/);
      assert.match(app.host.textContent, /Could not clear previous wallet data/);
      app.recover();
      await app.emit(); // The next SDK call retries activation under its lock.
      assert.equal(app.metadata.getItem("glass_contact_card"), null);
      await app.click("Request");
      await app.click(app.card());
      await app.click("5");
      await app.click("Show QR");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")).map(row => row.request), ["request-new-wallet-1"]);
      app.metadata.setItem("glass_contact_card", JSON.stringify({ request: "new-card" }));
      await app.click("Activity");
      assert.doesNotMatch(app.host.textContent, /OLD WALLET REQUEST|LEGACY OLD REQUEST/);
      const beforeRetry = cleanupCalls;
      await app.click("Retry clearing");
      assert.equal(cleanupCalls, beforeRetry + 1, "cleanup retries must reenter the SDK's wallet lock");
      assert.doesNotMatch(app.host.textContent, /Could not clear previous wallet data/);
      assert.equal(app.stored.has("glass_requests"), false);
      assert.equal(app.stored.has("glass_contact_card"), false);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")).map(row => row.request), ["request-new-wallet-1"]);
      assert.equal(JSON.parse(app.metadata.getItem("glass_contact_card")).request, "new-card");
    } finally { await app.close(); }
  });
}


test("real App: a delayed Show QR cannot recreate a namespace retired by another tab", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let resumeParse;
  let startParse;
  const parsing = new Promise(resolve => { startParse = resolve; });
  let closed = false;
  try {
    await app.activate("wallet-a");
    app.wallet.parseRequest = async request => {
      startParse();
      return new Promise(resolve => { resumeParse = () => resolve({ address: request, courier: "https://courier.test" }); });
    };
    await app.click("Request"); await app.click(app.card()); await app.click("5"); await app.click("Show QR");
    await parsing;
    const events = [];
    const sharedStorage = {
      get length() { return app.stored.size; },
      key: index => [...app.stored.keys()][index] ?? null,
      getItem: key => app.stored.get(key) ?? null,
      setItem(key, value) { app.stored.set(key, value); events.push(key); },
      removeItem(key) { app.stored.delete(key); events.push(key); },
    };
    const other = createWalletMetadata({ storage: sharedStorage, scope: ["app-test"] });
    other.activate("wallet-a"); other.activate("wallet-b");
    assert.deepEqual(other.cleanup().failures, []);
    const current = request("current-b-request", "CURRENT WALLET B");
    other.setItem("glass_requests", JSON.stringify([current]));
    other.setItem("glass_contact_card", JSON.stringify({ request: "current-b-card" }));
    // These delayed storage events see the completed cleanup, including the
    // removal of the old retirement note in the earlier implementation.
    await app.settle(() => {
      for (const key of events) window.dispatchEvent(new window.StorageEvent("storage", { key }));
    });
    await app.settle(() => resumeParse());
    assert.equal(app.issued(), 1);
    assert.ok(![...app.stored.keys()].some(key => key.includes(',"wallet-a","glass_requests"')),
      "a completed old callback must not recreate the deleted namespace");
    // No later SDK refresh is available to clean up after this stale tab.
    await app.close(); closed = true;
    assert.deepEqual(other.cleanup().failures, []);
    assert.deepEqual(JSON.parse(other.getItem("glass_requests")), [current]);
    assert.equal(JSON.parse(other.getItem("glass_contact_card")).request, "current-b-card");
  } finally { resumeParse?.(); if (!closed) await app.close(); }
});

test("real App: a delayed old-wallet send failure cannot queue data in the replacement wallet", async () => {
  const app = await harness({ initiallyActive: "old-wallet" });
  let rejectPay;
  let started;
  const paying = new Promise(resolve => { started = resolve; });
  app.wallet.pay = async () => {
    started();
    await new Promise((resolve, reject) => { rejectPay = reject; });
  };
  try {
    await app.activate("old-wallet");
    await app.click("Send");
    await app.payTo("payee");
    await app.click("5");
    await app.click("Slide to send");
    await paying;
    await app.activate("new-wallet");
    await app.settle(() => rejectPay(paymentFailure("not in the ledger yet")));
    assert.doesNotMatch(app.host.textContent, /Last payment still landing|Sending .*failed/);
    assert.equal(app.button("Queue"), undefined);
    assert.equal(app.metadata.getItem("glass_queued"), null);
  } finally { rejectPay?.(paymentFailure("test finished")); await app.close(); }
});


test("real App: a recovered populated namespace skips unchanged polls and merges fresh requests", async () => {
  const saved = { ...request("saved-b-request", "EXISTING WALLET B REQUEST"), paid: false };
  const fresh = request("fresh-b-request", "NEW WALLET B REQUEST");
  const queued = { id: "saved-b-queue", address: "saved-payee", amount: 2, created: saved.created };
  let transactions = 0;
  const app = await harness({ initiallyActive: "wallet-a", transact(change) { transactions++; return Promise.resolve().then(change); }, seed({ metadata }) {
    metadata.activate("wallet-b");
    metadata.setItem("glass_requested", JSON.stringify([saved]));
    metadata.setItem("glass_dismissed", JSON.stringify(["dismissed-b-request"]));
    metadata.setItem("glass_queued", JSON.stringify([queued]));
  } });
  try {
    app.block();
    await app.activate("wallet-b");
    assert.doesNotMatch(app.host.textContent, /EXISTING WALLET B REQUEST/);
    app.recover();
    // An unchanged SDK page must still hydrate the saved namespace after
    // the activation read failed; no new request is needed to recover it.
    await app.emit();
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requested")).map(row => row.request), [saved.request]);
    assert.match(app.host.textContent, /EXISTING WALLET B REQUEST/);
    await app.emit(); // Settle hydration before measuring an unchanged poll.
    const before = app.commits();
    transactions = 0;
    await app.emit();
    assert.equal(transactions, 0, "an unchanged poll must not wait behind wallet or courier operations");
    assert.equal(app.commits(), before, "equal saved content should retain the existing React state reference");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requested")), [saved]);
    app.wallet.getHistory = async () => ({ transfers: [], requested: [fresh], publicationFailure: null });
    await app.emit();
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requested")).map(row => row.request), [fresh.request, saved.request]);
    assert.match(app.host.textContent, /EXISTING WALLET B REQUEST/);
    assert.match(app.host.textContent, /NEW WALLET B REQUEST/);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_dismissed")), ["dismissed-b-request"]);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [queued]);
  } finally { await app.close(); }
});

test("real App: a populated namespace is not overwritten while reads fail and retry preserves it", async () => {
  const saved = request("saved-b-request", "EXISTING WALLET B REQUEST");
  const fresh = request("fresh-b-request", "NEW WALLET B REQUEST");
  const original = JSON.stringify([saved]);
  let savedKey;
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored, metadata }) {
    metadata.activate("wallet-b");
    metadata.setItem("glass_requested", original);
    savedKey = [...stored.keys()].find(key => stored.get(key) === original);
  } });
  try {
    app.block();
    await app.activate("wallet-b");
    app.wallet.getHistory = async () => ({ transfers: [], requested: [fresh], publicationFailure: null });
    await app.emit();
    assert.equal(app.stored.get(savedKey), original, "a failed read must never authorize a write from fallback UI state");
    assert.match(app.host.textContent, /Could not save wallet data/);
    app.recover();
    await app.settle(() => app.wallet.cleanupMetadata());
    const failure = [...app.host.querySelectorAll('[role="alert"]')].find(alert => alert.textContent.includes("Could not save wallet data"));
    const retry = [...failure.querySelectorAll("button")].find(button => button.textContent === "Retry saving");
    assert.ok(retry, "save failure must expose a retry");
    await app.click(retry);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requested")).map(row => row.request), [fresh.request, saved.request]);
    assert.match(app.host.textContent, /EXISTING WALLET B REQUEST/);
    assert.match(app.host.textContent, /NEW WALLET B REQUEST/);
    assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
  } finally { await app.close(); }
});


test("real App: a recovered no-op reconciliation restores saved outgoing requests", async () => {
  for (const failure of ["reads", "activation"]) {
    const saved = request("saved-b-outgoing", "SAVED OUTGOING B REQUEST");
    let manager;
    let transactions = 0;
    const driver = createWalletDriver({
      // The SDK retries activation under its lock before running a mutation.
      locked: async change => { transactions++; manager?.activate(manager.identity); return change(); },
      getWallet: () => ({}), publicationRetries: {}, network: {}, couriersUsed: () => [], emitWalletEvent() {},
    });
    const app = await harness({ initiallyActive: failure === "activation" ? "wallet-b" : "wallet-a",
      blockRegistryWrites: failure === "activation", transact: driver.serialized, seed({ metadata }) {
      metadata.activate("wallet-b"); metadata.setItem("glass_requests", JSON.stringify([saved]));
    } });
    manager = app.metadata;
    try {
      if (failure === "reads") app.block();
      await app.activate("wallet-b");
      assert.equal(app.metadata.generation, null, "failed activation leaves the binding unavailable");
      assert.doesNotMatch(app.host.textContent, /SAVED OUTGOING B REQUEST/);
      const retry = () => [...app.host.querySelectorAll('[role="alert"]')]
        .find(alert => alert.textContent.includes("Request history not saved"))?.querySelector("button");
      await app.click(retry());
      assert.ok(retry(), "a retry while storage is broken retains the recovery action");
      app.recover();
      // The history button alone must reactivate its binding and hydrate the
      // unchanged saved list, before any background SDK call or cleanup retry.
      const beforeRetry = transactions;
      await app.click(retry());
      assert.ok(transactions > beforeRetry, "the failed preflight reaches SDK activation");
      assert.notEqual(app.metadata.generation, null);
      assert.doesNotMatch(app.host.textContent, /Request history not saved/);
      assert.match(app.host.textContent, /SAVED OUTGOING B REQUEST/);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [saved]);
      if (app.button("Retry clearing")) await app.click("Retry clearing");
      await app.emit();
      assert.doesNotMatch(app.host.textContent, /Could not clear|Could not save|Request history not saved/);
      await app.emit(); // Settle refresh state after clearing the other failures.
      const commits = app.commits();
      const settledTransactions = transactions;
      await app.emit();
      assert.equal(app.commits(), commits, "an unchanged recovered history must not cause another render");
      assert.equal(transactions, settledTransactions, "healthy no-op refreshes must not join the wallet queue");
    } finally { await app.close(); }
  }
});

for (const existing of [false, true]) {
  test(`real App: an early contact card ${existing ? "reuses its saved address" : "becomes shareable after loading"}`, async () => {
    const saved = { request: "saved-contact-address", name: "Saved name" };
    const app = await harness({ seed({ metadata }) {
      if (existing) { metadata.activate("wallet-a"); metadata.setItem("glass_contact_card", JSON.stringify(saved)); }
    } });
    try {
      await app.click("Request"); await app.click("Contacts"); await app.click("Share my contact");
      assert.equal(app.button("Copy").disabled, true);
      await app.activate("wallet-a");
      assert.equal(app.button("Copy").disabled, false);
      const card = JSON.parse(app.metadata.getItem("glass_contact_card"));
      assert.equal(card.request, existing ? saved.request : "request-wallet-a-1");
      assert.equal(app.issued(), existing ? 0 : 1, "a saved card must be read before issuing an address");
      if (existing) assert.equal(app.host.querySelector('input[aria-label="Your name"]').value, saved.name);
    } finally { await app.close(); }
  });
}

test("real App: finishing initial wallet loading preserves a typed Send draft", async () => {
  const app = await harness();
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  try {
    await app.click("Send");
    await app.payTo("payee-before-loading");
    await app.click("5");
    await app.activate("wallet-a");
    assert.ok(app.button("Change the payment to payee-befo…re-loading"), "the payment typed before loading stays listed");
    assert.match(app.host.textContent, /₿ 5/);
    await app.click("Activity"); await app.click("Send");
    assert.ok(app.button("Change the payment to payee-befo…re-loading"), "the initial draft also survives reopening Send");
    await app.click("Slide to send");
    assert.deepEqual(paid, [{ to: "payee-before-loading", amount: 5 }]);
  } finally { await app.close(); }
});

test("real App: returning to Send preserves the current wallet's scheduled payments", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Add another payment");
    await app.payTo("bob"); await app.click("3");
    await app.click("Activity"); await app.click("Send");
    assert.ok(app.button("Change the payment to alice…alice"));
    assert.ok(app.button("Change the payment to bob…bob"));
    await app.click("Slide to send 2 payments");
    assert.deepEqual(paid, [[{ to: "alice", amount: 2 }, { to: "bob", amount: 3 }]]);
  } finally { await app.close(); }
});

test("real App: entering a pasted list preserves review across tabs and sends once through payMany", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.pay = async () => assert.fail("expected a batch");
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  app.wallet.parseRequest = async request => ({ address: request, amount: request === "alice" ? 2 : null });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.payTo("scsv:alice\nbob");
    await app.click("Activity");
    await app.click("Send");
    assert.match(app.host.textContent, /Enter amount/);
    assert.equal(paid.length, 0);
    await app.click("3");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(paid, [[{ to: "alice", amount: 2 }, { to: "bob", amount: 3 }]]);
  } finally { await app.close(); }
});

for (const kind of ["single payment", "batch", "withdrawal", "payment link"]) {
  test(`real App: accepting a ${kind} leaves Send before its background operation finishes`, async () => {
    let watch;
    const app = await harness({
      initiallyActive: "wallet-a", controlSendTransition: true,
      onPaymentLinkWatch: value => { watch = value; },
    });
    let release;
    const waiting = new Promise(resolve => { release = resolve; });
    let started = false, finished = false;
    const operation = async () => { started = true; await waiting; finished = true; };
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = operation;
    if (kind === "withdrawal") Object.assign(app.wallet.withdrawals, {
      available: true, isAddress: async value => value === "bitcoin-destination",
      owner: async () => "wallet-a", states: async () => [], list: async () => [],
      status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
      withdraw: operation,
    });
    const label = kind === "withdrawal" ? "Slide to withdraw" : kind === "batch" ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send");
      await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : kind === "payment link" ? "https://wallet.test/?pay-link#waiting-request" : "alice");
      await app.click("2");
      if (kind === "batch") {
        await app.click("Add another payment"); await app.payTo("bob"); await app.click("3");
      }
      await app.click(label);
      assert.equal(finished, false);
      assert.equal(started, kind !== "payment link", "a link can be accepted before its request arrives");
      assert.equal(app.pendingSendTransitions(), 1, "handoff schedules Activity without awaiting the wallet");
      assert.equal(app.button(label).dataset.confirmedLabel, "Sending", "handoff does not claim the payment is sent");
      await app.finishSendTransition();
      assert.equal(Boolean(app.button(label)), false, "the pad closes while the operation remains pending");
      assert.match(app.host.textContent, /No transactions yet/);
      assert.equal(finished, false);
      if (kind === "payment link") {
        assert.ok(watch);
        assert.equal(watch.signal.aborted, false, "leaving Send must preserve App's payment-link wait");
        await app.settle(() => watch.receive({ type: "request", request: "arrived-after-send-closed" }));
        assert.equal(started, true, "App starts the payment when the request arrives after Send closed");
      }
      await app.settle(() => release());
      assert.equal(finished, true, "App continues owning the operation after the pad unmounts");
    } finally {
      await app.settle(() => { watch?.receive({ type: "request", request: "cleanup-request" }); release(); });
      await app.close();
    }
  });
}

test("real App: retrying a payment link whose request had arrived pays that request without another wait", async () => {
  const source = "https://wallet.test/?pay-link#answered";
  const watches = [], paid = [];
  let refusing = true;
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, onPaymentLinkWatch: watch => watches.push(watch) });
  app.wallet.getBalance = async () => ({ available: 20 });
  app.wallet.pay = async (to, amount) => {
    if (refusing) throw paymentFailure("The publisher refused this payment");
    paid.push({ to, amount });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo(source); await app.click("5");
    await app.settle(() => watches[0].receive({ type: "request", request: "arrived-invoice" }));
    await app.click("Slide to send"); await app.click("Activity");
    assert.match(app.host.textContent, /The publisher refused this payment/);
    refusing = false;
    await app.click("Retry");
    assert.equal(watches.length, 1, "the request already read is not waited for again");
    assert.match(app.host.textContent, /₿ 5/, "Retry keeps the amount");
    await app.click("Add another payment");
    assert.match(app.host.textContent, /A payment link is paid on its own/, "the retried request is still a payment link's");
    await app.click("Slide to send"); await app.finishSendTransition();
    assert.deepEqual(paid, [{ to: "arrived-invoice", amount: 5 }]);
  } finally { await app.close(); }
});

test("real App: retrying a payment link that expired after handoff starts a fresh wait and pays once", async () => {
  const source = "https://wallet.test/?pay-link#late%2Frequest%20secret";
  const watches = [], parsed = [], paid = [];
  const app = await harness({
    initiallyActive: "wallet-a", controlSendTransition: true, controlPaymentLinkTimeout: true,
    onPaymentLinkWatch: watch => watches.push(watch),
  });
  app.wallet.parseRequest = async value => {
    parsed.push(value);
    assert.equal(typeof value, "string");
    assert.notEqual(value, "[object Promise]");
    return { address: value, courier: "https://courier.test" };
  };
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo(source); await app.click("5");
    assert.equal(watches.length, 1);
    await app.click("Slide to send"); await app.finishSendTransition();
    assert.equal(Boolean(app.button("Slide to send")), false, "Activity opens before the payee answers");
    assert.deepEqual(paid, []);
    await app.expirePaymentLinks();
    assert.match(app.host.textContent, /The payee has not answered this payment link/);
    assert.equal(watches[0].signal.aborted, true);
    await app.click("Retry");
    assert.equal(watches.length, 2, "Retry reads the original link rather than its expired promise");
    assert.deepEqual(watches.map(watch => watch.secret), ["late/request secret", "late/request secret"], "the encoded original URL identifies the same rendezvous on retry");
    assert.equal(watches[1].signal.aborted, false);
    assert.match(app.host.textContent, /₿ 5/, "Retry preserves the amount confirmed before handoff");
    assert.equal(parsed.includes("[object Promise]"), false);
    await app.settle(() => watches[1].receive({ type: "request", request: "arrived-invoice" }));
    await app.click("Slide to send"); await app.finishSendTransition();
    assert.deepEqual(paid, [{ to: "arrived-invoice", amount: 5 }]);
    assert.equal(Boolean(app.button("Queued payment")), false);
    assert.doesNotMatch(app.host.textContent, /\[object Promise\]/);
  } finally { await app.expirePaymentLinks(); await app.close(); }
});

for (const kind of ["single payment", "batch", "withdrawal"]) {
  test(`real App: an early ${kind} failure keeps its reason on the pad without confirming Sent`, async () => {
    const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
    const reason = `The ${kind} could not be started`;
    const fail = async () => { throw paymentFailure(reason); };
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = fail;
    if (kind === "withdrawal") Object.assign(app.wallet.withdrawals, {
      available: true, isAddress: async value => value === "bitcoin-destination",
      owner: async () => "wallet-a", states: async () => [], list: async () => [],
      status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
      withdraw: fail,
    });
    const label = kind === "withdrawal" ? "Slide to withdraw" : kind === "batch" ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send");
      await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : "alice"); await app.click("2");
      if (kind === "batch") {
        await app.click("Add another payment"); await app.payTo("bob"); await app.click("3");
      }
      await app.click(label);
      assert.ok([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes(reason)),
        "the failure reason must appear on the pad without opening Activity");
      assert.ok(app.button(label), "the rejected attempt leaves the pad open for correction");
      assert.equal(app.button(label).dataset.confirmedLabel, undefined, "a rejected attempt resets confirmation");
      assert.equal(Boolean(app.host.querySelector('[data-confirmed-label="Sent"]')), false);
      assert.equal(app.pendingSendTransitions(), 0, "known no-payment failures cancel the transition");
      await app.finishSendTransition();
      assert.ok(app.button(label));
      await app.click("Activity");
      assert.match(app.host.textContent, new RegExp(reason), "Activity also retains the operation's error");
    } finally { await app.close(); }
  });
}

test("real App: a payment failure after the handoff transition remains visible on Activity", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  let reject;
  const paying = new Promise((_, fail) => { reject = fail; });
  app.wallet.pay = () => paying;
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Slide to send"); await app.finishSendTransition();
    assert.equal(Boolean(app.button("Slide to send")), false, "the handoff closes the pad before the reply");
    await app.settle(() => reject(paymentFailure("The publisher could not be reached")));
    assert.match(app.host.textContent, /The publisher could not be reached/);
    assert.equal(Boolean(app.button("Slide to send")), false, "late failure reporting must not reopen the departed pad");
  } finally {
    await app.settle(() => reject(paymentFailure("cleanup")));
    await app.close();
  }
});

for (const batch of [false, true]) {
  test(`real App: an unknown ${batch ? "batch" : "single payment"} outcome does not report a known no-payment failure`, async () => {
    const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
    let attempts = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = async () => {
      attempts++;
      throw paymentFailure("The publisher's answer was lost", "unknown");
    };
    const label = batch ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
      if (batch) {
        await app.click("Add another payment"); await app.payTo("bob"); await app.click("3");
      }
      await app.click(label);
      assert.equal(attempts, 1);
      assert.equal(app.button(label).dataset.confirmedLabel, "Sending", "an unknown outcome must not reset confirmation for another attempt");
      assert.equal(app.pendingSendTransitions(), 1, "the transition continues while Activity reports the uncertain result");
      assert.equal([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes("The publisher's answer was lost")), false,
        "an uncertain attempt cannot establish an inline no-payment rejection");
      await app.finishSendTransition();
      assert.equal(Boolean(app.button(label)), false);
      assert.match(app.host.textContent, /The publisher's answer was lost/, "Activity still reports the operation's failure");
      assert.equal(attempts, 1, "showing the uncertain result cannot make another payment");
    } finally { await app.close(); }
  });
}

for (const replacement of ["identity", "generation"]) {
  for (const leaveSend of [false, true]) {
    test(`real App: replacing the wallet ${replacement} clears its Send draft ${leaveSend ? "after leaving Send" : "while Send is open"}`, async () => {
      const app = await harness({ initiallyActive: "wallet-a" });
      try {
        await app.activate("wallet-a");
        await app.click("Send"); await app.payTo("old-payee"); await app.click("5");
        if (leaveSend) await app.click("Activity");
        if (replacement === "generation") {
          const other = createWalletMetadata({ scope: ["app-test"], storage: {
            getItem: key => app.stored.get(key) ?? null,
            setItem: (key, value) => app.stored.set(key, value),
            removeItem: key => app.stored.delete(key),
          } });
          other.activate("wallet-a"); other.activate("wallet-b"); other.activate("wallet-a");
        }
        await app.activate(replacement === "identity" ? "wallet-b" : "wallet-a");
        await app.click("Send");
        assert.equal(Boolean(app.button("Change the payment to old-payee…old-payee")), false, "the previous wallet lifetime's payment must not be restored");
        assert.equal(Boolean(app.button("Slide to send")), false, "the replacement starts by choosing a payee");
        assert.ok(app.button("Scan"));
        assert.ok(app.button("Paste"));
        assert.ok(app.button("Gift"));
      } finally { await app.close(); }
    });
  }
}

test("real App: finishing initial wallet loading preserves a typed Request draft", async () => {
  const app = await harness();
  try {
    await app.click("Request"); await app.click(app.card());
    await app.fill("Message", "typed before loading"); await app.click("7");
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('textarea[aria-label="Message"]').value, "typed before loading");
    assert.match(app.host.textContent, /₿ 7/);
    assert.equal(app.issued(), 0);
  } finally { await app.close(); }
});

test("real App: Show QR tapped before initial activation saves once through the active namespace", async () => {
  const app = await harness();
  try {
    await app.click("Request"); await app.click(app.card());
    await app.fill("Message", "early QR"); await app.click("9"); await app.click("Show QR");
    assert.equal(app.issued(), 0, "loading must not issue through an inactive history binding");
    await app.activate("wallet-a");
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].amount, 9);
    assert.equal(rows[0].memo, "early QR");
    assert.equal(app.issued(), 1);
    assert.match(app.card().getAttribute("aria-label"), /₿ 9, early QR/);
    assert.equal(app.button("Copy").disabled, false);
  } finally { await app.close(); }
});

test("real App: a request is named only by the address it pays, never by its signer", async () => {
  const bea = "b".repeat(64), other = "c".repeat(64);
  const own = { ...request("from-bea", "OWN ADDRESS"), address: bea, paid: false };
  const forged = { ...request("forged", "FORGED"), address: other, signer: "bea-key", paid: false };
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored, metadata }) {
    stored.set("glass_contacts", JSON.stringify({ [bea]: { name: "Bea", request: "bea-request", key: "bea-key" } }));
    metadata.activate("wallet-a");
    metadata.setItem("glass_requested", JSON.stringify([own, forged]));
  } });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Bea requests ₿[^]*OWN ADDRESS/);
    assert.match(app.host.textContent, new RegExp(`${other.slice(0, 10)}…${other.slice(-10)} requests`));
    assert.equal(app.host.textContent.match(/Bea requests/g).length, 1);
  } finally { await app.close(); }
});

// A direct tip's label is its payment's own (web/README.md, Tips): paying
// a handle's new wallet, which forgets the bundle kept for its old one,
// leaves the earlier tip reading "Tip to @dave".
test("real App: an earlier tip to @dave keeps its label after paying @dave's new wallet", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  const calls = [];
  let changed = true;
  const names = {
    resolve: async handle => {
      calls.push(["resolve", handle]);
      if (changed) throw Object.assign(new Error("changed"), { namesCode: "key_changed" });
      return { registered: true, handle, address: "b".repeat(64) };
    },
    forget: async handle => { calls.push(["forget", handle]); changed = false; return true; },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  // The wallet's history, as GlassWallet.history gives it: a tip to @dave's
  // old wallet, paid before @dave linked another.
  app.wallet.getHistory = async () => activityHistory({ history: [{
    id: 0, direction: "sent", amount: 5, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
    status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000, tip: "dave",
  }], receipt: false, incoming: [], requests: [] });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Tip to @dave/);
    await app.click("Send");
    await app.click("Paste"); await app.fill("Request or @handle", "@dave"); await app.click("Done");
    assert.match(app.host.textContent, /@dave's wallet changed since you last tipped them/);
    await app.click("Pay @dave's new wallet");
    assert.deepEqual(calls, [["resolve", "dave"], ["forget", "dave"], ["resolve", "dave"]]);
    assert.match(app.host.textContent, /Their wallet/);
    await app.click("Activity"); await app.emit();
    assert.match(app.host.textContent, /Tip to @dave/);
    assert.equal(app.button("Sent"), undefined, "the row does not read Sent");
    assert.doesNotMatch(app.host.textContent, /(^|[^@\w])Sent(?!\w)/);
  } finally { await app.close(); }
});

// A tip goes by the route the pad showed (web/README.md, Tips): one
// confirmed for escrow, refused because @erin linked a wallet in between,
// sends nothing; the pad reads the handle again, amount kept, and the next
// slide tips the wallet now shown.
test("real App: a tip confirmed for escrow is checked again once the handle's route changed", async () => {
  const calls = [];
  let linked = false;
  const names = {
    resolve: async handle => {
      calls.push(["resolve", handle]);
      return linked ? { registered: true, handle, address: "e".repeat(64) } : { registered: false, handle, address: null };
    },
    tip: async (handle, amount, { route, address }) => {
      calls.push(["tip", handle, amount, route, address]);
      if (route === "registered") return;
      linked = true;
      throw Object.assign(new Error("changed"), { namesCode: "route_changed", paymentOutcome: "not-made" });
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Paste"); await app.fill("Request or @handle", "@erin"); await app.click("Done");
    assert.match(app.host.textContent, /@erin has no wallet yet/);
    await app.click("4");
    await app.click("Slide to tip @erin");
    assert.deepEqual(calls, [["resolve", "erin"], ["tip", "erin", 4, "escrow", null], ["resolve", "erin"]], "the handle is read afresh");
    assert.equal(app.pendingSendTransitions(), 0, "the pad stays open");
    const alert = app.host.querySelector('[role="alert"]');
    assert.match(alert?.textContent ?? "", /@erin's tip route changed\. Nothing was sent\./);
    assert.match(app.host.textContent, /Their wallet · /);
    assert.doesNotMatch(app.host.textContent, /@erin has no wallet yet/);
    assert.match(app.host.textContent, /₿ 4/, "the amount typed is kept");
    await app.click("Slide to tip @erin");
    assert.deepEqual(calls.at(-1), ["tip", "erin", 4, "registered", "e".repeat(64)], "the second slide pays the route shown");
    await app.finishSendTransition();
    assert.equal(app.button("Slide to tip @erin"), undefined);
  } finally { await app.close(); }
});

test("real App: a pasted tip list needs a fresh review after a route change and recovers after reload", async () => {
  let saved = null, paymentIds = [], sent = 0, sends = 0, linked = false, readFails = false;
  const names = {
    batchAvailable: true,
    resolve: async (handle) => handle === "alice" || (handle === "bob" && linked)
      ? { handle, registered: true, address: (handle === "alice" ? "a" : "b").repeat(64) }
      : { handle, registered: false, address: null },
    batchLimits: async () => ({ balance: 100, escrows: 3 }),
    loadTipBatch: async () => {
      if (readFails) throw new Error("storage unavailable until reload");
      return {
        draft: saved, ids: paymentIds,
        delivery: [
          { payment: { proof_delivered: true } },
          { payment: { handoff_delivered: true } },
          { escrow: { status: "waiting", handle: "carol" } },
        ],
      };
    },
    saveTipBatch: async (draft) => { assert.equal(saved, null); saved = draft; },
    clearTipBatch: async (id) => { assert.equal(saved.id, id); saved = null; },
    sendTipBatch: async (draft) => {
      sends++;
      assert.equal(saved, draft, "save the confirmed intent before invoking payment");
      assert.deepEqual(Array.from(draft.recipients, (r) => r.handle), ["alice", "bob", "carol"]);
      if (!linked) {
        linked = true;
        throw Object.assign(new Error("changed"), { namesCode: "route_changed", tipHandle: "bob", paymentOutcome: "not-made" });
      }
      assert.equal(draft.recipients[1].route, "registered");
      paymentIds = [10, 11, 12];
      sent += 3;
      readFails = true;
      // The browser wrapper cannot establish the result in this turn.
      throw Object.assign(new Error("response unavailable"), { paymentOutcome: "unknown" });
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const openBatch = async (app) => {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Tip on X");
    await app.click("Paste a list");
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await openBatch(app);
    await app.fill("X handles", "@Alice, @BOB\n@alice @carol @@invalid");
    await app.fill("Sats per person", "7");
    assert.match(app.host.textContent, /invalid entries.*@@invalid/);
    assert.equal(app.button("Review tips").disabled, true);
    await app.fill("X handles", "@Alice, @BOB\n@alice @carol");
    await app.click("Review tips");
    assert.match(app.host.textContent, /3 recipients · 21 sats total/);
    assert.match(app.host.textContent, /1 direct · 2 claimable/);
    assert.equal(sends, 0);
    await app.click("Send tips");
    assert.match(app.host.textContent, /@bob's tip route changed/);
    assert.equal(app.button("Resume send").disabled, true);
    assert.equal(sent, 0);
    await app.click("Edit and review");
    await app.click("Review tips");
    assert.match(app.host.textContent, /2 direct · 1 claimable/);
    await app.click("Send tips");
    assert.match(app.host.textContent, /Resume this list to recover their payment status/);
  } finally { await app.close(); }

  readFails = false;
  const reopened = await harness({ initiallyActive: "wallet-a", names });
  try {
    await openBatch(reopened);
    assert.match(reopened.host.textContent, /The wallet created all 3 tips/);
    assert.match(reopened.host.textContent, /Proof delivered/);
    assert.match(reopened.host.textContent, /Pending handoff delivered/);
    assert.match(reopened.host.textContent, /Waiting for @carol to claim/);
    assert.equal(reopened.button("Resume send"), undefined);
    await reopened.click("Refresh delivery");
    assert.equal(sends, 2);
    assert.equal(sent, 3);
  } finally { await reopened.close(); }
});

// X profiles (web/README.md, Tips to X handles): the profile of a handle
// tipped is kept in the wallet the tip was read for, display only, and
// Activity shows its picture with the X mark.
test("real App: a tipped handle's X profile is kept in its own wallet and pictured in Activity", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  const names = {
    resolve: async handle => ({ registered: false, handle, address: null }),
    tip: async () => {},
    refresh: async () => [], list: async () => ({ tips: [] }),
    profile: async handle => ({ state: "found", handle: "Erin_X", name: "Erin", picture: `https://names.test/profile/${handle}/picture` }),
    pictureUrl: handle => `https://names.test/profile/${handle}/picture`,
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Paste"); await app.fill("Request or @handle", "@erin_x"); await app.click("Done");
    assert.match(app.host.textContent, /@Erin_X/);
    await app.click("4");
    await app.click("Slide to tip @Erin_X");
    await app.finishSendTransition();
    await act(async () => { await tick(); await tick(); });
    const kept = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_profiles")));
    assert.deepEqual(Object.keys(kept), ["erin_x"]);
    assert.equal(kept.erin_x.name, "Erin");
    assert.equal(kept.erin_x.picture, true);

    app.wallet.getHistory = async () => activityHistory({ history: [{
      id: 0, direction: "sent", amount: 4, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
      status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000, tip: "erin_x",
    }], receipt: false, incoming: [], requests: [] });
    await app.click("Activity"); await app.emit();
    assert.match(app.host.textContent, /Tip to @erin_x/);
    const row = [...app.host.querySelectorAll("li")].find(li => /Tip to @erin_x/.test(li.textContent));
    assert.equal(row?.querySelector("img")?.getAttribute("src"), "https://names.test/profile/erin_x/picture");

    // Another wallet keeps no profile of this one's.
    await app.activate("wallet-b");
    assert.equal(app.stored.get(metadataKey("wallet-b", "glass_x_profiles")), undefined);
    assert.equal(app.metadata.getItem("glass_x_profiles"), null);
  } finally { await app.close(); }
});

// A tip's profile is kept only once the wallet made the payment: one the
// wallet reports unpaid leaves no suggestion behind.
test("real App: a tip that failed unpaid keeps no X profile", async () => {
  const names = {
    resolve: async handle => ({ registered: false, handle, address: null }),
    tip: async () => { throw Object.assign(new Error("Insufficient balance"), { paymentOutcome: "not-made" }); },
    refresh: async () => [], list: async () => ({ tips: [] }),
    profile: async handle => ({ state: "found", handle: "Erin_X", name: "Erin", picture: `https://names.test/profile/${handle}/picture` }),
    pictureUrl: handle => `https://names.test/profile/${handle}/picture`,
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Paste"); await app.fill("Request or @handle", "@erin_x"); await app.click("Done");
    await app.click("4");
    await app.click("Slide to tip @Erin_X");
    await act(async () => { await tick(); await tick(); });
    if (app.pendingSendTransitions()) await app.finishSendTransition();
    await act(async () => { await tick(); await tick(); });
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_profiles")), undefined, "no payment, no profile kept");
  } finally { await app.close(); }
});

test("real App: naming a payee in Activity refuses a name another contact has", async () => {
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ alice: { name: "Alice", request: "alice-card" } }));
  } });
  app.wallet.getHistory = async () => ({ transfers: [{
    id: "to-mallory", coin: "d".repeat(64), direction: "OUTGOING", counterparty: "mallory",
    status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
  }], requested: [], publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.click("Sent");
    await app.fill("Name", " alice "); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts")).mallory, undefined);
    await app.fill("Name", "Mallory"); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts")).mallory.name, "Mallory");
  } finally { await app.close(); }
});

for (const faucet of [null, {}]) {
  test(`real App: Activity ignores retired Faucet names ${faucet ? "after its faucet address loads" : "without a configured faucet"}`, async () => {
    const app = await harness({ faucet, initiallyActive: "wallet-a", seed({ stored }) {
      stored.set("glass_contacts", JSON.stringify({
        retired: { name: "Alice", faucet: true },
        "faucet-wallet-a": { name: "Wallet faucet", faucet: true },
        bob: { name: "Bob", request: "bob-card" },
      }));
    } });
    app.wallet.getHistory = async () => ({ transfers: [{
      id: "to-alice", coin: "d".repeat(64), direction: "OUTGOING", counterparty: "alice-current",
      status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], publicationFailure: null });
    try {
      await app.activate("wallet-a"); await app.emit();
      if (faucet) assert.equal(app.faucetState().address, "faucet-wallet-a");
      await app.click("Sent");
      for (const name of [" bOB ", ...(faucet ? [" wallet faucet "] : [])]) {
        await app.fill("Name", name); await app.click("Save");
        assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-current"], undefined,
          "ordinary contacts and the current Faucet still reserve their names");
      }
      await app.fill("Name", "Alice"); await app.click("Save");
      const contacts = JSON.parse(app.stored.get("glass_contacts"));
      assert.equal(contacts["alice-current"]?.name, "Alice");
      assert.deepEqual(contacts.retired, { name: "Alice", faucet: true }, "the retired history label stays stored");
      assert.equal(app.host.querySelector('input[aria-label="Name"]'), null);
    } finally { await app.close(); }
  });
}

test("real App: Activity keeps the name of a retired Faucet label it shows", async () => {
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ retired: { name: "Alice", faucet: true } }));
  } });
  const row = (id, direction, counterparty) => ({
    id, coin: id[0].repeat(64), direction, counterparty, status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
  });
  app.wallet.getHistory = async () => ({
    transfers: [row("d-to-alice", "OUTGOING", "alice-current"), row("e-from-retired", "INCOMING", "retired")],
    requested: [], publicationFailure: null,
  });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Sent"); await app.fill("Name", "Alice"); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-current"], undefined);
    assert.ok(app.host.querySelector('input[aria-label="Name"]'));
  } finally { await app.close(); }
});

test("real App faucet: Activity protects stored names until its faucet address loads", async () => {
  const app = await harness({ faucet: {}, initiallyActive: "wallet-a", seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ retired: { name: "Alice", faucet: true } }));
  } });
  let finishAddress;
  app.wallet.faucetRequest = () => new Promise(resolve => { finishAddress = resolve; });
  app.wallet.getHistory = async () => ({ transfers: [{
    id: "to-alice", coin: "d".repeat(64), direction: "OUTGOING", counterparty: "alice-current",
    status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
  }], requested: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(app.faucetState().address, null);
    await app.click("Sent"); await app.fill("Name", "Alice"); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-current"], undefined);
    assert.ok(app.host.querySelector('input[aria-label="Name"]'));
    await app.settle(() => finishAddress("faucet-wallet-a"));
    assert.equal(app.faucetState().address, "faucet-wallet-a");
    await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-current"]?.name, "Alice");
  } finally { await app.close(); }
});

test("real App: paying another request for a contact's address keeps the contact's saved request", async () => {
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ alice: { name: "Alice", request: "alice-card" } }));
  } });
  app.wallet.parseRequest = async request => ({ address: request === "forged" ? "alice" : request, courier: "https://courier.test" });
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("forged"); await app.click("5"); await app.click("Slide to send");
    await app.click("Send"); await app.payTo("carol"); await app.click("5"); await app.click("Slide to send");
    const contacts = JSON.parse(app.stored.get("glass_contacts"));
    assert.equal(contacts.alice.request, "alice-card");
    assert.equal(contacts.carol.request, "carol");
  } finally { await app.close(); }
});

test("real App: Ask tapped before initial activation records and sends the request once", async () => {
  const app = await harness({ seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ alice: { name: "Alice", request: "alice-request" } }));
  } });
  try {
    await app.click("Request"); await app.click("Contacts"); await app.click("Ask Alice");
    await app.fill("Message", "early ask"); await app.click("5"); await app.click("Ask Alice");
    assert.equal(app.issued(), 0);
    assert.deepEqual(app.sentRequests, []);
    await app.activate("wallet-a");
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].to, "Alice");
    assert.equal(rows[0].amount, 5);
    assert.equal(rows[0].memo, "early ask");
    assert.equal(rows[0].delivery, "sent");
    assert.equal(app.issued(), 1);
    assert.deepEqual(app.sentRequests, [{ to: "alice-request", request: rows[0].request }]);
    assert.match(app.host.textContent, /Asked/);
  } finally { await app.close(); }
});


test("real App: background save failures preserve Queue and stay dismissed until recovery", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pay = async () => { throw paymentFailure("not in the ledger yet"); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("payee"); await app.click("5"); await app.click("Slide to send");
    await app.click("Activity");
    assert.ok(app.button("Queue"), `a failed send must offer Queue before storage fails: ${app.host.textContent}`);
    app.block();
    await app.emit(); await app.emit();
    assert.ok(app.button("Queue"), "background save errors must not replace send recovery");
    assert.match(app.host.textContent, /Last payment still landing/);
    assert.match(app.host.textContent, /Could not save wallet data/);
    // Queue needs a fresh baseline before it can consume the draft. A
    // failed read keeps its retry separate from background save errors.
    const queueOffer = app.button("Queue");
    await app.settle(() => { queueOffer.click(); queueOffer.click(); });
    await app.emit();
    const errors = [...app.host.querySelectorAll('[role="alert"]')].filter(alert => alert.textContent.includes("Could not save wallet data"));
    assert.equal(errors.length, 1, "the queue read failure does not pretend a mutation was attempted");
    assert.match(app.host.textContent, /Could not read queued payments/);
    const queueRetry = app.button("Retry queueing");
    app.recover();
    await app.settle(() => { queueRetry.click(); queueRetry.click(); });
    const queued = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.equal(queued.length, 1);
    assert.equal(queued[0].address, "payee");
    assert.equal(queued[0].amount, 5);
    // The queued intent is saved; its separate background failure can be
    // dismissed while storage remains broken, until a successful refresh.
    app.block();
    await app.click("Dismiss save error");
    await app.emit(); await app.emit();
    assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    app.recover(); await app.emit();
    assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    app.block(); await app.emit();
    assert.match(app.host.textContent, /Could not save wallet data/, "a new failure after recovery is reported");
  } finally { await app.close(); }
});


test("real App: repeated failed dismissals share a dismissible retry and save once", async () => {
  const received = { ...request("received-one", "DISMISS ME"), paid: false };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requested", JSON.stringify([received]));
  } });
  const failures = () => [...app.host.querySelectorAll('[role="alert"]')].filter(alert => alert.textContent.includes("Could not save wallet data"));
  try {
    await app.activate("wallet-a");
    app.block();
    for (let i = 0; i < 3; i++) await app.click("Dismiss this request");
    assert.equal(failures().length, 1, "one failed intent must not accumulate banners");
    await app.click("Dismiss save error");
    assert.equal(failures().length, 0);
    assert.match(app.host.textContent, /DISMISS ME/, "dismissing the error does not pretend the request was saved");
    await app.click("Dismiss this request");
    assert.equal(failures().length, 1, "an explicit new attempt can show its failure again");
    const retry = [...failures()[0].querySelectorAll("button")].find(button => button.textContent === "Retry saving");
    app.recover();
    await app.settle(() => { retry.click(); retry.click(); });
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_dismissed")), [received.request]);
    assert.doesNotMatch(app.host.textContent, /DISMISS ME|Could not save wallet data/);
  } finally { await app.close(); }
});


test("real App: cleanup hydration does not restore the replaced wallet's cached balance", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let finishBalance;
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Balance 5/);
    app.wallet.getBalance = () => new Promise(resolve => { finishBalance = resolve; });
    await app.activate("wallet-b");
    assert.doesNotMatch(app.host.textContent, /Balance 5/);
  } finally {
    finishBalance?.({ available: 0 });
    await app.close();
  }
});


test("real App: a restored same-identity generation resets the old contact view and saves again", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request"); await app.click("Contacts"); await app.click("Share my contact");
    await app.fill("Your name", "First A");
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a"); other.activate("wallet-b"); other.activate("wallet-a");
    other.setItem("glass_contact_card", JSON.stringify({ request: "fresh-a-card", name: "Restored A" }));
    // This tab learns the latest wallet under the SDK lock. The public
    // identity matches its old one, but its bindings belong to a new lifetime.
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('input[aria-label="Your name"]'), null, "the stale card view must be unmounted");
    await app.click("Request");
    if (app.button("Contacts")) await app.click("Contacts");
    await app.click("Share my contact");
    assert.equal(app.host.querySelector('input[aria-label="Your name"]').value, "Restored A");
    await app.fill("Your name", "Updated A");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_contact_card")), { request: "fresh-a-card", name: "Updated A" });
  } finally { await app.close(); }
});

test("real App: a queued Send draft retains its queue association across tabs and removes the paid item", async () => {
  const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  let paid = 0;
  app.wallet.pay = async () => { paid++; };
  try {
    await app.activate("wallet-a");
    await app.click("Queued payment"); await app.click("Send");
    await app.click("Activity"); await app.click("Send");
    await app.click("Slide to send"); await app.click("Activity");
    assert.equal(paid, 1);
    assert.equal(Boolean(app.button("Queued payment")), false, "the paid draft's original queue item must not remain sendable");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
  } finally { await app.close(); }
});

test("real App: replacing a queued payee in Send preserves the original queue item", async () => {
  const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  try {
    await app.activate("wallet-a");
    await app.click("Queued payment"); await app.click("Send");
    await app.click("Remove the payment to payee…payee");
    await app.payTo("other-payee"); await app.click("3");
    await app.click("Slide to send"); await app.click("Activity");
    assert.deepEqual(paid, [{ to: "other-payee", amount: 3 }]);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
    assert.ok(app.button("Queued payment"), "paying the replacement must not complete the original queued intent");
  } finally { await app.close(); }
});

for (const batch of [false, true]) {
  test(`real App: queueing an early refused ${batch ? "batch" : "payment"} transfers its draft to the queue`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    const paid = [];
    let refusing = true;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = async (to, amount) => {
      if (refusing) throw paymentFailure("Last payment is not in the ledger yet");
      paid.push({ to, amount });
    };
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
      if (batch) { await app.click("Add another payment"); await app.payTo("bob"); await app.click("3"); }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      await app.click("Activity"); await app.click("Queue");
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.equal(saved.length, batch ? 2 : 1);
      await app.click("Send");
      assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
        "a saved queue intent cannot also remain as an independently sendable draft");
      assert.equal(Boolean(app.button("Slide to send")), false);
      assert.ok(app.button("Paste"));
      refusing = false;
      for (const _ of saved) {
        await app.click("Activity"); await app.click("Queued payment"); await app.click("Send");
        await app.click("Slide to send");
      }
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [], "sending each queued intent retires it");
      assert.deepEqual(paid.sort((a, b) => a.to.localeCompare(b.to)), batch ? [{ to: "alice", amount: 2 }, { to: "bob", amount: 3 }] : [{ to: "alice", amount: 2 }]);
    } finally { await app.close(); }
  });
}

test("real App: Queue takes a refused payment at the amount its draft was changed to", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Slide to send");
    assert.ok(app.button("Slide to send"), "the refusal arrived while the pad was open");
    await app.click("3");
    await app.click("Activity"); await app.click("Queue");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 23 }],
      "the queued row carries the amount last chosen for this intent");
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
      "an edited draft entry cannot stay behind as a second payment of the same intent");
    assert.ok(app.button("Paste"));
  } finally { await app.close(); }
});

for (const replacement of [{ address: "carol", amount: 3 }, { address: "alice", amount: 2 }]) {
  for (const delayedSave of [false, true]) {
    test(`real App: ${delayedSave ? "retrying a failed" : "saving an older"} queued intent preserves a newer independent Send draft with ${replacement.address === "alice" ? "identical" : "different"} payment terms`, async () => {
      const app = await harness({ initiallyActive: "wallet-a" });
      app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
      try {
        await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
        await app.click("Slide to send"); await app.click("Activity");
        if (delayedSave) {
          app.blockQueueWrites(); await app.click("Queue");
          assert.match(app.host.textContent, /Could not save wallet data/);
          assert.ok(app.button("Queued payment"), "the unsaved intent remains available as its optimistic queued row");
          await app.click("Send");
          assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
            "even a failed durable save transfers the intent out of its source draft");
          assert.ok(app.button("Paste"));
        } else {
          await app.click("Send");
          await app.click("Remove the payment to alice…alice");
        }
        await app.payTo(replacement.address); await app.click(String(replacement.amount)); await app.click("Activity");
        if (delayedSave) { app.recover(); await app.click("Retry saving"); }
        else await app.click("Queue");
        assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
        await app.click("Send");
        assert.ok(app.button(`Change the payment to ${replacement.address}…${replacement.address}`),
          "only the source draft may be consumed, even when a new intent has identical payment terms");
        if (replacement.address !== "alice") assert.equal(Boolean(app.button("Change the payment to alice…alice")), false);
      } finally { await app.close(); }
    });
  }
}

test("real App: retrying a failed queue save cannot revive its optimistic queued payment after it was paid", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let refusing = true, paid = 0;
  app.wallet.pay = async () => {
    if (refusing) throw paymentFailure("Last payment is not in the ledger yet");
    paid++;
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Slide to send"); await app.click("Activity");
    app.blockQueueWrites(); await app.click("Queue");
    assert.ok(app.button("Retry saving"));
    assert.ok(app.button("Queued payment"), "the unsaved queued intent remains reachable");
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false, "the queue is the intent's only sendable representation");
    await app.click("Activity"); await app.click("Queued payment"); await app.click("Send");
    refusing = false;
    await app.click("Slide to send"); await app.click("Activity");
    assert.equal(paid, 1);
    app.recover();
    const retries = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving");
    assert.ok(retries.length);
    for (const retry of retries) await app.click(retry);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [],
      "a delayed queued-add retry must not recreate an optimistic queue item that was already paid");
    assert.equal(Boolean(app.button("Queued payment")), false);
  } finally { await app.close(); }
});

for (const oldSave of ["failed", "stalled"]) {
  test(`real App: a ${oldSave} older queue save cannot replace newer queued terms in storage or its optimistic overlay`, async () => {
    const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    let holdSave = false, finishSave;
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    }, transact(apply) {
      if (!holdSave) return Promise.resolve().then(apply);
      holdSave = false;
      return new Promise(resolve => { finishSave = () => resolve(apply()); });
    } });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
      await app.click("Delete"); await app.click("3");
      await app.click("Add another payment"); await app.payTo("bob"); await app.click("2");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      if (oldSave === "failed") app.blockQueueWrites();
      else holdSave = true;
      await app.click("Queue");
      if (oldSave === "failed") { assert.ok(app.button("Retry saving")); app.recover(); }
      else assert.ok(finishSave);
      await app.click(queuedWithAmount(app, 3)); await app.click("Send");
      await app.click("Delete"); await app.click("4");
      await app.click("Add another payment"); await app.payTo("carol"); await app.click("1");
      await app.click("Slide to send 2 payments"); await app.click("Activity"); await app.click("Queue");
      const newest = JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.id === payment.id);
      assert.equal(newest.amount, 4);
      assert.ok(queuedWithAmount(app, 4), "an older optimistic update cannot cover the newer saved amount");
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
      assert.equal(typeof newest.edit, "string");
      if (oldSave === "failed") await app.click("Retry saving");
      else await app.settle(() => finishSave());
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.deepEqual(saved.find(row => row.id === payment.id), newest, "an older save must preserve newer terms and their edit token");
      assert.deepEqual(saved.filter(row => row.id !== payment.id).map(({ address, amount }) => ({ address, amount })).sort((a, b) => a.address.localeCompare(b.address)),
        [{ address: "bob", amount: 2 }, { address: "carol", amount: 1 }], "superseding one entry still saves the old operation's independent payee");
      assert.ok(queuedWithAmount(app, 4));
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
    } finally { await app.settle(() => finishSave?.()); await app.close(); }
  });
}

test("real App: an unreadable Queue baseline preserves a newer draft until a fresh read can save its edits", async () => {
  const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  let holdSave = false, finishSave, releaseSecond, attempts = 0, predecessorSaved = false;
  const secondTurn = new Promise(resolve => { releaseSecond = resolve; });
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  }, transact(apply) {
    if (!holdSave) return Promise.resolve().then(apply);
    holdSave = false;
    return new Promise(resolve => { finishSave = () => resolve(apply()); });
  } });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.payMany = async (_items, options) => {
    if (++attempts === 2) {
      await secondTurn;
      assert.equal(predecessorSaved, true, "the newer wallet turn follows its predecessor's metadata acknowledgement");
      options.beforePay();
    }
    throw paymentFailure("Last payment is not in the ledger yet");
  };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
    await app.click("Delete"); await app.click("3");
    await app.click("Add another payment"); await app.payTo("bob"); await app.click("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity");
    holdSave = true; await app.click("Queue"); assert.ok(finishSave);
    await app.click(queuedWithAmount(app, 3)); await app.click("Send");
    await app.click("Delete"); await app.click("4");
    await app.click("Add another payment"); await app.payTo("carol"); await app.click("1");
    await app.click("Slide to send 2 payments");
    await app.settle(() => finishSave());
    predecessorSaved = true;
    await app.settle(() => releaseSecond());
    await app.click("Activity");
    assert.equal(JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.id === payment.id).amount, 3);
    app.block(); await app.click("Queue");
    assert.match(app.host.textContent, /Could not read queued payments/);
    assert.ok(app.button("Retry queueing"));
    assert.equal(Boolean(queuedWithAmount(app, 4)), false, "a failed baseline read does not install an optimistic edit");
    await app.click("Send");
    assert.match(app.button("Change the payment to alice…alice").parentElement.textContent, /-₿ 4/, "the newer amount remains in its source draft");
    assert.ok(app.button("Change the payment to carol…carol"), "the other source payment is preserved too");
    await app.click("Activity"); app.recover(); await app.click("Retry queueing");
    const saved = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.deepEqual(saved.map(({ address, amount }) => ({ address, amount })).sort((a, b) => a.address.localeCompare(b.address)),
      [{ address: "alice", amount: 4 }, { address: "bob", amount: 1 }, { address: "carol", amount: 1 }], "retry uses the fresh revision while retaining the predecessor's independent payee");
    await app.click("Send");
    assert.ok(app.button("Paste"));
    assert.equal(Boolean(app.button("Slide to send")), false, "successful queueing consumes the source only once");
  } finally { app.recover(); await app.settle(() => { finishSave?.(); releaseSecond(); }); await app.close(); }
});

for (const saved of ["{", "{}"]) {
  test(`real App: Queue refuses a ${saved === "{" ? "malformed" : "non-array"} baseline without consuming its draft`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
      await app.click("Slide to send"); await app.click("Activity");
      app.metadata.setItem("glass_queued", saved);
      await app.click("Queue");
      assert.match(app.host.textContent, /Could not read queued payments/);
      assert.ok(app.button("Retry queueing"));
      await app.click("Send");
      assert.ok(app.button("Change the payment to alice…alice"));
      await app.click("Activity"); app.metadata.setItem("glass_queued", "[]");
      await app.click("Retry queueing");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
    } finally { await app.close(); }
  });
}

for (const returnToOldAmount of [false, true]) {
  test(`real App: a queued retry respects another tab's newer edit${returnToOldAmount ? " even when its amount returns to the baseline" : ""}`, async () => {
    const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
      await app.click("Delete"); await app.click("3");
      await app.click("Add another payment"); await app.payTo("bob"); await app.click("1");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      app.blockQueueWrites(); await app.click("Queue"); app.recover();
      const other = createWalletMetadata({ scope: ["app-test"], storage: {
        getItem: key => app.stored.get(key) ?? null,
        setItem: (key, value) => app.stored.set(key, value),
        removeItem: key => app.stored.delete(key),
      } });
      other.activate("wallet-a");
      other.setItem("glass_queued", JSON.stringify([{ ...payment, amount: 4, edit: "other-edit-1" }]));
      const newest = { ...payment, amount: returnToOldAmount ? 2 : 4, edit: returnToOldAmount ? "other-edit-2" : "other-edit-1" };
      if (returnToOldAmount) other.setItem("glass_queued", JSON.stringify([newest]));
      const key = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
      await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key })));
      assert.ok(queuedWithAmount(app, newest.amount), "retained optimistic edits respect another tab's revision too");
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
      await app.click("Retry saving");
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.deepEqual(saved.find(row => row.id === payment.id), newest);
      assert.deepEqual(saved.filter(row => row.id !== payment.id).map(({ address, amount }) => ({ address, amount })), [{ address: "bob", amount: 1 }]);
    } finally { await app.close(); }
  });
}

test("real App: editing an unsaved queued creation persists its latest amount under the same ID", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Slide to send"); await app.click("Activity");
    app.blockQueueWrites(); await app.click("Queue");
    const before = queuedWithAmount(app, 2);
    assert.ok(before);
    app.recover(); await app.click(before); await app.click("Send");
    await app.click("Delete"); await app.click("3");
    await app.click("Add another payment"); await app.payTo("bob"); await app.click("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity"); await app.click("Queue");
    const newest = JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.address === "alice");
    assert.ok(newest, "the superseding edit saves the local creation even before its original retry");
    assert.equal(newest.amount, 3);
    await app.click("Retry saving");
    const saved = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.deepEqual(saved.filter(row => row.address === "alice"), [newest], "the older creation cannot return beside, or replace, its newer edit");
    assert.ok(queuedWithAmount(app, 3));
    assert.equal(Boolean(queuedWithAmount(app, 2)), false);
  } finally { await app.close(); }
});

test("real App: Queue does not recreate a saved creation that another tab has since removed", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
    await app.click("Slide to send"); await app.click("Activity"); await app.click("Queue");
    assert.equal(JSON.parse(app.metadata.getItem("glass_queued")).length, 1, "the creation is saved");
    await app.click(queuedWithAmount(app, 2)); await app.click("Send");
    await app.click("Add another payment"); await app.payTo("bob"); await app.click("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity");
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a");
    other.setItem("glass_queued", "[]");
    const key = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
    await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key })));
    await app.click("Queue");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })),
      [{ address: "bob", amount: 1 }], "only the payee with no queue row is queued; the retired row stays retired");
  } finally { await app.close(); }
});

for (const batch of [false, true]) {
  test(`real App: zeroing a refused ${batch ? "batch entry" : "payment"} rejects Queue atomically and preserves the draft`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.click("2");
      if (batch) { await app.click("Add another payment"); await app.payTo("bob"); await app.click("3"); }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      await app.click("Delete"); await app.click("Activity"); await app.click("Queue");
      assert.match(app.host.textContent, /Choose an amount before queueing/);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [], "Queue neither revives the previous positive amount nor partially queues valid peers");
      await app.click("Review payments");
      assert.ok(app.button("Change the payment to alice…alice"));
      if (batch) assert.ok(app.button("Change the payment to bob…bob"));
      assert.match(app.host.textContent, /₿ 0/, "the edited zero remains available for correction");
      assert.equal(Boolean(app.button("Paste")), false, "rejection did not consume the source draft");
    } finally { await app.close(); }
  });
}

for (const selected of [null, "payee", "first", "second"]) {
  test(`real App: a queued removal completed after reopening Send reconciles on refusal with ${selected ?? "no survivors"}`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    let deferRemoval = false, finishRemoval;
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    }, transact(apply) {
      if (!deferRemoval) return Promise.resolve().then(apply);
      deferRemoval = false;
      return new Promise(resolve => { finishRemoval = () => resolve(apply()); });
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async items => { paid.push(Array.from(items, item => ({ ...item }))); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
      if (selected) {
        await app.click("Add another payment"); await app.payTo("first"); await app.click("3");
        await app.click("Add another payment"); await app.payTo("second"); await app.click("4");
        if (selected !== "second") await app.click(`Change the payment to ${selected}…${selected}`);
      }
      await app.click("Activity"); await app.click("Queued payment");
      deferRemoval = true;
      await app.click("Remove");
      assert.ok(finishRemoval, "the requested removal waits for its durable metadata turn");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
      await app.click("Send");
      assert.ok(app.button("Change the payment to payee…payee"), "the draft reopened before retirement became durable");
      await app.settle(() => finishRemoval());
      await app.click(selected ? "Slide to send 3 payments" : "Slide to send");
      assert.deepEqual(paid, [], "the stale queued item is refused before any payment is made");
      assert.equal(Boolean(app.button("Change the payment to payee…payee")), false,
        "the refusal reconciles the open pad without navigating to Activity or Review payments");
      if (!selected) {
        assert.ok(app.button("Paste"));
        assert.equal(Boolean(app.button("Slide to send")), false);
      } else {
        const expected = selected === "payee" ? "first" : selected;
        for (const payee of ["first", "second"]) {
          const row = app.button(`Change the payment to ${payee}…${payee}`);
          assert.ok(row, "unrelated scheduled payments remain on the open pad");
          assert.equal(row.querySelector("span").classList.contains("font-bold"), payee === expected);
        }
        await app.click("Slide to send 2 payments");
        assert.deepEqual(paid, [[{ to: "first", amount: 3 }, { to: "second", amount: 4 }]]);
      }
    } finally { await app.settle(() => finishRemoval?.()); await app.close(); }
  });
}

test("real App: a pending queued removal refuses its reopened draft before metadata acknowledges it", async () => {
  const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  let deferRemoval = false, finishRemoval, paid = 0;
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  }, transact(apply) {
    if (!deferRemoval) return Promise.resolve().then(apply);
    deferRemoval = false;
    return new Promise(resolve => { finishRemoval = () => resolve(apply()); });
  } });
  app.wallet.pay = async () => { paid++; };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
    await app.click("Activity"); await app.click("Queued payment");
    deferRemoval = true;
    await app.click("Remove");
    assert.ok(finishRemoval, "removal is still waiting for its metadata turn");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
    await app.click("Send");
    assert.ok(app.button("Change the payment to payee…payee"), "the draft reopened before the queued removal was acknowledged");
    await app.click("Slide to send");
    assert.equal(paid, 0, "a requested removal cancels the queued intent before persistence acknowledges it");
    assert.equal(Boolean(app.button("Change the payment to payee…payee")), false, "the structured refusal removes the stale intent from the open draft");
    assert.ok(app.button("Paste"));
    assert.equal(app.pendingSendTransitions(), 0, "the refused intent cannot be handed off in the meantime");
    await app.click("Activity"); await app.click("Review payments");
    assert.equal(Boolean(app.button("Change the payment to payee…payee")), false, "reviewing the refusal does not give back the row whose removal is still pending");
    assert.ok(app.button("Paste"));
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "no metadata completion was needed to enforce the cancellation");
  } finally { await app.settle(() => finishRemoval?.()); await app.close(); }
});

test("real App: another tab's unrelated payment cannot retire an unpaid queued batch", async () => {
  const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  let attempts = 0;
  app.wallet.getBalance = async () => ({ available: 20 });
  app.wallet.payMany = async () => {
    attempts++;
    throw paymentFailure("The batch made no payment");
  };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send");
    await app.click("Add another payment"); await app.payTo("other"); await app.click("3");
    await app.click("Slide to send 2 payments");
    assert.equal(attempts, 1);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "only this attempt's own outcome can complete its queue IDs");
    assert.ok([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes("The batch made no payment")));
    await app.click("Activity");
    assert.ok(app.button("Queued payment"), "an unrelated transfer does not make this unpaid intent disappear");
  } finally { await app.close(); }
});

for (const lostReply of [false, true]) {
  test(`real App: a restored batch ${lostReply ? "recorded before a lost reply" : "paid successfully"} completes its original queue item`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async batch => {
      paid.push(Array.from(batch, payment => ({ ...payment })));
      if (lostReply) throw paymentFailure("Publisher reply was lost", "made");
    };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send");
      await app.click("Add another payment");
      await app.payTo("other-payee"); await app.click("3");
      await app.click("Activity"); await app.click("Send");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      assert.deepEqual(paid, [[{ to: "payee", amount: 5 }, { to: "other-payee", amount: 3 }]]);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.equal(Boolean(app.button("Queued payment")), false, "a completed batch must retire the queued intent it paid");
    } finally { await app.close(); }
  });
}

for (const batch of [false, true]) {
  test(`real App: a queued item removed while its ${batch ? "batch" : "single payment"} draft is closed leaves only surviving payees on return`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
    app.wallet.payMany = async () => { assert.fail("the retired payee must not remain in a batch"); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send");
      if (batch) {
        await app.click("Add another payment");
        await app.payTo("other-payee"); await app.click("3");
      }
      await app.click("Activity");
      await app.click("Queued payment"); await app.click("Remove");
      await app.click("Send");
      assert.equal(app.button("Change the payment to payee…payee"), undefined, "the retired payee is removed from the draft");
      if (batch) {
        assert.ok(app.button("Change the payment to other-paye…ther-payee"), "unrelated scheduled payments survive queue removal");
        await app.click("Slide to send");
      } else {
        assert.equal(app.button("Slide to send"), undefined);
      }
      assert.deepEqual(paid, batch ? [{ to: "other-payee", amount: 3 }] : []);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
    } finally { await app.close(); }
  });
}

for (const selected of ["payee", "first", "second"]) {
  test(`real App: removing a queued draft entry preserves survivors with ${selected} selected`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send");
      await app.click("Add another payment"); await app.payTo("first"); await app.click("3");
      await app.click("Add another payment"); await app.payTo("second"); await app.click("4");
      if (selected !== "second") await app.click(`Change the payment to ${selected}…${selected}`);
      await app.click("Activity"); await app.click("Queued payment"); await app.click("Remove");
      await app.click("Send");
      const expected = selected === "payee" ? "first" : selected;
      for (const payee of ["first", "second"]) {
        const row = app.button(`Change the payment to ${payee}…${payee}`);
        assert.ok(row, "every independent payee remains scheduled");
        assert.equal(row.querySelector("span").classList.contains("font-bold"), payee === expected,
          "the selected surviving payment remains on the pad, or the next one replaces a removed selection");
      }
      await app.click("Slide to send 2 payments");
      assert.deepEqual(paid, [[{ to: "first", amount: 3 }, { to: "second", amount: 4 }]]);
    } finally { await app.close(); }
  });
}

for (const batch of [false, true]) {
  test(`real App: a queued ${batch ? "batch item" : "payment"} removed while its wallet turn waits reports no send`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let release, paid = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    const turn = async (options) => {
      await new Promise(resolve => { release = resolve; });
      try { options.beforePay(); }
      catch (error) { error.paymentOutcome = "not-made"; throw error; }
      paid++;
    };
    app.wallet.pay = (_to, _amount, options) => turn(options);
    app.wallet.payMany = (_items, options) => turn(options);
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send");
      if (batch) {
        await app.click("Add another payment"); await app.payTo("other-payee"); await app.click("3");
      }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      assert.ok(release, "the wallet turn is waiting before its final signing check");
      await app.click("Activity"); await app.click("Queued payment"); await app.click("Remove");
      await app.settle(() => release());
      assert.equal(paid, 0, "retired queue items cannot be signed after another tab had the wallet turn");
      assert.match(app.host.textContent, /Scheduled payment changed/);
      assert.match(app.host.textContent, /Nothing was sent/);
      await app.click("Review payments");
      assert.equal(app.button("Change the payment to payee…payee"), undefined);
      if (batch) assert.ok(app.button("Change the payment to other-paye…ther-payee"), "the rejected send keeps its other payees for review");
      else assert.equal(app.button("Slide to send"), undefined);
    } finally { release?.(); await app.close(); }
  });
}

for (const removeOriginal of [false, true]) {
  test(`real App: queueing a failed restored batch ${removeOriginal ? "does not recreate its removed queued payee" : "updates its queued payee without duplication"}`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let attempts = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async () => { attempts++; throw paymentFailure("Last payment not in the ledger yet"); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send");
      await app.click("Delete"); await app.click("3");
      await app.click("Add another payment");
      await app.payTo("other-payee"); await app.click("2");
      await app.click("Activity"); await app.click("Send");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      if (removeOriginal) {
        await app.click("Queued payment"); await app.click("Remove");
      }
      await app.click("Queue");
      const queued = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.equal(attempts, 1);
      assert.equal(queued.length, removeOriginal ? 1 : 2, "only the new payee needs another queue item");
      const originals = queued.filter(row => row.address === "payee");
      if (removeOriginal) assert.deepEqual(originals, []);
      else {
        assert.equal(originals.length, 1);
        const { edit, ...terms } = originals[0];
        assert.deepEqual(terms, { ...payment, amount: 3 }, "editing an old row preserves its ID and creation time");
        assert.match(edit, /^[A-Za-z0-9_-]{8,}$/, "the updated terms receive an edit token even when the old row had none");
      }
      assert.deepEqual(queued.filter(row => row.address === "other-payee").map(({ address, amount }) => ({ address, amount })), [{ address: "other-payee", amount: 2 }]);
    } finally { await app.close(); }
  });
}

for (const { restoredDraft, lostReply } of [
  { restoredDraft: false, lostReply: false },
  { restoredDraft: false, lostReply: true },
  { restoredDraft: true, lostReply: false },
  { restoredDraft: true, lostReply: true },
]) {
  test(`real App: a ${lostReply ? "recorded payment with a lost reply" : "successful payment"}${restoredDraft ? " from a reopened Send draft" : ""} stays unsendable while its saved queue removal fails`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let paid = 0;
    let savedRemovals = 0;
    app.wallet.getBalance = async () => ({ available: 20 - paid * 5 });
      app.wallet.pay = async () => {
      paid++;
      app.blockQueueWrites();
      if (lostReply) throw paymentFailure("Publisher reply was lost", "made");
    };
    const queueKey = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
    const set = app.stored.set.bind(app.stored);
    app.stored.set = (key, value) => {
      if (key === queueKey && value === "[]") savedRemovals++;
      return set(key, value);
    };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment");
      await app.click("Send");
      if (restoredDraft) {
        await app.click("Activity"); await app.click("Send");
      }
      await app.click("Slide to send");
      await app.click("Activity");
      assert.equal(paid, 1);
      assert.match(app.host.textContent, /Balance 15/);
      assert.match(app.host.textContent, /Could not save wallet data/);
      assert.equal(app.button("Queued payment"), undefined, "a completed queue item cannot be paid again");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "the failure leaves durable cleanup pending");
      await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key: queueKey })));
      assert.equal(app.button("Queued payment"), undefined, "rehydrating the stale saved list must not restore its Send action");
      app.recover();
      const retry = app.button("Retry saving");
      await app.settle(() => { retry.click(); retry.click(); });
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.equal(savedRemovals, 1, "repeated cleanup retries persist the removal once");
      assert.equal(paid, 1, "cleanup retries must never create another payment");
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    } finally { await app.close(); }
  });
}

for (const fault of ["blockCardReads", "blockRegistryWrites"]) {
  test(`real App: contact retry recovers ${fault === "blockCardReads" ? "an unreadable card" : "failed registry activation"} without replacing its address`, async () => {
    const saved = { request: "saved-contact-address", name: "Saved name" };
    const app = await harness({ initiallyActive: "wallet-a", [fault]: true, seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_contact_card", JSON.stringify(saved));
    } });
    const name = fault === "blockCardReads" ? "Name typed during failure" : saved.name;
    try {
      await app.activate("wallet-a");
      await app.click("Request"); await app.click("Contacts"); await app.click("Share my contact");
      assert.match(app.host.textContent, /Contact card unavailable/);
      if (fault === "blockCardReads") assert.match(app.host.textContent, /Storage read blocked/);
      assert.equal(app.button("Copy").disabled, true);
      assert.equal(app.issued(), 0, "failure must not issue a replacement for an existing card");
      if (name !== saved.name) await app.fill("Your name", name);
      app.recover();
      // Retry itself must activate recovered storage, without a refresh.
      await app.click("Retry contact card");
      assert.equal(app.button("Copy").disabled, false);
      assert.doesNotMatch(app.host.textContent, /Contact card unavailable/);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_contact_card")), { ...saved, name });
      assert.equal(app.issued(), 0);
    } finally { await app.close(); }
  });
}

test("real App: retrying a contact card save preserves the issued address and a name typed while loading", async () => {
  const app = await harness();
  const createRequest = app.wallet.createRequest;
  app.wallet.createRequest = async (...args) => {
    const issued = await createRequest(...args);
    app.block();
    return issued;
  };
  try {
    await app.click("Request"); await app.click("Contacts"); await app.click("Share my contact");
    await app.fill("Your name", "Typed before loading");
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Contact card unavailable/);
    assert.equal(app.button("Copy").disabled, true);
    assert.equal(app.issued(), 1);
    app.recover();
    await app.click("Retry contact card");
    assert.equal(app.button("Copy").disabled, false);
    assert.equal(app.issued(), 1, "a failed save must reuse its already issued address");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_contact_card")), { request: "request-wallet-a-1", name: "Typed before loading" });
  } finally { await app.close(); }
});

test("real App: a queued old-wallet request removal cannot report a failure on the replacement wallet", async () => {
  const old = request("old-request", "OLD REQUEST");
  const app = await harness({ seed({ metadata }) {
    metadata.activate("old-wallet"); metadata.setItem("glass_requests", JSON.stringify([old]));
  } });
  let delay = false;
  let resume;
  const bind = app.metadata.bind;
  app.metadata.bind = (...args) => {
    const view = bind(...args);
    return { ...view, transact(change) {
      if (!delay) return view.transact(change);
      delay = false;
      return new Promise((resolve, reject) => {
        resume = () => view.transact(change).then(resolve, reject);
      });
    } };
  };
  try {
    await app.activate("old-wallet");
    delay = true;
    await app.click("Remove this request");
    assert.ok(resume, "durable removal must wait for the transaction lock");
    assert.doesNotMatch(app.host.textContent, /OLD REQUEST/, "the local removal is visible before its save can run");
    await app.activate("new-wallet");
    await app.click("Request"); await app.click(app.card()); await app.click("5"); await app.click("Show QR");
    await app.click("Activity");
    const saved = app.metadata.getItem("glass_requests");
    const finishRemoval = resume; resume = null;
    await app.settle(() => finishRemoval());
    assert.doesNotMatch(app.host.textContent, /Could not remove request|OLD REQUEST/);
    assert.equal(app.button("Retry removing"), undefined);
    assert.equal(app.metadata.getItem("glass_requests"), saved);
    assert.equal(JSON.parse(saved)[0].request, "request-new-wallet-1");
  } finally { await resume?.(); await app.close(); }
});

test("real App: a queued faucet removal preserves another tab's newer attempt on the same request", async () => {
  const old = { ...request("shared-faucet-request", ""), faucet: true, attempt: "old-attempt", state: "queued" };
  const newer = { ...old, attempt: "new-attempt", created: "2026-11-15T00:00:00.000Z" };
  const app = await harness({ seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([old]));
  } });
  let delay = false;
  let resume;
  const bind = app.metadata.bind;
  app.metadata.bind = (...args) => {
    const view = bind(...args);
    return { ...view, transact(change) {
      if (!delay) return view.transact(change);
      delay = false;
      return new Promise((resolve, reject) => {
        resume = () => view.transact(change).then(resolve, reject);
      });
    } };
  };
  try {
    await app.activate("wallet-a");
    delay = true;
    await app.click("Remove this ask");
    assert.ok(resume, "the old removal waits for its durable transaction");
    assert.equal(app.button("Remove this ask"), undefined);
    // Another tab retries using the same stable faucet request, then its
    // storage event hydrates this tab while the old removal is pending.
    await app.settle(() => {
      app.metadata.setItem("glass_requests", JSON.stringify([newer]));
      for (const key of app.stored.keys()) {
        if (key.startsWith("glass_wallet_metadata:")) window.dispatchEvent(new window.StorageEvent("storage", { key }));
      }
    });
    assert.ok(app.button("Remove this ask"), "a pending removal of the old attempt cannot hide the newer one");
    const finishRemoval = resume; resume = null;
    await app.settle(() => finishRemoval());
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [newer]);
    assert.ok(app.button("Remove this ask"), "the committed removal leaves the newer ask visible");
    assert.doesNotMatch(app.host.textContent, /Could not remove request/);
    await app.click("Remove this ask");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [], "the newer attempt has its own removal intent");
  } finally { await resume?.(); await app.close(); }
});

test("real App: an old refresh cannot hydrate received requests into a restored same-identity generation", async () => {
  const old = request("old-generation-request", "OLD GENERATION");
  const fresh = request("fresh-generation-request", "FRESH GENERATION");
  const app = await harness({ initiallyActive: "wallet-a" });
  let finishHistory;
  try {
    await app.activate("wallet-a");
    app.wallet.getHistory = () => new Promise(resolve => { finishHistory = resolve; });
    await app.emit();
    assert.ok(finishHistory, "the old wallet refresh must be waiting for history");
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a"); other.activate("wallet-b"); other.activate("wallet-a");
    other.setItem("glass_requested", JSON.stringify([fresh]));
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /FRESH GENERATION/);
    const saved = app.metadata.getItem("glass_requested");
    const finish = finishHistory; finishHistory = null;
    await app.settle(() => finish({ transfers: [], requested: [old], publicationFailure: null }));
    assert.equal(app.metadata.getItem("glass_requested"), saved, "a delayed old response must not enter the fresh namespace");
    assert.doesNotMatch(app.host.textContent, /OLD GENERATION/);
  } finally {
    finishHistory?.({ transfers: [], requested: [], publicationFailure: null });
    await app.close();
  }
});


for (const fail of [false, true]) {
  test(`real App: row removals respond during a stalled courier and ${fail ? "roll back failed saves before retry" : "persist once the lock is free"}`, async () => {
    let release;
    let entered;
    const gate = new Promise(resolve => { release = resolve; });
    const receiving = new Promise(resolve => { entered = resolve; });
    const w = {
      ratchet_pending: () => false, history: () => [], update_ledger_state: async () => {},
      incoming: () => [], requests: () => [], set_courier() {},
      receive: async () => { entered(); await gate; },
    };
    const driver = createWalletDriver({
      locked: async change => change(), getWallet: () => w,
      publicationRetries: { record() {} }, network: { courier: "slow-courier" },
      couriersUsed: () => ["slow-courier"], emitWalletEvent() {},
    });
    const incoming = { ...request("incoming-slow-courier", "INCOMING ROW"), paid: false };
    const outgoing = request("outgoing-slow-courier", "OUTGOING ROW");
    const queued = { id: "queued-one", address: "payee", amount: 5, created: incoming.created };
    const app = await harness({ initiallyActive: "wallet-a", transact: driver.serialized, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_requested", JSON.stringify([incoming]));
      metadata.setItem("glass_requests", JSON.stringify([outgoing]));
      metadata.setItem("glass_queued", JSON.stringify([queued]));
    } });
    let cycle;
    try {
      await app.activate("wallet-a");
      cycle = driver.cycle();
      await receiving;
      await app.click("Dismiss this request");
      await app.click("Queued payment"); await app.click("Remove");
      await app.click("Remove this request");
      const hidden = () => {
        assert.equal(app.button("Dismiss this request"), undefined);
        assert.equal(app.button("Queued payment"), undefined);
        assert.equal(app.button("Remove this request"), undefined);
        assert.doesNotMatch(app.host.textContent, /INCOMING ROW|OUTGOING ROW/);
      };
      hidden();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [outgoing]);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [queued]);
      assert.equal(app.metadata.getItem("glass_dismissed"), null, "local feedback must not bypass serialized persistence");
      // Other-tab hydration must retain local pending removals, without
      // replacing the durable lists used when the queued writes finally run.
      await app.settle(() => {
        for (const key of app.stored.keys()) {
          if (key.startsWith("glass_wallet_metadata:")) window.dispatchEvent(new window.StorageEvent("storage", { key }));
        }
      });
      hidden();
      if (!fail) {
        // A new queued row can also be removed before its add reaches the
        // lock. Both intents must persist in order, ending with no row.
        app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
        await app.click("Send"); await app.payTo("new-payee"); await app.click("5");
        await app.click("Slide to send"); await app.click("Activity"); await app.click("Queue");
        assert.ok(app.button("Queued payment"), "queued additions give immediate feedback too");
        await app.click("Queued payment"); await app.click("Remove");
        hidden();
      }
      if (fail) app.block();
      await act(async () => { release(); await cycle; await driver.serialized(() => {}); await tick(); });
      if (fail) {
        assert.ok(app.button("Dismiss this request"), "failed dismissal returns its row");
        assert.ok(app.button("Queued payment"), "failed queue deletion returns its unpaid row");
        assert.ok(app.button("Remove this request"), "failed request deletion returns its row");
        assert.match(app.host.textContent, /Could not save wallet data/);
        assert.match(app.host.textContent, /Could not remove request/);
        app.recover();
        const retries = [...app.host.querySelectorAll("button")].filter(button => /^(Retry saving|Retry removing)$/.test(button.textContent));
        assert.equal(retries.length, 3);
        await act(async () => { for (const retry of retries) retry.click(); await driver.serialized(() => {}); await tick(); });
      }
      hidden();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), []);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_dismissed")), [incoming.request]);
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data|Could not remove request/);
    } finally { release(); await cycle; await app.close(); }
  });
}

test("real App: retrying a failed queued addition does not revive a row removed while its save waited", async () => {
  for (const failure of ["queue writes", "reads"]) {
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    const driver = createWalletDriver({
      locked: async change => change(), getWallet: () => ({}),
      publicationRetries: {}, network: {}, couriersUsed: () => [], emitWalletEvent() {},
    });
    const app = await harness({ initiallyActive: "wallet-a", transact: driver.serialized });
    try {
      await app.activate("wallet-a");
      app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
      await app.click("Send"); await app.payTo("payee"); await app.click("5");
      await app.click("Slide to send"); await app.click("Activity");
      const held = driver.serialized(() => gate);
      await app.click("Queue");
      await app.click("Queued payment"); await app.click("Remove");
      assert.equal(app.button("Queued payment"), undefined);
      if (failure === "reads") app.block();
      else app.blockQueueWrites();
      await act(async () => { release(); await held; await driver.serialized(() => {}); await tick(); });
      assert.ok(app.button("Retry saving"), "the failed add still offers recovery");
      app.recover();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), []);
      const retries = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving");
      assert.equal(retries.length, failure === "reads" ? 2 : 1);
      if (failure === "reads") {
        // Both writes failed. Cancel the payment by retrying Remove before
        // the earlier Add, so its success must survive that stale add retry.
        await app.click(retries[1]);
        assert.equal([...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving").length, 1);
      }
      assert.equal(app.button("Queued payment"), undefined, "successful removal cancels the failed pending addition");
      await app.click("Retry saving");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [], "retry must respect the later removal");
      assert.equal(app.button("Queued payment"), undefined);
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    } finally { release(); await app.close(); }
  }
});


test("real App faucet: cached Activity cannot settle recovery until the reopened SDK holds its proof", async () => {
  const coin = "a".repeat(64), address = "faucet-wallet-a";
  const payment = { id: "welcome", coin, direction: "INCOMING", status: "COMPLETED",
    counterparty: address, amount: 5, created: "2026-01-03T00:00:00.000Z" };
  let tail = Promise.resolve(), sdkTransfers = [];
  const serialized = change => { const next = tail.then(change, change); tail = next.catch(() => {}); return next; };
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const app = await harness({ faucet: {}, transact: serialized, seed({ stored, metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([{ faucet: true, provider: null, request: address, address,
      attempt: "restored-recovery", state: "recovering", recovery: true, payment_coins: [coin], before: [],
      created: "2026-01-02T00:00:00.000Z" }]));
    stored.set("glass_app_cache", JSON.stringify({ balance: 5, transfers: [payment] }));
  } });
  const originalBalance = app.wallet.getBalance;
  // The shared wallet queue can delay the first authoritative snapshot while
  // Activity already displays the last browser session's cached payment.
  app.wallet.getBalance = () => serialized(async () => { await gate; return originalBalance(); });
  app.wallet.getHistory = () => serialized(() => ({ transfers: sdkTransfers, requested: [], publicationFailure: null }));
  try {
    await app.activate("wallet-a");
    await act(async () => { release(); await tick(); await tick(); await tick(); });
    assert.equal(app.faucetState().ask?.attempt, "restored-recovery", "the older keyfile has no credited proof");
    assert.equal(app.faucetState().welcomed, null);
    assert.equal(app.metadata.getItem("glass_faucet_welcome"), null);

    sdkTransfers = [payment];
    await app.emit({ type: "transfer_claimed" });
    assert.equal(app.faucetState().ask, null, "the current SDK's receipt settles the same recovery");
    assert.equal(app.faucetState().welcomed, payment.created);
    assert.deepEqual(app.faucetSubmissions, [], "receipt needs no replacement ask");
  } finally { release(); await app.close(); }
});

test("real App faucet: the first welcome waits for the newly created wallet context", async () => {
  let transactions = 0;
  const app = await harness({ newWallet: true, faucet: {}, transact: change => {
    transactions++;
    return Promise.resolve().then(change);
  } });
  try {
    await app.click("Create new wallet");
    assert.equal(app.metadata.identity, null);
    assert.deepEqual(app.faucetSubmissions, []);
    await app.activate("new-wallet");
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].faucet, true);
    assert.equal(rows[0].state, "queued");
    assert.equal(rows[0].scope, app.metadata.bind().token);
    assert.deepEqual(app.faucetSubmissions, ["faucet-new-wallet"]);
    assert.ok(transactions > 0, "the first welcome saves through bound wallet transactions");
  } finally { await app.close(); }
});


test("real App faucet: a persisted queued welcome can retry from Activity without removal", async () => {
  const original = { ...request("faucet-wallet-a", "", 5), faucet: true, provider: null,
    // Asked just now, so the wallet is not yet due to ask again by itself.
    state: "queued", attempt: "before-faucet-restart", before: [], created: new Date().toISOString() };
  const app = await harness({ faucet: { submit: async () => "new" }, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
  } });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Queued/);
    assert.doesNotMatch(app.host.textContent, /Not queued|interrupted/);
    assert.ok(app.button("Retry"), "an admitted ask keeps a retry once submission is idle");
    assert.ok(app.button("Remove this ask"));
    assert.equal(app.faucetState().ask.attempt, original.attempt);
    await app.click("Retry");
    assert.equal(app.faucetPages.length, 1, "Retry opens the separate faucet page");
    assert.deepEqual(app.faucetSubmissions, [], "opening the page does not submit a payment");
    await act(async () => { await app.faucetPage().onAsk(); await tick(); });
    assert.deepEqual(app.faucetSubmissions, [original.request]);
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].request, original.request);
    assert.equal(rows[0].state, "queued");
    assert.notEqual(rows[0].attempt, original.attempt);
    assert.ok(app.button("Retry"));
    assert.ok(app.button("Remove this ask"));
  } finally { await app.close(); }
});

test("real App faucet: a queued sign-in opens the separate faucet page for a later claim without removal", async () => {
  const original = { ...request("faucet-wallet-a", "", 100), faucet: true, provider: "github",
    state: "queued", attempt: "earlier-claim", before: [] };
  const app = await harness({ faucet: {}, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
  } });
  try {
    await app.activate("wallet-a");
    // Asked long ago with no payment: the row says so rather than Queued.
    assert.match(app.host.textContent, /No payment yet/);
    assert.match(app.host.textContent, /The payment hasn't arrived yet/);
    assert.ok(app.button("Retry"));
    await app.click("Retry");
    assert.equal(app.faucetPages.length, 1);
    assert.ok(app.button("Remove this ask"), "opening Faucet leaves the wallet on Activity");
    assert.deepEqual(app.faucetSubmissions, [], "a claim still requires choosing its sign-in provider");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [original]);
  } finally { await app.close(); }
});

test("real App faucet: a delayed welcome keeps its label and ownership after a cancelled sign-in", async () => {
  // A sign-in reads the faucet's campaign and keys before it leaves.
  const priorFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ ok: true, status: 200, json: async () => ({ providers: ["github"], issuer: "https://faucet.test",
    today: 20771, campaign: { start: 20771, days: 2 }, token_keys: [{ day: 0, key: "k0" }, { day: 20772, key: "k2" }] }) });
  const app = await harness({ faucet: {} });
  try {
    await app.activate("wallet-a");
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    const welcome = app.faucetState().ask;
    await act(async () => { await app.faucetState().onAsk({ provider: "github", navigate: app.faucetNavigate }); await tick(); });
    const claim = app.faucetState().ask;
    assert.notEqual(claim.address, welcome.address, "the sign-in cannot reuse a welcome address with a payout still in flight");
    assert.equal(app.faucetState().address, welcome.address, "the contact book and welcome provenance keep the canonical address");
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests")).length, 2);
    // The sign-in carries the wallet's token requests, never the receiver.
    const login = new URL(app.faucetNavigations[0], "https://wallet.test");
    assert.equal(login.searchParams.get("request"), null);
    assert.ok(login.searchParams.get("tokens"), app.faucetNavigations[0]);
    await act(async () => { window.dispatchEvent(new window.PageTransitionEvent("pageshow", { persisted: true })); await tick(); });
    assert.equal(app.faucetState().ask.state, "failed");
    assert.deepEqual(Array.from(app.faucetState().asks, row => row.attempt), [claim.attempt, welcome.attempt],
      "Request receives the queued welcome as well as the newer failed sign-in");

    app.wallet.getHistory = async () => ({ transfers: [{
      id: "welcome-payment", coin: "a".repeat(64), direction: "INCOMING", counterparty: welcome.address,
      status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], publicationFailure: null });
    await app.emit();
    assert.equal(app.faucetState().ask.attempt, claim.attempt, "the delayed welcome leaves the newer sign-in ask alone");
    assert.equal(app.faucetState().ask.state, "failed");
    assert.ok(app.faucetState().welcomed, "the actual welcome records provenance for its canonical address");
    const contacts = JSON.parse(app.stored.get("glass_contacts"));
    assert.deepEqual(contacts[welcome.address], { name: "Faucet", faucet: true });
    assert.deepEqual(contacts[claim.address], { name: "Faucet", faucet: true }, "the separate claim address retains its Activity label");
    await app.click("Send");
    const rows = [...app.host.querySelectorAll("button")].filter(button => button.textContent.startsWith("Faucet"));
    assert.equal(rows.length, 1, "only the canonical Faucet appears in Send's contact book");
    assert.doesNotMatch(app.host.textContent, new RegExp(claim.address));
  } finally { globalThis.fetch = priorFetch; await app.close(); }
});

test("real App faucet: a stale tab's contact edit cannot erase a settled welcome across reload", async () => {
  const created = "2026-11-15T00:00:00.000Z";
  const address = "faucet-wallet-a";
  const original = { ...request(address, "", 5), faucet: true, provider: null,
    state: "queued", attempt: "settled-in-another-tab", before: [] };
  const app = await harness({ faucet: {}, seed({ metadata, stored }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
    stored.set("glass_contacts", JSON.stringify({
      [address]: { name: "Faucet", faucet: true }, alice: { name: "Alice", request: "alice" },
    }));
  } });
  let saved;
  try {
    await app.activate("wallet-a");
    assert.equal(app.faucetState().welcomed, null);
    await app.click("Request"); await app.click("Contacts"); await app.click("Edit Alice");

    // Tab B settles through the production adapter. Tab A's browser storage
    // events remain queued, so its contact form still holds the older map.
    const events = [];
    const storage = {
      getItem: key => app.stored.get(key) ?? null,
      setItem(key, value) { app.stored.set(key, value); events.push(key); },
      removeItem(key) { app.stored.delete(key); events.push(key); },
    };
    const other = createWalletMetadata({ storage, scope: ["app-test"] });
    other.activate("wallet-a");
    const faucetHistory = createFaucetHistory({ storage: other.bind() });
    await faucetHistory.update(list => ({ rows: list.filter(entry => !entry.faucet), welcome: { address, created } }));
    assert.deepEqual(JSON.parse(other.getItem("glass_faucet_welcome")), { address, created });
    assert.deepEqual(JSON.parse(other.getItem("glass_requests")), []);
    assert.equal(app.faucetState().welcomed, null, "the other tab's storage events have not hydrated this tab yet");

    await app.fill("Name", "Alice renamed"); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts")).alice.name, "Alice renamed");
    assert.deepEqual(JSON.parse(other.getItem("glass_faucet_welcome")), { address, created },
      "the actual stale contact updater cannot touch the wallet-owned welcome marker");
    assert.deepEqual(JSON.parse(other.getItem("glass_requests")), [], "the completed ask stays removed");
    await app.settle(() => {
      for (const key of events) window.dispatchEvent(new window.StorageEvent("storage", { key }));
    });
    assert.equal(app.faucetState().welcomed, created, "the welcome metadata event hydrates the already open tab");
    assert.equal(app.faucetState().ask, null);
    saved = new Map(app.stored);
  } finally { await app.close(); }

  const reloaded = await harness({ faucet: {}, seed({ stored }) {
    for (const [key, value] of saved) stored.set(key, value);
  } });
  try {
    await reloaded.activate("wallet-a");
    assert.equal(reloaded.faucetState().welcomed, created, "reload keeps the received welcome provenance");
    assert.equal(reloaded.faucetState().ask, null);
    assert.deepEqual(reloaded.faucetSubmissions, [], "reading durable welcome state never submits another welcome");
  } finally { await reloaded.close(); }
});


test("real App faucet: Send contacts keeps only the current wallet's marked Faucet across replacement", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      "faucet-retired-one": { name: "Retired Faucet one", faucet: true },
      "faucet-retired-two": { name: "Retired Faucet two", faucet: true },
      "ordinary-faucet": { name: "Faucet", request: "ordinary-faucet-request" },
      alice: { name: "Alice", request: "alice-request" },
    }));
  } });
  const markedRows = () => [...app.host.querySelectorAll("button")].filter(button => button.textContent === "FaucetNo payment request");
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    assert.equal(markedRows().length, 1);
    assert.doesNotMatch(app.host.textContent, /Retired Faucet one|Retired Faucet two/);
    assert.ok(app.button("Faucetordinary-f…ary-faucet"), "an ordinary contact named Faucet stays visible");
    assert.ok(app.button("Alicealice…alice"));
    await app.click(markedRows()[0]);
    await app.fill("Name", "Wallet A faucet"); await app.click("Save");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["faucet-wallet-a"].name, "Wallet A faucet",
      "the visible marked Faucet row belongs to the active wallet");

    await app.activate("wallet-b");
    await app.click("Send");
    assert.equal(markedRows().length, 1, "another wallet adds no stale marked Faucet row to Send");
    assert.doesNotMatch(app.host.textContent, /Wallet A faucet|Retired Faucet one|Retired Faucet two/);
    assert.ok(app.button("Faucetordinary-f…ary-faucet"));
    assert.ok(app.button("Alicealice…alice"));
    const kept = JSON.parse(app.stored.get("glass_contacts"));
    assert.equal(kept["faucet-wallet-a"].name, "Wallet A faucet", "filtering preserves prior-wallet history labels");
    assert.equal(kept["faucet-retired-one"].name, "Retired Faucet one");
    assert.equal(kept["faucet-retired-two"].name, "Retired Faucet two");
    assert.equal(kept["faucet-wallet-b"].faucet, true);
    assert.deepEqual(app.faucetSubmissions, []);
  } finally { await app.close(); }
});

test("real App faucet: Send hides marked Faucet contacts until the initial wallet address is known", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      "faucet-wallet-a": { name: "Faucet", faucet: true },
      "faucet-retired": { name: "Retired Faucet", faucet: true },
      "ordinary-faucet": { name: "Faucet", request: "ordinary-faucet-request" },
      alice: { name: "Alice", request: "alice-request" },
    }));
  } });
  const markedRows = () => [...app.host.querySelectorAll("button")].filter(button => button.textContent === "FaucetNo payment request");
  try {
    await app.click("Send");
    assert.equal(markedRows().length, 0, "no marked contact is current before wallet activation");
    assert.doesNotMatch(app.host.textContent, /Retired Faucet/);
    assert.ok(app.button("Faucetordinary-f…ary-faucet"));
    assert.ok(app.button("Alicealice…alice"));
    assert.deepEqual(app.faucetRequests, []);
    await app.activate("wallet-a");
    assert.equal(markedRows().length, 1, "the current contact appears when its address is resolved");
    assert.doesNotMatch(app.host.textContent, /Retired Faucet/);
    assert.equal(Object.keys(JSON.parse(app.stored.get("glass_contacts"))).length, 4, "the view does not delete archived labels");
    assert.deepEqual(app.faucetSubmissions, []);
  } finally { await app.close(); }
});


test("real App faucet: hidden prior-wallet Faucet names do not block saving the current contact", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      "faucet-retired-one": { name: "Faucet", faucet: true },
      "faucet-retired-two": { name: "Faucet", faucet: true },
      alice: { name: "Alice", request: "alice-request" },
    }));
  } });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    const current = [...app.host.querySelectorAll("button")].find(button => button.textContent === "FaucetNo payment request");
    assert.ok(current);
    await app.click(current);
    assert.equal(app.host.querySelector('input[aria-label="Name"]').value, "Faucet");
    await app.click("Save");
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null,
      "an invisible prior-wallet contact must not reject the unchanged current Faucet name");
    const kept = JSON.parse(app.stored.get("glass_contacts"));
    assert.equal(kept["faucet-wallet-a"].name, "Faucet");
    assert.equal(kept["faucet-retired-one"], undefined);
    assert.equal(kept["faucet-retired-two"], undefined);
    await app.click("Edit Alice"); await app.fill("Name", "Faucet"); await app.click("Save");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "a visible contact still reserves its name");
    assert.equal(JSON.parse(app.stored.get("glass_contacts")).alice.name, "Alice");
  } finally { await app.close(); }
});

test("real App faucet: Request contact names ignore hidden Faucet labels and retain visible collisions", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      retired: { name: "Alice", faucet: true }, bob: { name: "Bob", request: "bob" },
    }));
  } });
  try {
    await app.activate("wallet-b");
    await app.click("Request"); await app.click("Contacts");
    assert.equal(app.button("Edit Alice"), undefined, "the prior wallet's marked Faucet is hidden");
    await app.click("Add contact");
    await app.fill("Name", "Alice"); await app.fill("Contact link or payment request", "alice-new"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), false, "a hidden label must not block the save");
    const kept = JSON.parse(app.stored.get("glass_contacts"));
    assert.equal(kept["alice-new"].name, "Alice");
    assert.deepEqual(kept.retired, { name: "Alice", faucet: true }, "the saved history label remains intact");
    assert.ok(app.button("Edit Alice"), "the new ordinary contact is visible in Request");

    await app.fill("Request from", "Alice");
    assert.equal(app.button("Edit Bob"), undefined, "the text search hides Bob's row");
    await app.click("Edit Alice"); await app.fill("Name", "Bob"); await app.click("Save");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "ordinary contacts still reserve names when filtered by a text search");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-new"].name, "Alice");
  } finally { await app.close(); }
});

test("real App faucet: Request reserves the current Faucet name without duplicating Send's row", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      retired: { name: "Faucet", faucet: true },
      alice: { name: "Alice", request: "alice-request" },
    }));
  } });
  try {
    await app.activate("wallet-b");
    assert.equal(app.faucetState().address, "faucet-wallet-b");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["faucet-wallet-b"].faucet, true);
    await app.click("Request"); await app.click("Contacts"); await app.click("Add contact");
    await app.fill("Name", "Faucet"); await app.fill("Contact link or payment request", "another-faucet-request"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), true,
      "the current wallet's Faucet still reserves its name in Request");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["another-faucet-request"], undefined);
    await app.click("Back"); await app.click("Send");
    const faucetRows = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "FaucetNo payment request");
    assert.equal(faucetRows.length, 1, "Send has only the existing current Faucet row");
    assert.ok(app.button("Alicealice…alice"));
    assert.equal(JSON.parse(app.stored.get("glass_contacts")).retired, undefined);
  } finally { await app.close(); }
});

test("real App faucet: Request protects existing Faucet names before its active address is resolved", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      "faucet-wallet-b": { name: "Faucet", faucet: true },
      retired: { name: "Retired wallet", faucet: true },
    }));
  } });
  try {
    assert.equal(app.metadata.identity, null);
    assert.equal(app.faucetState().address, null);
    await app.click("Request"); await app.click("Contacts"); await app.click("Add contact");
    await app.fill("Name", "Faucet"); await app.fill("Contact link or payment request", "another-faucet-request"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), true,
      "loading must not treat every stored Faucet as belonging to an older wallet");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["another-faucet-request"], undefined);
    await app.activate("wallet-b");
    assert.equal(app.faucetState().address, "faucet-wallet-b");
    await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), true,
      "the same existing Faucet reserves its name after activation too");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["another-faucet-request"], undefined);
  } finally { await app.close(); }
});

test("real App faucet: Send protects existing Faucet names while its wallet address is loading", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      "faucet-wallet-b": { name: "Faucet", faucet: true },
      retired: { name: "Retired Faucet", faucet: true },
    }));
  } });
  try {
    assert.equal(app.metadata.identity, null);
    assert.equal(app.faucetState().address, null);
    await app.click("Send"); await app.click("Add contact");
    await app.fill("Name", "Bob"); await app.fill("Contact link or payment request", "bob-new"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), false,
      "loading still permits an ordinary contact with an unused name");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["bob-new"].name, "Bob");

    await app.click("Add contact");
    await app.fill("Name", "Faucet"); await app.fill("Contact link or payment request", "new-faucet"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), true,
      "an unresolved address must not remove the stored current Faucet's name guard");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["new-faucet"], undefined);
    await app.activate("wallet-b");
    assert.equal(app.faucetState().address, "faucet-wallet-b");
    await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), true,
      "the current Faucet retains its name after activation");
    await app.click("Back");
    const faucetRows = [...app.host.querySelectorAll("button")].filter(button => button.textContent.startsWith("Faucet"));
    assert.equal(faucetRows.length, 1, "activation shows one current Faucet rather than a newly saved duplicate");
    assert.ok(app.button("Bobbob-new…bob-new"));
    assert.doesNotMatch(app.host.textContent, /Retired Faucet/);
    assert.deepEqual(JSON.parse(app.stored.get("glass_contacts")).retired, { name: "Retired Faucet", faucet: true });
  } finally { await app.close(); }
});

test("real App: Send ignores retired Faucet names when no faucet is configured", async () => {
  const app = await harness({ seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({
      retired: { name: "Alice", faucet: true },
      bob: { name: "Bob", request: "bob-request" },
    }));
  } });
  try {
    await app.activate("wallet-b");
    await app.click("Send");
    assert.equal(app.button("Edit Alice"), undefined, "retired marked contacts remain hidden without a configured faucet");
    assert.ok(app.button("Edit Bob"));
    await app.click("Add contact");
    await app.fill("Name", "Alice"); await app.fill("Contact link or payment request", "alice-new"); await app.click("Save");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), false,
      "an address that will never resolve cannot reserve a hidden retired name");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-new"].name, "Alice");
    assert.deepEqual(JSON.parse(app.stored.get("glass_contacts")).retired, { name: "Alice", faucet: true });
    await app.click("Edit Alice"); await app.fill("Name", "Bob"); await app.click("Save");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "ordinary visible contacts still reserve their names");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-new"].name, "Alice");
  } finally { await app.close(); }
});

test("real App faucet: Request still protects a hidden Faucet contact's address", async () => {
  const app = await harness({ faucet: {}, seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ retired: { name: "Old wallet", faucet: true } }));
  } });
  try {
    await app.activate("wallet-b");
    await app.click("Request"); await app.click("Contacts"); await app.click("Add contact");
    await app.fill("Name", "Carol"); await app.fill("Contact link or payment request", "retired"); await app.click("Save");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "name filtering must not relax address uniqueness");
    assert.deepEqual(JSON.parse(app.stored.get("glass_contacts")).retired, { name: "Old wallet", faucet: true });
  } finally { await app.close(); }
});

test("real App: Request keeps marked contact name validation when no faucet is configured", async () => {
  const app = await harness({ seed({ stored }) {
    stored.set("glass_contacts", JSON.stringify({ retired: { name: "Alice", faucet: true } }));
  } });
  try {
    await app.activate("wallet-b");
    await app.click("Request"); await app.click("Contacts");
    assert.ok(app.button("Edit Alice"), "without a special faucet row this stored contact is visible");
    await app.click("Add contact");
    await app.fill("Name", "Alice"); await app.fill("Contact link or payment request", "alice-new"); await app.click("Save");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'));
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))["alice-new"], undefined);
  } finally { await app.close(); }
});

test("real App faucet: a successful retry restores the address, contact label and welcome after startup lookup fails", async () => {
  const app = await harness({ faucet: {} });
  const address = "faucet-wallet-b";
  let failed = true;
  app.wallet.faucetRequest = async () => {
    if (failed) throw new Error("Transient faucet address storage failure");
    return address;
  };
  try {
    await app.activate("wallet-b");
    assert.equal(app.faucetState().address, null);
    assert.equal(JSON.parse(app.stored.get("glass_contacts") ?? "{}")[address], undefined);
    failed = false;
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    assert.equal(app.faucetState().address, address, "the explicit retry heals the active address without reload");
    assert.equal(JSON.parse(app.stored.get("glass_contacts"))[address].name, "Faucet");
    assert.equal(app.faucetState().ask.state, "queued");
    app.wallet.getHistory = async () => ({
      transfers: [{ id: "incoming-welcome", coin: "ab".repeat(32), direction: "INCOMING", counterparty: address,
        status: "PRECONFIRMED", amount: 5, created: "2026-11-15T00:00:00.000Z" }],
      requested: [], publicationFailure: null,
    });
    await app.emit();
    assert.equal(app.faucetState().ask, null);
    assert.ok(app.faucetState().welcomed, "Request can now use the saved welcome to offer recovery");
    assert.equal(JSON.parse(app.metadata.getItem("glass_faucet_welcome")).address, address);
    await app.click("Send");
    assert.ok(app.button("FaucetNo payment request"), "the current Faucet is visible in Send after the lookup recovers");
  } finally { await app.close(); }
});

test("real App faucet: cancelled retries reuse one unfinished receiver per provider and keep the welcome separate", async () => {
  const app = await harness({ faucet: {} });
  const ask = async provider => act(async () => { await app.faucetState().onAsk(provider ? { provider, navigate: app.faucetNavigate } : undefined); await tick(); });
  const cancel = async () => act(async () => { window.dispatchEvent(new window.PageTransitionEvent("pageshow", { persisted: true })); await tick(); });
  try {
    await app.activate("wallet-a");
    await ask();
    const welcome = app.faucetState().ask;
    await ask("github");
    const github = app.faucetState().ask;
    await cancel();
    await ask("x");
    const x = app.faucetState().ask;
    await cancel();
    assert.notEqual(github.address, welcome.address);
    assert.notEqual(x.address, github.address);
    for (const provider of ["github", "x", "github", "x", "github"]) {
      const original = provider === "github" ? github : x;
      await ask(provider);
      const retried = app.faucetState().ask;
      assert.equal(retried.request, original.request, "restarting the same unfinished claim cannot issue another address");
      assert.equal(retried.created, original.created);
      assert.deepEqual(retried.before, original.before);
      assert.notEqual(retried.attempt, original.attempt, "the OAuth return still has a fresh attempt guard");
      await cancel();
    }
    assert.equal(new Set(app.faucetRequests.filter(value => value.startsWith("claim-"))).size, 2);
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 3, "retries replace their logical claim while preserving the other provider and welcome");
    assert.equal(rows.find(row => row.attempt === welcome.attempt).state, "queued");
    assert.deepEqual(Object.keys(JSON.parse(app.stored.get("glass_contacts"))).sort(), [welcome.address, github.address, x.address].sort(),
      "cancelled attempts cannot accumulate hidden Faucet contacts");
    await app.click("Send");
    assert.equal([...app.host.querySelectorAll("button")].filter(button => button.textContent.startsWith("Faucet")).length, 1);

    app.wallet.getHistory = async () => ({ transfers: [{
      id: "github-payment", coin: "b".repeat(64), direction: "INCOMING", counterparty: github.address,
      status: "COMPLETED", amount: 100, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], publicationFailure: null });
    await app.emit({ type: "transfer_claimed" }, 0);
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests")).some(row => row.address === github.address), false);
    assert.ok(JSON.parse(app.stored.get("glass_contacts"))[github.address],
      "settling before Activity refreshes must not discard the incoming payment's Faucet label");
    await app.emit();
    assert.equal(app.faucetState().welcomed, null, "a successful claim still cannot settle the separate welcome");
    await ask("github");
    assert.notEqual(app.faucetState().ask.address, github.address, "a paid receiver is retired before a new logical claim");
    const nextClaim = app.faucetState().ask;
    assert.ok(JSON.parse(app.stored.get("glass_contacts"))[github.address], "the visible paid claim keeps its label");
    const paidHistory = await app.wallet.getHistory();
    app.wallet.getHistory = async limit => ({ ...paidHistory, transfers: limit === 20 ? [] : paidHistory.transfers });
    await app.emit();
    const bounded = JSON.parse(app.stored.get("glass_contacts"));
    assert.equal(bounded[github.address], undefined, "a paid claim outside Activity no longer leaves a hidden contact");
    for (const address of [welcome.address, x.address, nextClaim.address]) assert.equal(bounded[address].faucet, true);
    await app.activate("wallet-b");
    await app.emit();
    assert.deepEqual(Object.keys(JSON.parse(app.stored.get("glass_contacts"))), ["faucet-wallet-b"],
      "replacing the wallet removes its generated Faucet contacts after current history loads");
  } finally { await app.close(); }
});

test("real App faucet: a paid legacy welcome reconciles through read-only status without another challenged ask", async () => {
  const canonical = "faucet-wallet-a";
  const coin = "c".repeat(64), inspected = [];
  const legacy = { ...request(canonical, "", 100), faucet: true, provider: "github", state: "failed",
    attempt: "legacy-shared-claim", before: [] };
  const app = await harness({ faucet: { inspect: value => { inspected.push(value); return [coin]; } }, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([legacy]));
  } });
  try {
    await app.activate("wallet-a");
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    assert.deepEqual(app.faucetSubmissions, [canonical]);
    assert.equal(app.faucetState().ask.state, "queued");
    assert.equal(app.faucetState().ask.ambiguous, true);
    app.wallet.getHistory = async () => ({ transfers: [{
      id: "paid-welcome", coin, direction: "INCOMING", counterparty: canonical,
      status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], publicationFailure: null });
    await app.emit({ type: "transfer_claimed" });
    assert.deepEqual(inspected, [canonical]);
    assert.deepEqual(app.faucetSubmissions, [canonical], "receiving a proof does not submit another challenged welcome");
    assert.equal(app.faucetState().ask.attempt, legacy.attempt);
    assert.equal(app.faucetState().ask.state, "failed", "the exact welcome cannot be assigned to the legacy claim");
    assert.ok(app.faucetState().welcomed);
    assert.equal(JSON.parse(app.metadata.getItem("glass_faucet_welcome")).address, canonical);
    assert.equal([...app.host.querySelectorAll('button[aria-label="Remove this ask"]')].length, 1,
      "settling one of two same-request legacy asks leaves exactly the surviving Activity row");
    await app.emit();
    assert.deepEqual(inspected, [canonical], "a settled welcome is not inspected again on later refreshes");
  } finally { await app.close(); }
});

// Payouts are collected for as long as the service owes this wallet any
// (web/README.md, Tips): a handle bound to another wallet mid-claim is
// linked here no more, yet its payout, still arriving, is collected on each
// later sync until the service says nothing is owed to this wallet there.
test("real App: a payout still arriving is collected after the handle moves to another wallet", async () => {
  const calls = [];
  let owed = true;
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      if (!owed) throw Object.assign(new Error("key"), { namesCode: "key" });
      return [{ escrow: "e".repeat(64), address: "a".repeat(64), amount: 35, state: "arriving" }];
    },
    // Another wallet holds @max now.
    topUp: async handle => { calls.push(["topUp", handle]); throw Object.assign(new Error("key"), { namesCode: "key" }); },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", JSON.stringify("max"));
  } });
  // A sync an hour on: past the tips' and the top-up's intervals.
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "max"], ["topUp", "max"]]);
    assert.equal(app.metadata.getItem("glass_x_handle"), "null", "linked no more");
    assert.equal(app.metadata.getItem("glass_x_owed"), '["max"]');
    await sync();
    assert.deepEqual(calls.at(-1), ["collect", "max"], "collected on though no longer linked");
    // Credited and acknowledged: the service owes this wallet nothing there.
    owed = false;
    await sync();
    assert.equal(app.metadata.getItem("glass_x_owed"), "[]");
    const before = calls.length;
    await sync();
    assert.equal(calls.length, before, "nothing is asked for a handle owed nothing");
  } finally { await app.close(); }
});

// A wallet restored here is asked once which X handle it linked
// (web/README.md, Tips): the restore saves the question in its metadata
// (client-wallet.js), `seedAsked` here. A handle entered has the sync take
// up the addresses the wallet's uploads named (`recover`) until that
// succeeds, across reloads, and then ask the service whether the key holds
// the handle (`account`); none entered, nothing is asked of the service on
// its own. `calls` records the service's side.
// The install marker of the wallet session `view` names, as the adapter
// tells it (`names.install`): in this harness, `install-<owner>`, the
// marker `seedAsked` saves its questions under.
function restoringNames(calls, { reachable = () => true, bound = () => true, owed = () => [] } = {}) {
  return {
    install: (view) => (view?.owner ? `install-${view.owner}` : null),
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => { calls.push(["collect", handle]); return []; },
    collectOwed: async () => { calls.push(["collectOwed"]); return owed(); },
    topUp: async handle => { calls.push(["topUp", handle]); },
    recover: async () => {
      calls.push(["recover"]);
      if (!reachable()) throw Object.assign(new Error("out of reach"), { namesCode: "unreachable" });
      return true;
    },
    account: async handle => {
      calls.push(["account", handle]);
      if (!bound()) throw Object.assign(new Error("key"), { namesCode: "key" });
      return { handle };
    },
  };
}
const RESTORE_KEY = "glass_x_restore";
const seedAsked = (...owners) => ({ stored }) => {
  for (const owner of owners) stored.set(metadataKey(owner, RESTORE_KEY), restoreSaved(restoreAsked(`install-${owner}`)));
};
// The state of the question saved (`"ask"`, `"none"`, `"owed"`), or null.
const savedState = (text) => restoreQuestion(text)?.state ?? null;
const askedAboutHandle = app => app.host.textContent.includes("If you linked an X handle to this wallet, enter it so tips sent to it are found again.");
const recovers = calls => calls.filter(([call]) => call === "recover").length;
// A sync an hour on: past the tips' and the top-up's intervals.
function syncing(app, clock) { return async () => { clock.later += 60 * 60 * 1000; await app.emit(); }; }

test("real App: a wallet made here is never asked about a handle, nor recovers on its own", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later });
  try {
    await app.activate("wallet-a"); await app.emit();
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.equal(askedAboutHandle(app), false);
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

test("real App: a restored wallet is asked once, and the question survives a reload unanswered", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(askedAboutHandle(app));
    assert.ok(app.button("Find my tips") && app.button("I didn't link one"));
    await syncing(app, clock)();
    assert.equal(recovers(calls), 0, "nothing is recovered before an answer");
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.ok(askedAboutHandle(reloaded), "asked again after the reload");
    assert.equal(recovers(calls), 0);
  } finally { await reloaded?.close(); }
});

test("real App: a handle that is not one is refused in the question, and nothing is saved", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handle", "max-1");
    await app.click("Find my tips");
    assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/);
    assert.ok(askedAboutHandle(app), "still asked");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

// The question's field shows what was typed and reads it once: a second
// `@` or a space inside is refused, never read as `max`.
test("real App: the question refuses a malformed handle as typed", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    for (const value of ["@@max", "@ max"]) {
      await app.fill("X handle", value);
      assert.equal(app.host.querySelector('input[aria-label="X handle"]').value, value, "shown as typed");
      await app.click("Find my tips");
      assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/, value);
      assert.ok(askedAboutHandle(app), "still asked");
      assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    }
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

// The question reads the whole handle pasted: `@` and 15 characters fit,
// and one too long is refused, never saved as a shorter one.
test("real App: the question refuses a handle too long rather than recover a shorter one", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    const field = app.host.querySelector('input[aria-label="X handle"]');
    assert.ok(field.maxLength === -1 || field.maxLength >= 16, "the field does not cut a pasted @handle short");
    await app.fill("X handle", "abcdefghijklmnop");
    await app.click("Find my tips");
    assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/);
    assert.ok(askedAboutHandle(app), "still asked");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    await app.fill("X handle", "@abcdefghijklmno");
    await app.click("Find my tips");
    assert.equal(askedAboutHandle(app), false);
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => call === "account"), [["account", "abcdefghijklmno"]], "the handle pasted, whole");
  } finally { await app.close(); }
});

// The handle the key still holds: recovered first, retried after a failure
// and after a reload, then linked, collected for and topped up, and no
// more recovery once it succeeded.
test("real App: a handle entered after a restore recovers until it succeeds, across a reload, then is linked", async () => {
  const calls = [];
  let reachable = false;
  const clock = { later: 0 };
  const names = () => restoringNames(calls, { reachable: () => reachable });
  const app = await harness({ initiallyActive: "wallet-a", names: names(), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handle", "@Max");
    await app.click("Find my tips");
    await app.emit();
    assert.equal(askedAboutHandle(app), false, "answered");
    assert.deepEqual(restoreQuestion(app.metadata.getItem(RESTORE_KEY)), { state: "owed", handle: "max", install: "install-wallet-a" }, "recovery owed, under the restore that asked");
    assert.equal(recovers(calls), 1);
    assert.equal(calls.some(([call]) => call === "account"), false, "the handle is asked about only once recovered");
    await syncing(app, clock)();
    assert.equal(recovers(calls), 2, "asked again after a failure");
    assert.equal(app.metadata.getItem("glass_x_handle"), null, "nothing linked yet");
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(recovers(calls), 3, "and again after a reload");
    assert.equal(askedAboutHandle(reloaded), false, "not asked again");
    reachable = true;
    calls.length = 0;
    await reloaded.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.deepEqual(calls.slice(0, 3), [["recover"], ["collectOwed"], ["account", "max"]]);
    assert.equal(reloaded.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(reloaded.metadata.getItem("glass_x_handle"), JSON.stringify("max"), "linked: the key holds it");
    assert.ok(calls.some(([call, handle]) => call === "collect" && handle === "max"), "collected for");
    assert.ok(calls.some(([call, handle]) => call === "topUp" && handle === "max"), "and topped up");
    await reloaded.click("Request");
    await reloaded.click("Request settings");
    assert.match(reloaded.host.textContent, /@max/, "shown as linked");
    const before = recovers(calls);
    await reloaded.emit({ type: "balance_update" }, 310);
    await reloaded.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(recovers(calls), before, "not once it succeeded");
  } finally { await reloaded?.close(); }
});

test("real App: a handle entered that the key does not hold is not linked, and recovery still runs", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { bound: () => false }), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handle", "maxx");
    await app.click("Find my tips");
    await app.emit();
    assert.deepEqual(calls.slice(0, 3), [["recover"], ["collectOwed"], ["account", "maxx"]]);
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "not asked again");
    assert.equal(app.metadata.getItem("glass_x_handle"), null, "no link");
    assert.equal(app.metadata.getItem("glass_x_owed"), JSON.stringify(["maxx"]), "collected on until the service says nothing is owed");
    assert.equal(calls.some(([call]) => call === "topUp"), false);
    assert.match(app.host.textContent, /@maxx is not linked to this wallet\. Sign in with X to link it\./);
    assert.ok(app.button("Link X handle"));
  } finally { await app.close(); }
});

// Collected by the key alone, a payout owed under a handle this browser
// never knew is brought in, and one still arriving, or credited without the
// service confirming its acknowledgement, keeps its handle collected on
// until the service lets it go.
test("real App: a restore collects what the key is owed under any handle", async () => {
  const calls = [];
  const owed = () => [
    { escrow: "e".repeat(64), handle: "oldname", address: "a".repeat(64), amount: 45, state: "arriving" },
    { escrow: "f".repeat(64), handle: "other", address: "b".repeat(64), amount: 5, state: "credited", acknowledged: true },
    { escrow: "d".repeat(64), handle: "untold", address: "c".repeat(64), amount: 7, state: "credited", acknowledged: false },
  ];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { owed }), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handle", "max");
    await app.click("Find my tips");
    await app.emit();
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(app.metadata.getItem("glass_x_handle"), JSON.stringify("max"));
    assert.equal(app.metadata.getItem("glass_x_owed"), JSON.stringify(["oldname", "untold"]), "the handles of payouts not settled are collected on");
    assert.ok(calls.some(([call, handle]) => call === "collect" && handle === "oldname"));
  } finally { await app.close(); }
});

test("real App: I didn't link one is saved, and the wallet never recovers on its own", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("I didn't link one");
    assert.equal(askedAboutHandle(app), false);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "none");
    await syncing(app, clock)(); await syncing(app, clock)();
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(askedAboutHandle(reloaded), false, "not asked again");
    assert.equal(recovers(calls), 0);
    assert.equal(calls.some(([call]) => call === "collectOwed"), false, "nor collects by key");
  } finally { await reloaded?.close(); }
});

// An answer the browser cannot save is not swallowed: the question says
// so and offers Not now, which puts it off for this page while it stays
// saved as asked, so a reload asks again.
test("real App: an answer that cannot be saved is shown, and the question can be put off", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    app.blockRestoreWrites();
    await app.click("I didn't link one");
    assert.match(app.host.textContent, /This browser could not save your answer\. Free some browser storage, then try again\./);
    assert.ok(askedAboutHandle(app), "still asked");
    await app.click("Not now");
    assert.equal(askedAboutHandle(app), false, "put off for this page");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    await app.close();
    app.recover();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.ok(askedAboutHandle(reloaded), "asked again after a reload");
  } finally { await reloaded?.close(); }
});

// A question the restore could not save is held by the page for the
// wallet it was asked for: shown, saying it is not saved, and written as
// soon as storage takes it.
test("real App: a question the restore could not save is shown and saved once storage takes it", async () => {
  const calls = [];
  let held = null;
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.owner === held.owner && view?.epoch === held.epoch ? restoreAsked(`install-${view.owner}`) : null),
    forgetAsk: (view) => { if (held && view?.owner === held.owner && view?.epoch === held.epoch) held = null; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a");
    held = { owner: app.metadata.identity, epoch: app.metadata.epoch };
    app.blockRestoreWrites();
    await app.emit();
    assert.ok(askedAboutHandle(app), "asked though nothing is saved");
    assert.match(app.host.textContent, /This browser could not save this question/);
    assert.equal(app.metadata.getItem(RESTORE_KEY), null);
    app.recover();
    await app.emit({ type: "balance_update" }, 310);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "saved once storage takes it");
    assert.equal(held, null, "held no more");
    assert.ok(askedAboutHandle(app));
    assert.doesNotMatch(app.host.textContent, /This browser could not save this question/);
  } finally { await app.close(); }
});

// A wallet restored again over an earlier restore of itself is asked
// afresh: an answer the earlier restore saved ("I didn't link one") settles
// only that restore's question, so the new one, held unsaved, is shown,
// kept through every refresh, and saved once storage takes it.
test("real App: an earlier restore's answer does not settle a later restore's question", async () => {
  const calls = [];
  let held = null;
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.owner === held.owner && view?.epoch === held.epoch ? restoreAsked(`install-${view.owner}`) : null),
    forgetAsk: (view) => { if (held && view?.owner === held.owner && view?.epoch === held.epoch) held = null; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names, seed: ({ stored }) => stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "none", install: "install-earlier" })) });
  try {
    await app.activate("wallet-a");
    held = { owner: app.metadata.identity, epoch: app.metadata.epoch };
    app.blockRestoreWrites();
    await app.emit();
    assert.ok(askedAboutHandle(app), "the new restore's question is asked");
    await app.emit({ type: "balance_update" }, 310);
    assert.ok(askedAboutHandle(app), "and still asked after a refresh");
    assert.ok(held, "still held");
    app.recover();
    await app.emit({ type: "balance_update" }, 310);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "saved once storage takes it");
    assert.ok(askedAboutHandle(app));
  } finally { await app.close(); }
});

// The sync goes by the same question the page shows: a later restore's
// question, held unsaved, stands over the recovery an earlier restore of
// the wallet saved as owed, so nothing is recovered for that earlier
// handle until the user answers the question shown.
test("real App: a later restore's question held unsaved stops an earlier restore's recovery", async () => {
  const calls = [];
  // Held for the restored wallet's session from the first: the restore
  // asked before the page's first sync.
  let held = true;
  const clock = { later: 0 };
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.owner === "wallet-a" ? restoreAsked(`install-${view.owner}`) : null),
    forgetAsk: (view) => { if (view?.owner === "wallet-a") held = false; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + clock.later, seed: ({ stored }) => stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "owed", handle: "old", install: "install-earlier" })) });
  try {
    app.blockRestoreWrites();
    await app.activate("wallet-a");
    await app.emit();
    assert.ok(askedAboutHandle(app), "the new restore's question is shown");
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.ok(askedAboutHandle(app), "and still asked");
    assert.deepEqual(calls.filter(([call]) => ["recover", "collectOwed", "account"].includes(call)), [], "nothing recovered for the earlier handle");
  } finally { await app.close(); }
});

// An answer an earlier restore saved stands only under that restore's
// install marker. Another tab's restore of the same wallet wrote a new one,
// and the question it asked is held in that tab alone (it could not be
// saved): this tab, holding no question, neither shows the earlier answer
// nor recovers, collects or tops up for its handle.
test("real App: an earlier restore's saved answer does nothing once the wallet is installed again", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: ({ stored }) => {
    stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "owed", handle: "old", install: "install-earlier" }));
  } });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.equal(askedAboutHandle(app), false, "no question stands here");
    assert.deepEqual(calls.filter(([call, handle]) => ["recover", "collectOwed", "account"].includes(call) || handle === "old"), [], "nothing recovered for the earlier handle");
    assert.equal(app.metadata.getItem("glass_x_handle"), null);
  } finally { await app.close(); }
});

// A recovery that answers after the user linked another handle keeps the
// newer link: the typed handle is only collected on.
test("real App: a recovery answering after another link keeps that link", async () => {
  const calls = [];
  let release = null;
  const gate = new Promise((resolve) => { release = resolve; });
  const names = { ...restoringNames(calls), collectOwed: async () => { calls.push(["collectOwed"]); await gate; return []; } };
  const app = await harness({ initiallyActive: "wallet-a", names, seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handle", "max");
    await app.click("Find my tips");
    await app.settle(() => {
      app.stored.set(metadataKey(app.metadata.identity, "glass_x_handle"), JSON.stringify("newer"));
      release();
    });
    await app.emit();
    assert.equal(app.metadata.getItem("glass_x_handle"), JSON.stringify("newer"), "the newer link stays");
    assert.equal(app.metadata.getItem("glass_x_owed"), JSON.stringify(["max"]), "the typed handle is collected on");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
  } finally { await app.close(); }
});

// The answer is bound to the wallet it was given for: one whose save waits
// while another wallet is installed is refused, and neither wallet's
// question is answered by it.
test("real App: an answer for one wallet is not applied to another installed meanwhile", async () => {
  const calls = [];
  let hold = false, release = null;
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-b", "wallet-a"), transact(apply) {
    if (!hold) return Promise.resolve().then(apply);
    hold = false;
    return new Promise((resolve, reject) => { release = () => { try { resolve(apply()); } catch (e) { reject(e); } }; });
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(askedAboutHandle(app));
    await app.fill("X handle", "max");
    hold = true;
    await app.click("Find my tips");
    assert.ok(release, "the answer's save waits its turn");
    await app.activate("wallet-b");
    await app.settle(() => release());
    await app.emit();
    assert.equal(savedState(app.stored.get(metadataKey("wallet-b", RESTORE_KEY))), "ask", "wallet B's question is its own");
    assert.ok(askedAboutHandle(app), "and is asked");
    assert.equal(app.metadata.getItem("glass_x_handle"), null);
    assert.equal(recovers(calls), 0, "nothing is recovered for either wallet");
  } finally { await app.close(); }
});

// The handle a link leaves is saved as owed before the link is cleared,
// in one transaction: a quota error on the owed list keeps the link, so the
// next sync still collects there, and its top-up, refused again, unlinks
// again: never neither record.
test("real App: a handle that moves stays linked until it is saved as owed", async () => {
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      return [{ escrow: "e".repeat(64), address: "a".repeat(64), amount: 35, state: "arriving" }];
    },
    // Another wallet holds @max now.
    topUp: async handle => { calls.push(["topUp", handle]); throw Object.assign(new Error("key"), { namesCode: "key" }); },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", JSON.stringify("max"));
  } });
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "max"], ["topUp", "max"]]);
    assert.equal(app.metadata.getItem("glass_x_owed"), null, "the owed list could not be saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), '"max"', "so the link is kept");
    // The next sync collects on the handle still linked, and saves the
    // unlink once its top-up is refused again, now that it can.
    app.recover();
    await sync();
    assert.equal(app.metadata.getItem("glass_x_owed"), '["max"]');
    assert.equal(app.metadata.getItem("glass_x_handle"), "null");
    assert.deepEqual(calls.slice(2), [["collect", "max"], ["topUp", "max"]], "collected on while still linked");
    await sync();
    assert.deepEqual(calls.slice(4), [["collect", "max"]], "and as owed, with no more top-ups");
  } finally { await app.close(); }
});

// The X sign-in coming back to this tab for @max: the app opens the claim
// over the wallet and links and claims at once. `names` is the service's
// side, each call recorded in `calls`.
// `mark`: the sign-in's mark, by default begun for wallet A under the
// install marker this harness's wallet has (none: it never installs one).
async function signedInAs(handle, { names, seed = () => {}, clock, stored, blockRegistryWrites = false, mark = { owner: "wallet-a", install: null } }) {
  window.history.replaceState(null, "", `/#names=signed_in&code=AbCdEfGh12345&handle=${handle}`);
  return harness({ initiallyActive: "wallet-a", names, clock, stored, blockRegistryWrites, seed(context) {
    context.metadata.activate("wallet-a");
    context.session.setItem("glass_names_sign_in", JSON.stringify(mark));
    seed(context);
  } });
}

// `payout.credited`, read as each collection is made: whether the claim's
// payout is in the wallet yet.
function claimingNames(calls, payout = { credited: true }) {
  const escrow = "e".repeat(64);
  return {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    register: async () => { calls.push(["register"]); return { account: { handle: "max" } }; },
    topUp: async handle => { calls.push(["topUp", handle]); },
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return [{ escrow, amount: 35, state: "waiting" }]; },
    // Answered after the wallet's first sync has collected.
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      await new Promise(resolve => setTimeout(resolve, 100));
      calls.push(["claimed", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: 35, address: "a".repeat(64) }], payouts: [] };
    },
    // The wallet credits the claim's handoff as it claims; its collection
    // is what tells the service so (`received`).
    collect: async handle => {
      calls.push(["collect", handle]);
      const claimed = calls.some(c => c[0] === "claimTips");
      return claimed ? [{ escrow, address: "a".repeat(64), amount: 35, state: payout.credited ? "credited" : "arriving" }] : [];
    },
  };
}

// A claim's payout is credited as the claim takes its handoff, and the
// service is told so by the next collection: that runs right after the
// claim, not a sync interval later, so the payout does not stay listed
// for as long as the page is open without a reload.
test("real App: a claim's payout is collected, and so acknowledged, right after the claim", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls) });
  try {
    await app.activate("wallet-a"); await app.emit();
    const claimed = calls.findIndex(c => c[0] === "claimed");
    assert.ok(claimed >= 0, "claimed");
    assert.ok(calls.slice(claimed).some(c => c[0] === "collect" && c[1] === "max"), `collected after the claim: ${JSON.stringify(calls)}`);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A payout still arriving after the claim (its coin pending its sigil) is
// collected again on a refresh seconds later (`PAYOUT_CHECK_MS`), until it
// is credited: the wallet event of its landing brings the acknowledgement,
// not a later sync interval.
test("real App: a payout arriving after a claim is collected within seconds until credited", async () => {
  const calls = [];
  const payout = { credited: false };
  const names = claimingNames(calls, payout);
  let later = 0;
  const app = await signedInAs("max", { names, clock: () => Date.now() + later });
  const collected = () => calls.filter(c => c[0] === "collect").length;
  try {
    await app.activate("wallet-a"); await app.emit();
    let before = collected();
    later += 6000; await app.emit();
    assert.equal(collected(), before + 1, "collected again while arriving");
    before = collected();
    await app.emit();
    assert.equal(collected(), before, "at most every few seconds");
    // It lands: the next refresh credits it and stops asking.
    payout.credited = true;
    later += 6000; await app.emit();
    assert.equal(collected(), before + 1, "credited, and so acknowledged");
    before = collected();
    later += 6000; await app.emit();
    assert.equal(collected(), before, "nothing more until the next sync interval");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A sign-in whose login expired comes back to the wallet as
// `#names=expired`: the claim opens saying so, with Try again, which starts
// the sign-in afresh, and nothing is registered or claimed.
test("real App: an expired X sign-in opens the claim with Try again", async () => {
  const calls = [];
  window.history.replaceState(null, "", "/#names=expired");
  const names = { ...claimingNames(calls), loginUrl: async () => { calls.push(["loginUrl"]); return "https://names.test/login"; } };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /That sign-in expired or was used already\. Sign in again\./);
    assert.ok(app.button("Try again"), "the sign-in is offered again");
    assert.equal(window.location.hash, "", "the outcome is taken out of the address bar");
    assert.deepEqual(calls.filter(([call]) => call === "register" || call === "claimTips"), [], "nothing registered or claimed");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim's tips are confirmed by the wallet's collection of their payouts,
// not from Activity's page of the newest payments: 21 tips, each credited,
// with a newer payment besides, all arrive, though Activity shows only 20.
test("real App: every tip of a claim arrives, however few of its payments Activity shows", async () => {
  const calls = [];
  const tips = Array.from({ length: 21 }, (_, i) => ({ escrow: String(i).padStart(64, "e"), address: String(i).padStart(64, "a") }));
  const names = {
    ...claimingNames(calls),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return tips.map(({ escrow }) => ({ escrow, amount: 1, state: "waiting" })); },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: tips.map(({ escrow, address }) => ({ escrow, amount: 1, claimed: 1, address })), payouts: [] }; },
    collect: async handle => {
      calls.push(["collect", handle]);
      return calls.some(c => c[0] === "claimTips") ? tips.map(({ escrow, address }) => ({ escrow, handle, address, amount: 1, state: "credited", acknowledged: true })) : [];
    },
  };
  const app = await signedInAs("max", { names });
  const received = (counterparty, id) => ({ id: String(id), direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty, type: "TRANSFER" });
  // Newest first: an unrelated payment, then the tips' sweeps.
  const history = [received("b".repeat(64), 100), ...tips.map(({ address }, i) => received(address, i))];
  app.wallet.getHistory = async (limit = 20) => ({ transfers: history.slice(0, limit), requested: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "claimTips"), "claimed");
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /21 tips, .*arrived/);
    assert.doesNotMatch(app.host.textContent, /arriving/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Another copy of the wallet may issue the same next address and be paid
// there: a completed payment to a claim's address is no sign of its tip.
// Only the wallet crediting the tip's own payout (by its coin) is.
test("real App: an unrelated payment to a claim's address does not mark its tip arrived", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const address = "a".repeat(64);
  const names = {
    ...claimingNames(calls, { credited: false }),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return [{ escrow, amount: 4, state: "waiting" }]; },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: [{ escrow, amount: 4, claimed: 4, address }], payouts: [] }; },
  };
  const app = await signedInAs("max", { names });
  app.wallet.getHistory = async () => ({ transfers: [{ id: "1", direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty: address, type: "TRANSFER" }], requested: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arriving/);
    assert.doesNotMatch(app.host.textContent, /arrived/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The claim reads a fresh listing of its own: a tip arriving between the
// app's listing and the claim is claimed too, and counted.
test("real App: a tip listed only by the claim's own read is counted in its total", async () => {
  const calls = [];
  const first = "1".repeat(64);
  const second = "2".repeat(64);
  const names = {
    ...claimingNames(calls, { credited: false }),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return [{ escrow: first, amount: 4, state: "waiting" }]; },
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow: first, amount: 4, claimed: 4, address: "a".repeat(64) }, { escrow: second, amount: 5, claimed: 5, address: "b".repeat(64) }], payouts: [] };
    },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /2 tips, .*arriving/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Once every payout of a claim is credited the claim screen asks nothing
// more of the wallet: later balance updates read no whole history.
test("real App: a settled claim reads no whole history on later updates", async () => {
  const calls = [];
  const tips = Array.from({ length: 3 }, (_, i) => ({ escrow: String(i).padStart(64, "e"), address: String(i).padStart(64, "a") }));
  const names = {
    ...claimingNames(calls),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return tips.map(({ escrow }) => ({ escrow, amount: 1, state: "waiting" })); },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: tips.map(({ escrow, address }) => ({ escrow, amount: 1, claimed: 1, address })), payouts: [] }; },
    collect: async handle => {
      calls.push(["collect", handle]);
      return calls.some(c => c[0] === "claimTips") ? tips.map(({ escrow, address }) => ({ escrow, handle, address, amount: 1, state: "credited", acknowledged: true })) : [];
    },
  };
  const app = await signedInAs("max", { names });
  const received = (counterparty, id) => ({ id: String(id), direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty, type: "TRANSFER" });
  const history = tips.map(({ address }, i) => received(address, i));
  let whole = 0;
  app.wallet.getHistory = async (limit = 20) => {
    if (limit > 1000) whole += 1;
    return { transfers: history.slice(0, limit), requested: [], publicationFailure: null };
  };
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /3 tips, .*arrived/);
    const settled = whole;
    await app.emit({ type: "balance_update" });
    await app.emit({ type: "balance_update" });
    assert.equal(whole, settled, "no whole-history read once every payout is in");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim whose answer was lost is shown not claimed, but the service may
// have taken it: once a collection finds its payout credited in the wallet,
// the tip is confirmed, and the headline counts it, whatever the claim said.
test("real App: a tip whose claim answer was lost is confirmed once the wallet credits its payout", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const names = {
    ...claimingNames(calls),
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: null, error: "The tip service did not answer", namesCode: null, address: "a".repeat(64) }], payouts: [] };
    },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "claimTips"), "claimed");
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arrived/);
    assert.match(app.host.textContent, /Confirmed/);
    assert.doesNotMatch(app.host.textContent, /Not claimed/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Another tab (or this wallet's collection elsewhere in the browser)
// credits a claim's payout and tells the service, which then lists it no
// more: this tab still sees the tip in, by asking the wallet, whose saved
// state the other tab's credit is in, about the payout's coin. Once every
// row is settled, nothing more is asked.
test("real App: a payout credited in another tab is confirmed here, and asking stops once settled", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const coin = "c".repeat(64);
  const elsewhere = new Set();
  const names = {
    ...claimingNames(calls),
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: 35, coin, address: "a".repeat(64) }], payouts: [] };
    },
    // The other tab acknowledged it: this one's collections find nothing.
    collect: async handle => { calls.push(["collect", handle]); return []; },
    received: async coins => { calls.push(["received", ...coins]); return coins.filter(c => elsewhere.has(c)); },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arriving/);
    elsewhere.add(coin);
    await app.emit({ type: "wallet_changed" });
    assert.match(app.host.textContent, /1 tip, .*arrived/);
    const asked = calls.filter(c => c[0] === "received").length;
    await app.emit({ type: "wallet_changed" });
    await app.emit({ type: "balance_update" });
    assert.equal(calls.filter(c => c[0] === "received").length, asked, "nothing asked once settled");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Linking another handle saves the one it replaces as owed in the same
// transaction, before anything is claimed for it: when that save fails,
// nothing is saved or claimed and the claim says so; its retry, once
// storage allows, saves both and claims, and both handles are collected
// from then on, so neither's payouts are left behind.
test("real App: a handle linked in place of another is saved, with the other owed, before its claim", async () => {
  const calls = [];
  let later = 0;
  const app = await signedInAs("max", { names: claimingNames(calls), clock: () => Date.now() + later, seed({ metadata }) {
    metadata.setItem("glass_x_handle", JSON.stringify("old"));
  } });
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "register"), "registered");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "nothing claimed while the link cannot be saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), '"old"', "unchanged while the owed list cannot be saved");
    await sync();
    const collects = handles => calls.filter(c => c[0] === "collect").map(c => c[1]).slice(-handles);
    assert.deepEqual(collects(1), ["old"], "the handle linked before is collected meanwhile");
    app.recover();
    await app.click("Retry");
    await app.emit();
    assert.equal(calls.filter(c => c[0] === "register").length, 1, "the retry does not register again");
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed once saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), '"max"');
    assert.equal(app.metadata.getItem("glass_x_owed"), '["old"]');
    await sync();
    assert.deepEqual(collects(2), ["max", "old"]);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Where wallet `owner`'s metadata `key` is kept in the harness's storage.
const metadataKey = (owner, key) => "glass_wallet_metadata:v1:" + JSON.stringify([["app-test"], owner, key]);

// A claim is made only once its handle is saved with the wallet, linked or
// owed: a claim made while the handle lived only in this tab's memory would
// leave its payout uncollected after a reload. When the save fails nothing
// is claimed, the claim says so, and a browser reopened later still
// collects the handle linked before.
test("real App: a handle is saved before its claim, so a reload still collects what it claimed", async () => {
  const stored = new Map();
  const calls = [];
  const names = claimingNames(calls);
  const saved = (handle) => {
    const link = JSON.parse(stored.get(metadataKey("wallet-a", "glass_x_handle")) ?? "null");
    const owed = JSON.parse(stored.get(metadataKey("wallet-a", "glass_x_owed")) ?? "[]");
    return link === handle || owed.includes(handle);
  };
  const claimedUnsaved = [];
  const claimTips = names.claimTips;
  names.claimTips = async (handle) => { if (!saved(handle)) claimedUnsaved.push(handle); return claimTips(handle); };
  const first = await signedInAs("max", { names, stored, seed({ metadata }) {
    metadata.setItem("glass_x_handle", JSON.stringify("old"));
  } });
  try {
    first.blockOwedWrites();
    await first.activate("wallet-a"); await first.emit();
    assert.deepEqual(claimedUnsaved, [], "nothing is claimed for a handle no record holds");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "the claim waits for the save");
    assert.match(first.host.textContent, /could not save @max/i, "the claim says why");
  } finally { await first.close(); window.history.replaceState(null, "", "/"); }
  // The browser reopened: every handle a claim was made for is collected.
  const claimed = new Set(calls.filter(c => c[0] === "claimTips").map(c => c[1]));
  calls.length = 0;
  const reopened = await harness({ initiallyActive: "wallet-a", names, stored, clock: () => Date.now() + 60 * 60 * 1000 });
  try {
    await reopened.activate("wallet-a"); await reopened.emit();
    const collected = new Set(calls.filter(c => c[0] === "collect").map(c => c[1]));
    for (const handle of claimed) assert.ok(collected.has(handle), `@${handle} collected after the reload`);
    assert.ok(collected.has("old"), "the handle linked before is still collected");
  } finally { await reopened.close(); }
});

// A link change that could not be saved belongs to the wallet it was made
// in: another wallet installed in this tab afterwards keeps its own link,
// and its bundles go on being topped up.
test("real App: an unlink that could not be saved never reaches the next wallet", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), JSON.stringify("bob"));
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => { calls.push(["collect", handle]); return []; },
    // Another wallet holds @max now; @bob is wallet B's.
    topUp: async handle => {
      calls.push(["topUp", handle]);
      if (handle === "max") throw Object.assign(new Error("key"), { namesCode: "key" });
    },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, stored, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", JSON.stringify("max"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls.at(-1), ["topUp", "max"]);
    assert.equal(app.metadata.getItem("glass_x_handle"), '"max"', "the unlink could not be saved");
    app.recover();
    await app.activate("wallet-b");
    later += 60 * 60 * 1000; await app.emit();
    later += 60 * 60 * 1000; await app.emit();
    assert.equal(app.metadata.getItem("glass_x_handle"), '"bob"', "wallet B's link is its own");
    assert.equal(app.metadata.getItem("glass_x_owed"), null);
    assert.deepEqual(calls.filter(c => c[0] === "topUp").at(-1), ["topUp", "bob"], "and its bundles are topped up");
  } finally { await app.close(); }
});

// Settling one owed handle removes only that handle from the list as saved
// when the write is made: a handle another tab saved as owed meanwhile, its
// payout still to come, stays collected.
test("real App: settling an owed handle keeps one another tab saved meanwhile", async () => {
  const stored = new Map();
  let otherTab = false;
  // Another tab takes the wallet's lock first and saves @new as owed.
  const transact = async (apply) => {
    if (otherTab) {
      otherTab = false;
      const key = metadataKey("wallet-a", "glass_x_owed");
      stored.set(key, JSON.stringify([...JSON.parse(stored.get(key) ?? "[]"), "new"]));
    }
    return apply();
  };
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      if (handle !== "old") return [];
      // The service owes this wallet nothing more under @old.
      otherTab = true;
      throw Object.assign(new Error("key"), { namesCode: "key" });
    },
    topUp: async () => {},
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, stored, transact, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_owed", JSON.stringify(["old"]));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "old"]]);
    assert.equal(app.metadata.getItem("glass_x_owed"), '["new"]', "only @old is settled");
    later += 60 * 60 * 1000; await app.emit();
    assert.deepEqual(calls.at(-1), ["collect", "new"], "@new is collected on");
  } finally { await app.close(); }
});

// A claim's Retry, offered in wallet A after A could not save @max, is not
// offered once wallet B (linked to @bea) is installed, and never saves @max
// as B's link with @bea moved to owed, which would stop @bea's bundles
// being topped up. The claim and all it offers belong to A: the switch
// closes it, and B's handles stay.
test("real App: a claim's Retry from wallet A is dismissed by a switch and never saves @max in wallet B", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), JSON.stringify("bea"));
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), stored, seed({ metadata }) {
    metadata.setItem("glass_x_handle", JSON.stringify("old"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /could not save @max/);
    assert.ok(app.button("Retry"), "wallet A's claim offers Retry");
    app.recover();
    await app.activate("wallet-b"); await app.emit();
    assert.ok(!app.button("Retry"), "the switch closed wallet A's claim");
    assert.doesNotMatch(app.host.textContent, /@max/);
    await app.emit();
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_handle")), JSON.stringify("bea"), "wallet B's link is its own");
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_owed")), undefined, "and @bea is not moved to owed");
    assert.deepEqual(calls.filter(c => c[1] === "max" || c[0] === "register"), [["register"]], "nothing more is asked for @max");
    assert.deepEqual(calls.filter(c => c[0] === "topUp").at(-1), ["topUp", "bea"], "@bea's bundles are still topped up");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim still running when another wallet is installed goes no further:
// its next steps are refused (they are bound to wallet A), nothing is saved
// in wallet B, and B is shown nothing of it, least of all a storage error.
test("real App: a claim running when the wallet switches makes no further call and shows nothing on the new wallet", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), JSON.stringify("bea"));
  const calls = [];
  const names = claimingNames(calls);
  let registered;
  const registering = new Promise(resolve => { registered = resolve; });
  names.register = async () => { calls.push(["register"]); await registering; return { account: { handle: "max" } }; };
  const app = await signedInAs("max", { names, stored });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Linking @max/);
    await app.activate("wallet-b");
    await app.settle(() => registered());
    await app.emit();
    assert.doesNotMatch(app.host.textContent, /@max|could not save|storage/i, "wallet B is shown nothing of A's claim");
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_handle")), JSON.stringify("bea"));
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_owed")), undefined);
    assert.deepEqual(calls.filter(c => c[1] === "max"), [], "nothing is topped up, listed or claimed for @max");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The X sign-in leaves the page and comes back to it: a sign-in this tab
// began for one wallet is linked straight away only to that wallet. Come
// back to another, or to the same wallet after another was installed in
// between, nothing is registered and the claim says to sign in again.
for (const [label, mark] of [
  ["another wallet", { owner: "wallet-b", install: null }],
  ["this wallet before another was installed", { owner: "wallet-a", install: "an-install-since-replaced" }],
  ["this wallet by a build before install markers", { owner: "wallet-a", registry: { owner: "wallet-a", generation: 1 } }],
]) {
  test(`real App: an X sign-in begun for ${label} is not linked to the wallet open on its return`, async () => {
    const calls = [];
    window.history.replaceState(null, "", "/#names=signed_in&code=AbCdEfGh12345&handle=max");
    const app = await harness({ initiallyActive: "wallet-a", names: claimingNames(calls), seed(context) {
      context.metadata.activate("wallet-a");
      context.session.setItem("glass_names_sign_in", JSON.stringify(mark));
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      assert.deepEqual(calls.filter(c => c[0] === "register" || c[1] === "max"), [], "nothing registered or claimed");
      assert.match(app.host.textContent, /started from another wallet, so nothing was linked/);
      assert.ok(app.button("Try again"), "the claim offers a sign-in for this wallet");
      assert.equal(app.metadata.getItem("glass_x_handle"), null);
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  });
}

// The registration succeeds while the wallet registry cannot be saved, so
// the handle cannot be saved and nothing is claimed; once storage recovers,
// the registry's generation goes from unknown to 1, but the same wallet has
// stayed open throughout and its session is unchanged: Retry saves the
// handle and claims, without registering again.
test("real App: a claim's Retry saves the handle and claims once storage recovers in the same wallet", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), blockRegistryWrites: true, mark: { owner: "wallet-a", install: null } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(app.metadata.generation, null, "the registry could not be saved");
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]], "the sign-in's return registered");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "nothing claimed while the handle cannot be saved");
    assert.match(app.host.textContent, /could not save @max/);
    app.recover();
    await app.emit();
    assert.equal(app.metadata.generation, 1, "the registry recorded the wallet once it could");
    await app.click("Retry");
    await app.emit();
    assert.equal(calls.filter(c => c[0] === "register").length, 1, "the retry does not register again");
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed once saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), '"max"');
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim's Retry offered in wallet A is closed by a switch to B and back
// to A even when the registry recorded neither switch.
test("real App: a claim's Retry is dismissed by a switch away and back while the registry cannot be saved", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), seed({ metadata }) {
    metadata.setItem("glass_x_handle", JSON.stringify("old"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.ok(app.button("Retry"), "wallet A's claim offers Retry");
    app.blockRegistryWrites();
    const generation = app.metadata.generation;
    await app.activate("wallet-b");
    await app.activate("wallet-a"); await app.emit();
    assert.equal(app.metadata.generation, generation, "neither switch was recorded");
    assert.ok(!app.button("Retry"), "the switch closed the claim begun before it");
    assert.doesNotMatch(app.host.textContent, /@max/);
    assert.deepEqual(calls.filter(c => c[1] === "max" || c[0] === "register"), [["register"]], "nothing more is asked for @max");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A sign-in begun while the registry could not be saved carries no record;
// come back to that wallet, recorded first since, it is linked at once.
test("real App: an X sign-in begun while the registry could not be saved is linked to that wallet on its return", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), mark: { owner: "wallet-a", install: null } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]]);
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed");
    assert.equal(app.metadata.getItem("glass_x_handle"), '"max"');
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The escrowed tips' states Activity marks its rows with are the wallet's
// own: a row of the wallet installed next, even with the same payment id,
// is never shown as the wallet before's tip, with its Take back.
test("real App: Activity drops the tip states of the wallet before a switch", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  let app;
  const names = {
    refresh: async () => [], status: async () => ({ max_bundles: 4 }), collect: async () => [], topUp: async () => {},
    // Wallet B's listing has not come back yet.
    list: () => app.metadata.identity === "wallet-a"
      ? Promise.resolve({ tips: [{ payment: "0", handle: "max", status: "waiting", escrow: "e".repeat(64), expires_at: 1_800_000_000 }] })
      : new Promise(() => {}),
  };
  app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getHistory = async () => activityHistory({ history: [{
    id: 0, direction: "sent", amount: 5, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
    status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000,
  }], receipt: false, incoming: [], requests: [] });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Waiting for @max to claim/);
    assert.ok(app.button("Tip to @max"), "wallet A's tip can be taken back");
    await app.activate("wallet-b"); await app.emit();
    assert.doesNotMatch(app.host.textContent, /@max/, "wallet B's payment is not A's tip");
    assert.ok(!app.button("Tip to @max"), "nor offers its Take back");
  } finally { await app.close(); }
});
