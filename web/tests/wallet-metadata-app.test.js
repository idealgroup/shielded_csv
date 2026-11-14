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
import { createWalletDriver } from "../client/src/wallet-driver.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
window.HTMLCanvasElement.prototype.getContext = () => ({ fillRect() {}, fill() {}, drawImage() {} });
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h" }).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const motionTags = new Map();
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, element(tag));
  return motionTags.get(tag);
} });
const request = (id, memo, amount = 7) => ({ request: id, address: id, memo, amount, paid: 0, created: "2026-11-14T00:00:00.000Z" });

async function harness({ initiallyActive = null, seed = () => {}, blockReads = false, blockRemovals = false, blockCardReads = false, blockRegistryWrites = false, transact = null } = {}) {
  const stored = new Map();
  let readsBlocked = blockReads;
  let removalsBlocked = blockRemovals;
  let cardReadsBlocked = blockCardReads;
  let registryWritesBlocked = blockRegistryWrites;
  let queueWritesBlocked = false;
  const storage = {
    getItem(key) {
      if (readsBlocked || (cardReadsBlocked && key.includes("glass_contact_card"))) throw new DOMException("Storage read blocked", "SecurityError");
      return stored.get(key) ?? null;
    },
    setItem(key, value) {
      if ((registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) || (queueWritesBlocked && key.includes("glass_queued"))) {
        throw new DOMException("Storage write blocked", "QuotaExceededError");
      }
      stored.set(key, value);
    },
    removeItem(key) { if (removalsBlocked) throw new DOMException("Storage removal blocked", "SecurityError"); stored.delete(key); },
  };
  const metadata = createWalletMetadata({ storage, scope: ["app-test"], transact });
  const seeder = createWalletMetadata({ storage: { ...storage, getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value) }, scope: ["app-test"] });
  seed({ stored, metadata: seeder });
  // Fixtures may contain an unrelated saved namespace; seeding its payload
  // does not declare that it was this browser's last active wallet.
  for (const key of stored.keys()) if (key.startsWith("glass_wallet_metadata:v1:registry:")) stored.delete(key);
  if (initiallyActive) metadata.activate(initiallyActive);
  let finishOpen;
  const opening = new Promise(resolve => { finishOpen = resolve; });
  let issued = 0;
  const sentRequests = [];
  const subscriptions = new Set();
  const wallet = {
    metadata, cleanupMetadata: async () => { metadata.activate(metadata.identity); return metadata.cleanup(); }, DEMO_STARTING_BALANCE: 5, FAUCET: null,
    hasStoredWallet: () => true, unlockStored: () => opening,
    pendingGifts: () => [], isGiftSecret: () => false,
    getBalance: async () => { metadata.activate(metadata.identity); return { available: 5 }; },
    getHistory: async () => ({ transfers: [], requested: [], publicationFailure: null }),
    backupError: () => null,
    transferCount: async () => 0, pay: async () => {}, payMany: async () => {}, deliverPending: async () => {},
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
    navigator: { userAgent: "Test", storage: { persist: async () => false } }, localStorage: storage,
    matchMedia: () => ({ matches: false }), URL, URLSearchParams, setTimeout, clearTimeout, setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    addEventListener: window.addEventListener.bind(window), removeEventListener: window.removeEventListener.bind(window),
    fetch: async () => ({ json: async () => ({ USD: 100 }) }),
    ResizeObserver: class { observe() {} disconnect() {} },
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name.includes("given-gifts")) return { createGivenGiftStore: () => ({ list: () => [], handlesStorageEvent: () => false }) };
      if (name.includes("captcha")) return { GATED: true };
      if (name === "./faucet.jsx") return { useFaucetResult: () => [null, () => {}], GetCoins: () => null };
      if (name.includes("metrics")) return { milestone() {} };
      if (name.includes("qr-draw")) return { qrShield: () => ({}), drawQr: (text, size, canvas) => ({ canvas, count: 1 }), drawn: () => true };
      if (name.includes("press-depth")) return {
        PressDepth: ({ children, onClick, disabled, className, ...props }) => React.createElement("button", { onClick, disabled, className, "aria-label": props["aria-label"] }, children),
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
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label }) => React.createElement("button", { onClick: onConfirm }, label) };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: element("div") };
      if (name === "./shell.jsx") return {
        TABS: tabs, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {},
        WalletFrame: ({ top, foot, children, onSelect }) => React.createElement("main", null, top, children, foot,
          React.createElement("nav", null, tabs.map(tab => React.createElement("button", { key: tab.value, onClick: () => onSelect(tab.value) }, tab.label)))),
        ActivityLayout: ({ top, history }) => React.createElement("section", null, top, history),
        Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`),
        NoTransactions: () => React.createElement("p", null, "No transactions yet"),
        WalletCorners: () => null, BackupWordsButton: () => null,
      };
      if (name === "./request-history.js") return require("../client/src/request-history.js");
      if (name === "./use-request-payments.js") return require("../client/src/use-request-payments.js");
      if (name === "./wallet-metadata.js") return require("../client/src/wallet-metadata.js");
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  let commits = 0;
  await act(async () => { root.render(React.createElement(React.Profiler, { id: "wallet", onRender: () => { commits++; } }, React.createElement(context.module.exports.App))); await tick(); });
  const app = {
    host, metadata, stored, wallet, commits: () => commits, sentRequests, issued: () => issued,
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
    async emit(event = { type: "balance_update" }) {
      await act(async () => {
        for (const listener of subscriptions) listener(event);
        await new Promise(resolve => setTimeout(resolve, 310));
        await tick();
      });
    },
    recover() { readsBlocked = false; removalsBlocked = false; cardReadsBlocked = false; registryWritesBlocked = false; queueWritesBlocked = false; },
    blockQueueWrites() { queueWritesBlocked = true; },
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
    await app.fill("Payment request", "payee");
    await app.click("5");
    await app.click("Slide to send");
    await paying;
    await app.activate("new-wallet");
    await app.settle(() => rejectPay(new Error("not in the ledger yet")));
    assert.doesNotMatch(app.host.textContent, /Last payment still landing|Sending .*failed/);
    assert.equal(app.button("Queue"), undefined);
    assert.equal(app.metadata.getItem("glass_queued"), null);
  } finally { rejectPay?.(new Error("test finished")); await app.close(); }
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
  try {
    await app.click("Send");
    await app.fill("Payment request", "payee-before-loading");
    await app.click("5");
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('input[aria-label="Payment request"]').value, "payee-before-loading");
    assert.match(app.host.textContent, /₿ 5/);
  } finally { await app.close(); }
});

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
  app.wallet.pay = async () => { throw new Error("not in the ledger yet"); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.fill("Payment request", "payee"); await app.click("5"); await app.click("Slide to send");
    await app.click("Activity");
    assert.ok(app.button("Queue"), `a failed send must offer Queue before storage fails: ${app.host.textContent}`);
    app.block();
    await app.emit(); await app.emit();
    assert.ok(app.button("Queue"), "background save errors must not replace send recovery");
    assert.match(app.host.textContent, /Last payment still landing/);
    assert.match(app.host.textContent, /Could not save wallet data/);
    // Queueing while reads still fail keeps a separate retry with the
    // payment's intent, even when another received-request poll also fails.
    const queueOffer = app.button("Queue");
    await app.settle(() => { queueOffer.click(); queueOffer.click(); });
    await app.emit();
    const errors = [...app.host.querySelectorAll('[role="alert"]')].filter(alert => alert.textContent.includes("Could not save wallet data"));
    assert.equal(errors.length, 2, "the received-request poll must not erase the queued-payment save retry");
    const queueRetry = [...errors[1].querySelectorAll("button")].find(button => button.textContent === "Retry saving");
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

for (const lostReply of [false, true]) {
  test(`real App: a ${lostReply ? "recorded payment with a lost reply" : "successful payment"} stays unsendable while its saved queue removal fails`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let paid = 0;
    let savedRemovals = 0;
    app.wallet.getBalance = async () => ({ available: 20 - paid * 5 });
    app.wallet.transferCount = async () => paid;
    app.wallet.pay = async () => {
      paid++;
      app.blockQueueWrites();
      if (lostReply) throw new Error("Publisher reply was lost");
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
        app.wallet.pay = async () => { throw new Error("Last payment is not in the ledger yet"); };
        await app.click("Send"); await app.fill("Payment request", "new-payee"); await app.click("5");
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
      app.wallet.pay = async () => { throw new Error("Last payment is not in the ledger yet"); };
      await app.click("Send"); await app.fill("Payment request", "payee"); await app.click("5");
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
