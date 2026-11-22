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

async function harness({ initiallyActive = null, seed = () => {}, blockReads = false, blockRemovals = false, blockCardReads = false, blockRegistryWrites = false, transact = null, faucet = null, newWallet = false, controlSendTransition = false, controlPaymentLinkTimeout = false, onPaymentLinkWatch = null, onPaymentLinkPrepare = null, onPaymentLinkPost = null, controlPaymentLinkRetry = false, unlockStored = null } = {}) {
  const stored = new Map();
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
  seed({ stored, metadata: seeder, session: tabSession });
  // Fixtures may contain an unrelated saved namespace; seeding its payload
  // does not declare that it was this browser's last active wallet.
  for (const key of stored.keys()) if (key.startsWith("glass_wallet_metadata:v1:registry:")) stored.delete(key);
  if (initiallyActive) metadata.activate(initiallyActive);
  let finishOpen;
  const opening = new Promise(resolve => { finishOpen = resolve; });
  let issued = 0, faucetIssued = 0;
  const providerRequests = new Map();
  // Everything Copy has copied, in order.
  const copied = [];
  // Every request the stored wallet was asked about at a press, and held.
  const handedOut = [];
  const sentRequests = [];
  const subscriptions = new Set();
  // Hold only the short Send-to-Activity transition. A pending wallet call
  // or payment-link timeout must not determine whether this timer exists.
  const sendTransitions = new Map();
  const paymentLinkTimeouts = new Map();
  // What a payment link posted, and its waits before trying again.
  const paymentLinkPosts = [];
  const paymentLinkRetries = new Map();
  // Each post's time limit, held with the retries.
  const paymentLinkPostLimits = new Map();
  const appSetTimeout = (callback, delay, ...args) => {
    if (controlPaymentLinkRetry && (delay === 3000 || delay === 6000)) {
      const id = Symbol("Payment link retry");
      paymentLinkRetries.set(id, () => callback(...args));
      return id;
    }
    if (controlPaymentLinkRetry && delay === 20_000) {
      const id = Symbol("Payment link post limit");
      paymentLinkPostLimits.set(id, () => callback(...args));
      return id;
    }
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
    if (!sendTransitions.delete(id) && !paymentLinkTimeouts.delete(id) && !paymentLinkRetries.delete(id) && !paymentLinkPostLimits.delete(id)) clearTimeout(id);
  };
  const wallet = {
    metadata, cleanupMetadata: async () => { metadata.activate(metadata.identity); return metadata.cleanup(); }, DEMO_STARTING_BALANCE: 5, FAUCET: faucet ? "/faucet" : null,
    hasStoredWallet: () => storedWallet, unlockStored: unlockStored ?? (() => opening),
    storedIsOtherNetwork: () => false, storedIsUnreadable: () => false,
    createWallet: async () => { await opening; return true; },
    takeWallet: async () => { storedWallet = true; return true; },
    // The wallet's side of the claim tokens, as plain strings.
    faucetTokens: {
      owner: async () => "wallet",
      requests: async (issuer, provider, keys) => `ask:${provider}:${keys.length}`,
      finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
    },
    requireRequestHeld: async () => {},
    // As the adapter's: the stored wallet is asked at the press, and the
    // app told where it no longer holds the request.
    handOutRequest: async (request, start) => {
      await tick();
      if (!wallet.holds(request)) {
        for (const listener of subscriptions) listener({ type: "wallet_changed" });
        throw new Error("The saved wallet no longer holds this request's receiving address");
      }
      handedOut.push(request);
      start();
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
    getBalance: async () => { metadata.activate(metadata.identity); return { available: 5 }; },
    getHistory: async () => ({ transfers: [], requested: [], publicationFailure: null }),
    backupError: () => null,
    pay: async () => {}, payMany: async () => {}, deliverPending: async () => {},
    subscribeEvents(listener) { subscriptions.add(listener); return () => subscriptions.delete(listener); },
    courier: () => ({ current: "https://courier.test", standard: "https://courier.test", known: [] }),
    createRequest: async (amount, memo) => `request-${metadata.identity}-${++issued}`,
    parseRequest: async request => ({ address: request, courier: "https://courier.test" }),
    takeIssuedRequest: async () => (await wallet.checkStored()).take(),
    storedOwner: async () => metadata.identity,
    // The request issued ahead, taken without another check of the owner.
    issuedAhead: () => `any-${metadata.identity}`,
    createLightningInvoice: async () => ({ encoded_invoice: `invoice-${metadata.identity}`, owner: metadata.identity }),
    // Whether the keyfile stored holds a request: every one, unless a test
    // says otherwise.
    holds: () => true,
    checkStored: async () => ({ owner: await wallet.storedOwner(), holds: request => wallet.holds(request), take: () => wallet.issuedAhead() }),
    dispatchForRequest: async (owner, request, dispatch) => {
      const current = await wallet.checkStored();
      if (current.owner !== owner || !current.holds(request)) throw new Error("The wallet stored here changed");
      return dispatch();
    },
    contactRequest: async request => wallet.holds(request) ? request : null,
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
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "./rendezvous.js") return {
        post: async (secret, role, message, options) => {
          const post = { secret, role, message, signal: options?.signal };
          await onPaymentLinkPrepare?.(post);
          const send = async () => {
            await onPaymentLinkPost?.(post);
            paymentLinkPosts.push({ secret, role, message });
          };
          await (options?.dispatch ? options.dispatch(send) : send());
        },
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
        PressDepth: ({ children, onClick, disabled, className, ...props }) => React.createElement("button", { onClick, disabled, className, "aria-label": props["aria-label"] }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, trailing, readOnly }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, readOnly, onChange: event => onChange?.(event.target.value) }), trailing) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(text) { copied.push(text); }, status: "" }) };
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
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: element("div") };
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
    host, metadata, stored, wallet, commits: () => commits, sentRequests, issued: () => issued, copied, handedOut,
    faucetSubmissions, faucetRequests, faucetNavigations, faucetPages,
    // The faucet page's bridge: where a sign-in it is handed would open.
    faucetNavigate: url => { faucetNavigations.push(url); }, faucetPage: () => faucetPage, session: tabSession, faucetState: () => faucetHook,
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    card() { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label")?.startsWith("Change the amount or message")); },
    // A wallet event arrives and `label` is pressed before React has
    // rendered what the event changes.
    async pressAsEventArrives(label, event) {
      const button = this.button(label); assert.ok(button, `button ${label}`);
      await act(async () => { for (const listener of subscriptions) listener(event); button.click(); await tick(); });
    },
    // `label` is pressed, and a wallet event arrives, after `between`,
    // before React has rendered what the press set.
    async pressThenEvent(label, between, event) {
      const button = this.button(label); assert.ok(button, `button ${label}`);
      await act(async () => {
        button.click(); await tick();
        between();
        for (const listener of subscriptions) listener(event);
        await new Promise(resolve => setTimeout(resolve, 310)); await tick();
      });
    },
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
    paymentLinkPosts, pendingPaymentLinkRetries: () => paymentLinkRetries.size,
    async retryPaymentLinks() {
      await act(async () => {
        for (const [id, callback] of [...paymentLinkRetries]) {
          paymentLinkRetries.delete(id);
          callback();
        }
        await tick();
      });
    },
    pendingPaymentLinkPostLimits: () => paymentLinkPostLimits.size,
    async limitPaymentLinkPosts() {
      await act(async () => {
        for (const [id, callback] of [...paymentLinkPostLimits]) {
          paymentLinkPostLimits.delete(id);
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
    // A link's wait ends and a wallet event arrives before the next render.
    async expireThenEmit(event) {
      await act(async () => {
        for (const [id, callback] of [...paymentLinkTimeouts]) {
          paymentLinkTimeouts.delete(id);
          callback();
        }
        for (const listener of subscriptions) listener(event);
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

test("real App: Request shows no address until the wallet stored here is verified to have issued it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  // What the Request screen offers to copy: the address on show, if any.
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // Opened while the check is pending: no address is on show.
    let verify;
    app.wallet.storedOwner = () => new Promise(resolve => { verify = resolve; });
    await app.click("Request");
    assert.equal(await offered(), null);
    await app.settle(() => verify("wallet-a"));
    assert.match(await offered(), /any-wallet-a/);

    // Opened again with the same wallet stored: the request held is shown
    // again, and no other is taken.
    let taken = 0;
    app.wallet.issuedAhead = () => { taken++; return "issued-by-wallet-b"; };
    app.wallet.storedOwner = async () => "wallet-a";
    await app.click("Activity"); await app.click("Request");
    assert.equal(taken, 0);
    assert.match(await offered(), /any-wallet-a/);

    // Another tab has replaced the wallet, and nothing has told this one.
    // The request held is the replaced wallet's: it is not shown again.
    app.wallet.storedOwner = async () => "wallet-b";
    await app.click("Activity"); await app.click("Request");
    assert.equal(taken, 1);
    assert.match(await offered(), /issued-by-wallet-b/);

    // A stored wallet that cannot be verified shows no address at all, held
    // or issued ahead: a payment link stands in.
    app.wallet.storedOwner = async () => null;
    app.wallet.issuedAhead = () => null;
    await app.click("Activity"); await app.click("Request");
    const link = await offered();
    assert.match(link, /pay-link/);
    assert.doesNotMatch(link, /any-wallet-a|issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a saved request picked to show waits on the wallet that saved it being the one stored", async () => {
  const selected = request("selected", "SAVED BY WALLET A");
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // While the check is pending the saved request is not on show.
    let verify;
    app.wallet.storedOwner = () => new Promise(resolve => { verify = resolve; });
    await app.click("Request");
    assert.equal(await offered(), null);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);

    // Another tab has replaced the wallet with b, and nothing has told this
    // tab, whose saved list is still a's: the request a saved is not shown.
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.settle(() => verify("wallet-b"));
    assert.match(await offered(), /issued-by-wallet-b/);
    assert.doesNotMatch(app.copied.join(" "), /selected/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);

    // With a verified to be stored, it is.
    app.wallet.storedOwner = async () => "wallet-a";
    await app.click("Activity"); await app.click("Request");
    assert.match(await offered(), /selected/);
    assert.match(app.card().getAttribute("aria-label"), /SAVED BY WALLET A/);

    // The owner and the request come from one check. Here that check finds
    // b, where a second look at the stored wallet would find a again: what
    // shows is b's request, and a's saved request stays hidden.
    app.wallet.checkStored = async () => ({ owner: "wallet-b", holds: () => true, take: () => "issued-by-wallet-b" });
    app.wallet.storedOwner = async () => "wallet-a";
    app.wallet.takeIssuedRequest = async () => "issued-by-wallet-a";
    await app.click("Activity"); await app.click("Request");
    assert.match(await offered(), /issued-by-wallet-b/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);
  } finally { await app.close(); }
});

test("real App: Copy pressed as a wallet change arrives, before it is rendered, hands out nothing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Copy");
    assert.equal(app.copied.length, 1);
    assert.match(app.copied[0], /any-wallet-a/);
    await app.pressAsEventArrives("Copy", { type: "wallet_changed" });
    assert.equal(app.copied.length, 1);
    // The same wallet is verified again, and its request is offered again.
    await app.emit({ type: "wallet_reloaded" });
    await app.click("Copy");
    assert.equal(app.copied.length, 2);
    assert.match(app.copied[1], /any-wallet-a/);
  } finally { await app.close(); }
});

test("real App: a request selected and not yet rendered is checked when the wallet changes", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    // Request selects the wallet's address. Before that is rendered, another
    // tab restores an older file of the same wallet, which lacks it.
    await app.pressThenEvent("Request", () => {
      app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => false, take: () => null });
    }, { type: "wallet_changed" });
    await app.click("Copy");
    assert.doesNotMatch(app.copied.join(" "), /any-wallet-a/);
  } finally { await app.close(); }
});

test("real App: Copy asks the stored wallet at the press, whatever this tab has heard", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /any-wallet-a/);
    assert.deepEqual(app.handedOut, ["any-wallet-a"]);
    // Another tab restores a file that lacks the address, and nothing tells
    // this tab: the request is still on screen. Copy hands out nothing, and
    // Request checks again.
    app.wallet.holds = () => false;
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => false, take: () => "issued-after-restore" });
    await app.click("Copy");
    assert.equal(app.copied.length, 1);
    await app.emit();
    app.wallet.holds = (request) => request === "issued-after-restore";
    await app.click("Copy");
    assert.match(app.copied.at(-1), /issued-after-restore/);
  } finally { await app.close(); }
});

test("real App: a Copy that waited for the wallet's lock is dropped once its view has closed", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    // The lock is busy: the press waits for it.
    let release;
    app.wallet.handOutRequest = (request, start) => new Promise((resolve) => { release = () => { start(); resolve(); }; });
    await app.click("Copy");
    await app.click("Activity");
    await app.settle(() => release());
    assert.deepEqual(app.copied, []);
  } finally { await app.close(); }
});

test("real App: a Copy that waited for the wallet's lock is dropped once the code gives way to the contacts", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    let release;
    app.wallet.handOutRequest = (request, start) => new Promise((resolve) => { release = () => { start(); resolve(); }; });
    await app.click("Copy");
    await app.click("Contacts");
    await app.settle(() => release());
    assert.deepEqual(app.copied, []);
  } finally { await app.close(); }
});

test("real App: Copy asks the stored wallet for the request a payment link has posted", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /pay-link/);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-a");
    assert.deepEqual(app.handedOut, ["invoice-wallet-a"]);
    // An older file of wallet a is restored in another tab, without the
    // address the link posted, and this tab hears nothing of it before the
    // press: the link is withheld.
    app.wallet.holds = (value) => value !== "invoice-wallet-a";
    await app.click("Copy");
    assert.equal(app.copied.length, 1);
  } finally { await app.close(); }
});

test("real App: a payment link's request is tried again, for the wallet stored by then, whatever Request shows", async () => {
  let courierUp = false;
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true,
    // The courier answers that it kept nothing: the link is not bound yet.
    onPaymentLinkPost: () => { if (!courierUp) throw Object.assign(new Error("The courier refused the message (429)"), { status: 429 }); },
  });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    // Request cannot verify the stored wallet, so a link stands in, and no
    // request can be made for it either: storage is failing.
    let stored;
    app.wallet.checkStored = async () => ({ owner: stored, holds: () => true, take: () => (stored ? `issued-by-${stored}` : null) });
    await app.click("Request");
    const link = await offered();
    assert.match(link, /pay-link/);
    assert.deepEqual(app.paymentLinkPosts, []);
    assert.equal(app.pendingPaymentLinkRetries(), 1);

    // Storage recovers and wallet a is verified, but the courier refuses
    // the post: a's request is made, and the link waits to try again.
    stored = "wallet-a";
    await app.retryPaymentLinks();
    assert.deepEqual(app.paymentLinkPosts, []);
    assert.equal(app.pendingPaymentLinkRetries(), 1);

    // The link was copied. Leaving Request and opening it again, now on a
    // request of its own, does not end the link's tries.
    await app.click("Activity"); await app.click("Request");
    assert.match(await offered(), /issued-by-wallet-a/);
    assert.equal(app.pendingPaymentLinkRetries(), 1);

    // Another tab replaces the wallet with b before the courier is back.
    // The next try checks the stored wallet again: a's request, made for an
    // earlier try, is not posted, and b's is, to the link that was copied.
    stored = "wallet-b";
    courierUp = true;
    await app.retryPaymentLinks();
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "issued-by-wallet-b");
    assert.ok(link.endsWith(encodeURIComponent(app.paymentLinkPosts[0].secret)));
    assert.equal(app.pendingPaymentLinkRetries(), 0);
  } finally { await app.close(); }
});

test("real App: a request on screen is replaced once another tab removes or replaces the wallet", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);

    // Another tab removes the wallet: this tab's next refresh fails, and
    // the request of the wallet removed is no longer offered.
    app.wallet.storedOwner = async () => null;
    app.wallet.issuedAhead = () => null;
    app.wallet.getBalance = async () => { throw new Error("No wallet is stored"); };
    await app.emit({ type: "wallet_changed" });
    const link = await offered();
    assert.match(link ?? "", /pay-link/);
    assert.doesNotMatch(app.copied.slice(-1).join(" "), /any-wallet-a/);

    // Another wallet is stored by then: its own request shows.
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.emit({ type: "wallet_changed" });
    assert.match(await offered(), /issued-by-wallet-b/);

    // The wallet cannot be told now: no request is left on show.
    app.wallet.checkStored = async () => { throw new Error("Could not read the saved wallet. Try again."); };
    await app.emit({ type: "wallet_changed" });
    assert.match(await offered(), /pay-link/);
  } finally { await app.close(); }
});

test("real App: clearing the amount and message shows the held request only for the wallet stored now", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    await app.click(app.card()); await app.click("5"); await app.click("Show QR");
    assert.match(await offered(), /request-wallet-a/);

    // Another tab has replaced the wallet, and nothing has told this one.
    // Clearing the amount asks for the any-amount request again: it is the
    // replaced wallet's, and is not shown.
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.click(app.card()); await app.click("Delete"); await app.click("Show QR");
    const shown = await offered();
    assert.doesNotMatch(shown, /any-wallet-a|request-wallet-a/);
    assert.match(shown, /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a payment link whose request was never posted is not offered after its payer's wait", async () => {
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true, controlPaymentLinkTimeout: true,
    onPaymentLinkPost: () => { throw new Error("The courier refused the message (503)"); },
  });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    const first = await offered();
    assert.match(first, /pay-link/);
    assert.equal(app.pendingPaymentLinkRetries(), 1);

    // Ten minutes of failed posts: the link is replaced by a fresh one.
    await app.expirePaymentLinks();
    assert.equal(app.pendingPaymentLinkRetries(), 1, "the fresh link is tried in its turn");
    const second = await offered();
    assert.match(second, /pay-link/);
    assert.notEqual(second, first);
  } finally { await app.close(); }
});

test("real App: a courier post that never answers is cut short and tried again", async () => {
  let hang = true;
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true,
    onPaymentLinkPost: ({ signal }) => hang ? new Promise((resolve, reject) => {
      assert.ok(signal, "each post can be aborted");
      signal.addEventListener("abort", () => reject(new Error("aborted")));
    }) : undefined,
  });
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    assert.equal(app.pendingPaymentLinkPostLimits(), 1);
    assert.equal(app.pendingPaymentLinkRetries(), 0, "the next try waits on the stalled post");
    await app.limitPaymentLinkPosts();
    assert.equal(app.pendingPaymentLinkRetries(), 1);
    hang = false;
    await app.retryPaymentLinks();
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-a");
  } finally { await app.close(); }
});

test("real App: a payment link's request is made under the lock when the request cache cannot be written", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => true, take: () => { throw new DOMException("Session storage write denied", "QuotaExceededError"); } });
    await app.click("Request");
    await app.settle(() => {});
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-a");
  } finally { await app.close(); }
});

test("real App: a payment link copied during a failed unlock is posted once the shared copy reads", async () => {
  let unlocks = 0;
  let failFirst;
  const first = new Promise((resolve, reject) => { failFirst = reject; });
  first.catch(() => {});
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true,
    unlockStored: () => (++unlocks === 1 ? first : Promise.resolve({ unlocked: true })),
  });
  try {
    app.wallet.issuedAhead = () => null;
    let stored;
    app.wallet.checkStored = async () => ({ owner: stored, holds: () => true, take: () => null });
    await app.click("Request");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /pay-link/);
    // The unlock fails: the copy shared between tabs could not be read.
    await app.settle(() => failFirst(Object.assign(new Error("Could not read the saved wallet. Try again."), { code: "WalletUnreconciled" })));
    assert.equal(app.paymentLinkPosts.length, 0);
    // It reads now: the next try unlocks again, and posts.
    stored = "wallet-a";
    await app.retryPaymentLinks();
    assert.equal(unlocks, 2);
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-a");
  } finally { await app.close(); }
});

test("real App: an address on show is taken off as another tab changes the wallet, before queued reads settle", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    // The wallet's queue is held up: the refresh the event starts never
    // settles. The check made at the event does not wait on it.
    app.wallet.getBalance = () => new Promise(() => {});
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.emit({ type: "wallet_changed" }, 0);
    assert.match(await offered(), /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a request held from before is not shown again once the stored keyfile does not hold it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    // Another tab restored an older file of the same wallet, without the
    // address of the request held.
    app.wallet.holds = (request) => request !== "any-wallet-a";
    app.wallet.issuedAhead = () => "issued-again";
    await app.click("Activity"); await app.click("Request");
    assert.match(await offered(), /issued-again/);
  } finally { await app.close(); }
});

test("real App: a link whose post may have reached the courier ends when its wallet is replaced", async () => {
  let lost = true;
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true,
    // No answer: the courier may have kept the request.
    onPaymentLinkPost: () => { if (lost) throw new TypeError("Failed to fetch"); },
  });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    const first = await offered();
    assert.match(first, /pay-link/);
    assert.equal(app.pendingPaymentLinkRetries(), 1);

    // Another tab replaces the wallet. The link may already carry a's
    // request, which its payer would take first: b's is not posted to it.
    // It ends, and a fresh link takes its place.
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.createLightningInvoice = async () => ({ encoded_invoice: "invoice-wallet-b", owner: "wallet-b" });
    lost = false;
    await app.retryPaymentLinks();
    const second = await offered();
    assert.match(second, /pay-link/);
    assert.notEqual(second, first);
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-b");
    assert.ok(second.endsWith(encodeURIComponent(app.paymentLinkPosts[0].secret)));
  } finally { await app.close(); }
});

test("real App: a link is no longer offered at its deadline while its try is still waiting on the wallet", async () => {
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkTimeout: true,
    // The wallet never finishes opening: the link's try waits on it.
    unlockStored: () => new Promise(() => {}),
  });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    const first = await offered();
    assert.match(first, /pay-link/);
    await app.expirePaymentLinks();
    const now = await offered();
    assert.notEqual(now, first);
  } finally { await app.close(); }
});

test("real App: a change of wallet during Request's first check starts that check again", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // The first check reads wallet a, and is slow to answer.
    let answer;
    app.wallet.checkStored = () => new Promise((resolve) => { answer = resolve; });
    await app.click("Request");
    // Another tab replaces the wallet before that check answers.
    const first = answer;
    app.wallet.checkStored = async () => ({ owner: "wallet-b", holds: () => true, take: () => "issued-by-wallet-b" });
    await app.emit({ type: "wallet_changed" }, 0);
    await app.settle(() => first({ owner: "wallet-a", holds: () => true, take: () => "any-wallet-a" }));
    const shown = await offered();
    assert.doesNotMatch(shown ?? "", /any-wallet-a/);
    assert.match(shown, /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a saved request on show is taken off once the stored keyfile does not hold it", async () => {
  const selected = request("selected", "SAVED BY WALLET A");
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /selected/);
    // Another tab restores an older file of wallet a, without that address;
    // this tab learns of it only from its next refresh.
    app.wallet.holds = (value) => value !== "selected";
    await app.emit({ type: "balance_update" });
    const shown = await offered();
    assert.doesNotMatch(shown, /selected/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);
  } finally { await app.close(); }
});

test("real App: a link whose posted request the stored keyfile no longer holds is replaced", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => { await app.click("Copy"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    const first = await offered();
    assert.match(first, /pay-link/);
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "invoice-wallet-a");
    // An older file of wallet a is restored in another tab, without the
    // address the link posted.
    app.wallet.holds = (value) => value !== "invoice-wallet-a";
    await app.emit({ type: "wallet_changed" }, 0);
    const second = await offered();
    assert.match(second, /pay-link/);
    assert.notEqual(second, first);
  } finally { await app.close(); }
});

test("real App: replacing a stale link stops a POST that has not dispatched", async () => {
  let finishPreparing;
  let oldSignal;
  const app = await harness({ initiallyActive: "wallet-a", onPaymentLinkPrepare: async ({ message, signal }) => {
    if (message.request !== "old-invoice") return;
    oldSignal = signal;
    await new Promise(resolve => { finishPreparing = resolve; });
  } });
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    app.wallet.createLightningInvoice = async () => ({ encoded_invoice: "old-invoice", owner: "wallet-a" });
    await app.click("Request");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /pay-link/);
    assert.equal(typeof finishPreparing, "function");

    app.wallet.holds = value => value !== "old-invoice";
    app.wallet.issuedAhead = () => "held-after-restore";
    await app.emit({ type: "wallet_changed" }, 0);
    await app.click("Copy");
    assert.match(app.copied.at(-1), /held-after-restore/);
    assert.equal(oldSignal.aborted, true);
    await app.settle(finishPreparing);
    assert.equal(app.paymentLinkPosts.length, 0);
  } finally {
    finishPreparing?.();
    await app.close();
  }
});

test("real App: before dispatch a new invoice is checked against the current keyfile", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlPaymentLinkRetry: true });
  let finishIssuing;
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    app.wallet.createLightningInvoice = () => new Promise(resolve => { finishIssuing = resolve; });
    await app.click("Request");
    await app.click("Copy");
    const link = app.copied.at(-1);
    assert.match(link, /pay-link/);
    assert.equal(typeof finishIssuing, "function");

    app.wallet.holds = value => value !== "old-invoice";
    await app.emit({ type: "wallet_changed" }, 0);
    await app.settle(() => finishIssuing({ encoded_invoice: "old-invoice", owner: "wallet-a" }));
    assert.equal(app.paymentLinkPosts.length, 0);
    app.wallet.createLightningInvoice = async () => ({ encoded_invoice: "new-invoice", owner: "wallet-a" });
    await app.retryPaymentLinks();
    assert.equal(app.paymentLinkPosts.length, 1);
    assert.equal(app.paymentLinkPosts[0].message.request, "new-invoice");
    assert.ok(link.endsWith(encodeURIComponent(app.paymentLinkPosts[0].secret)));
  } finally { await app.close(); }
});

test("real App: a link that times out waiting for the wallet lock never dispatches", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlPaymentLinkRetry: true });
  let acquire;
  const turn = new Promise(resolve => { acquire = resolve; });
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    app.wallet.dispatchForRequest = async (_owner, _request, dispatch) => {
      await turn;
      return dispatch();
    };
    await app.click("Request");
    assert.equal(app.pendingPaymentLinkPostLimits(), 1);
    await app.limitPaymentLinkPosts();
    await app.settle(acquire);
    assert.equal(app.paymentLinkPosts.length, 0);
    assert.equal(app.pendingPaymentLinkRetries(), 1);
  } finally { await app.close(); }
});

test("real App: a link shown because the request cache failed is not replaced at every refresh", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    let made = 0;
    app.wallet.createLightningInvoice = async () => ({ encoded_invoice: `invoice-${++made}`, owner: "wallet-a" });
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => true, take: () => { throw new DOMException("denied", "QuotaExceededError"); } });
    await app.click("Request");
    await app.click("Copy");
    const link = app.copied.at(-1);
    assert.match(link, /pay-link/);
    for (let i = 0; i < 3; i++) {
      await app.emit();
      await app.click("Copy");
      assert.equal(app.copied.at(-1), link);
    }
    assert.equal(made, 1);
    assert.equal(app.paymentLinkPosts.length, 1);
  } finally { await app.close(); }
});

test("real App: a wallet event right after a link expires does not leave Request blank", async () => {
  const app = await harness({
    initiallyActive: "wallet-a", controlPaymentLinkRetry: true, controlPaymentLinkTimeout: true,
    onPaymentLinkPost: () => { throw Object.assign(new Error("refused"), { status: 429 }); },
  });
  try {
    await app.activate("wallet-a");
    app.wallet.issuedAhead = () => null;
    await app.click("Request");
    await app.click("Copy");
    const first = app.copied.at(-1);
    assert.match(first, /pay-link/);
    // The link's wait ends, and before the screen is drawn again another
    // tab's save arrives.
    await app.expireThenEmit({ type: "wallet_changed" });
    await app.emit();
    assert.equal(app.button("Copy").disabled, false);
    await app.click("Copy");
    assert.match(app.copied.at(-1), /pay-link/);
    assert.notEqual(app.copied.at(-1), first);
  } finally { await app.close(); }
});

test("real App: a request made on the pad leaves no other wallet's request on screen behind it", async () => {
  const offered = async (app) => {
    if (app.button("Copy").disabled) return null;
    await app.click("Copy");
    return app.copied.at(-1);
  };
  // Request shows wallet a's any-amount request. An amount is asked for,
  // and by the time that request is made the check of the stored wallet
  // finds b, or cannot tell.
  for (const found of ["wallet-b", null]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    try {
      await app.activate("wallet-a");
      await app.click("Request");
      assert.match(await offered(app), /any-wallet-a/);
      app.wallet.checkStored = found
        ? async () => ({ owner: found, holds: () => true, take: () => `issued-by-${found}` })
        : async () => { throw new Error("Could not read the saved wallet. Try again."); };
      await app.click(app.card()); await app.click("5"); await app.click("Show QR");
      // The request a made is not shown, and neither is a's any-amount
      // request in its place: b's own, or a payment link.
      const shown = await offered(app);
      assert.doesNotMatch(shown, /any-wallet-a|request-wallet-a/);
      assert.match(shown, found ? /issued-by-wallet-b/ : /pay-link/);
      assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /₿ 5/);
    } finally { await app.close(); }
  }
});

test("real App: restoring an older keyfile replaces an open contact card that it no longer holds", async () => {
  const saved = { request: "old-contact", name: "Saved name" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_contact_card", JSON.stringify(saved));
  } });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Contacts");
    await app.click("Share my contact");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /old-contact/);

    app.wallet.holds = value => value !== saved.request;
    let finishChecking;
    const checking = new Promise(resolve => { finishChecking = resolve; });
    app.wallet.storedOwner = () => checking;
    await app.emit({ type: "wallet_reloaded" }, 0);
    assert.equal(app.button("Copy").disabled, true);
    await app.settle(() => finishChecking("wallet-a"));
    await app.click("Copy");
    assert.match(app.copied.at(-1), /request-wallet-a-1,Saved%20name/);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_contact_card")), { ...saved, request: "request-wallet-a-1" });
  } finally { await app.close(); }
});

test("real App: a request that cannot be taken from its cache leaves a payment link, not a blank screen", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => true, take: () => { throw new DOMException("Session storage write denied", "QuotaExceededError"); } });
    await app.click("Request");
    assert.equal(app.button("Copy").disabled, false);
    await app.click("Copy");
    assert.match(app.copied.at(-1), /pay-link/);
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

test("real App: Create shows no receiving address unless the wallet is taken as the user's", async () => {
  for (const outcome of ["taken", "not taken"]) {
    const app = await harness({ newWallet: true });
    const offered = async () => {
      const copy = app.button("Copy");
      if (!copy || copy.disabled) return "";
      await app.click("Copy");
      return app.copied.at(-1) ?? "";
    };
    try {
      // The wallet made ahead is still being taken when the wallet shows.
      let settle;
      app.wallet.takeWallet = () => new Promise((resolve, reject) => { settle = { resolve, reject }; });
      await app.click("Create new wallet");
      await app.activate("new-wallet");
      await app.click("Request");
      assert.doesNotMatch(await offered(), /any-new-wallet/, "no address while the take is pending");
      if (outcome === "taken") {
        await app.settle(() => settle.resolve(true));
        assert.match(await offered(), /any-new-wallet/);
      } else {
        // Its unused mark could not be read or cleared: a restore in
        // another tab may still replace this wallet.
        await app.settle(() => settle.reject(new Error("The unused mark could not be cleared")));
        assert.doesNotMatch(await offered(), /any-new-wallet/);
      }
    } finally { await app.close(); }
  }
});

test("real App: Request checks once where the unlock ended with no wallet open", async () => {
  // Another tab removed the wallet during startup: the unlock settles, and
  // nothing was opened.
  const app = await harness({ initiallyActive: "wallet-a", unlockStored: async () => ({ unlocked: false }) });
  try {
    let checks = 0;
    const check = app.wallet.checkStored;
    // (Bounded, so that a check that keeps coming back ends.)
    app.wallet.checkStored = () => {
      if (++checks > 20) throw new Error("The stored wallet is checked without end");
      return check();
    };
    await app.click("Request");
    await app.settle(() => {});
    // Request's own check, and the tries of the link it offers.
    assert.ok(checks >= 1 && checks <= 4, `Request checked the stored wallet ${checks} times`);
    // No address shows; what is offered is a link.
    await app.click("Copy");
    assert.doesNotMatch(app.copied.at(-1), /any-wallet-a/);
  } finally { await app.close(); }
});
