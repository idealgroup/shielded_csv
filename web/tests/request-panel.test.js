import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { frameToggles, shellActions } from "./shell-actions.js";
import { typeAmount } from "./pad-amount.js";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import { createWalletMetadata } from "../client/src/wallet-metadata.js";
import React, { act } from "react";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
// Load the whole component module through the normal JSX transform. No callback
// extraction: these tests mount RequestPanel and drive its real React state.
const code = transformSync(readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8"), {
  loader: "jsx", format: "cjs", jsxFactory: "h",
}).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };
// Motion's own props are dropped; the rest (role, labels, taps) reach the DOM.
const element = tag => ({ children, initial, animate, exit, transition, custom, layout, variants, onUpdate, onAnimationComplete, ...props }) => React.createElement(tag, props, children);
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const motion = new Proxy({}, { get: (_, tag) => element(tag) });

// `draft`: the holder the App keeps Request's pad in across views (none by
// default).
async function harness({ initialMode, askAlice = false, shown = { request: "original", amount: 5, memo: "existing message" }, create, faucet, checkCourier = async () => {}, open = [], phone = false, ask, price = 0, draft = null, stored = new Map() } = {}) {
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const metadata = createWalletMetadata({ storage, scope: ["test"] });
  metadata.activate("test-wallet");
  const alice = { id: 1, name: "Alice", card: "alice-card", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
  // Bob's card names no courier: he takes no requests.
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card", card_courier: null };
  const book = { contacts: [alice, bob], introductions: [], requested: [], sent: [], received: [], addresses: {}, view: "book-view" };
  // The appearances saved (theme.js's saveTheme).
  const asks = [], openedRows = [], copied = [], shared = [], themes = [];
  let couriers = { current: "https://courier.test", standard: "https://courier.test", known: [] };
  const wallet = {
    subscribeEvents: () => () => {},
    handOutRequest: async (request, start) => { start(); },
    metadata,
    pendingGifts: () => [], hasStoredWallet: () => false, hasTakenWallet: () => false, isGiftSecret: () => false,
    createWallet: async () => {}, courier: () => couriers,
    checkCourier, setCourier: async (_view, url) => { couriers = { ...couriers, current: url, known: [...new Set([...couriers.known, url])] }; },
  };
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, location: window.location, history: window.history,
    // A phone has a share sheet and a coarse pointer; a desktop neither.
    navigator: { userAgent: "Test", ...(phone ? { share: async (data) => { shared.push(data); } } : {}) }, matchMedia: () => ({ matches: phone }), localStorage: storage,
    URL, URLSearchParams, setTimeout, clearTimeout, setInterval, clearInterval,
    addEventListener: (...args) => window.addEventListener(...args), removeEventListener: (...args) => window.removeEventListener(...args), ResizeObserver: class { observe() {} disconnect() {} },
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      // The module's entry-point mount is outside this test. Mount the exported
      // panel below with React DOM; there is no test flag in production code.
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => present, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name.includes("given-gifts")) return { createGivenGiftStore: () => ({ list: () => [] }) };
      if (name.includes("captcha")) return { GATED: true };
      if (name.includes("press-depth")) return {
        PressDepth: ({ children, onClick, disabled, type, className, ...props }) => React.createElement("button", {
          onClick, disabled, type, className, "aria-label": props["aria-label"], "aria-pressed": props["aria-pressed"], "data-depth": props.depth ?? 2,
        }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef, trailing, readOnly }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, ref: inputRef, readOnly, onChange: event => onChange?.(event.target.value) }), trailing) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(text) { copied.push(text); }, status: "" }) };
      if (name === "./motion.jsx") return { Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, TEXT_ACTION: "", Balance: ({ balance, text }) => React.createElement("span", null, text ?? `₿ ${balance}`),
        EmptyState: ({ children }) => React.createElement("p", null, children) };
      if (name === "./faucet.jsx") return { faucetLine: () => "Ask for coins", faucetPays: () => false, useFaucetOffers: () => ({}), useFaucetStalled: () => false };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./theme.js") return { readTheme: () => "system", saveTheme: theme => { themes.push(theme); }, watchSystemTheme: () => () => {} };
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, value, onValueChange }) => React.createElement("div", { role: "group", "aria-label": label },
        options.map((option) => React.createElement("button", { key: option.value, type: "button", "aria-label": `${label}: ${option.label}`, "aria-pressed": option.value === value, onClick: () => onValueChange?.(option.value) }, option.label))) };
      if (name.includes("request-history")) return require("../client/src/request-history.js");
      if (name.includes("contact-book")) return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name.includes("wallet-metadata")) return require("../client/src/wallet-metadata.js");
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("div");
  const header = document.createElement("header");
  host.append(header); document.body.append(host);
  const pane = document.createElement("main"); host.append(pane);
  const requests = [];
  const root = createRoot(pane);
  let present = true, rerender, mount;
  function App() {
    const [entry, setEntry] = React.useState(shown);
    const [toggles, setToggles] = React.useState(null);
    // Request leaves (another tab) and comes back: a new panel.
    const [mounted, setMounted] = React.useState(true);
    mount = setMounted;
    rerender = React.useReducer(n => n + 1, 0)[1];
    return React.createElement(React.Fragment, null, frameToggles(React, toggles, "Request settings"), mounted && React.createElement(context.module.exports.RequestPanel, {
      request: "any-amount", shown: entry, book, price, draft,
      header, onToggles: setToggles, initialMode, contact: askAlice ? alice : null, onFoot() {}, faucet, actions: { shareCard: async () => false, setShareCard: async () => {} }, acceptCards: { on: true, toggle() {} }, onCourier() {},
      onAsk: async (...args) => { asks.push(args); if (ask && args[0]) await ask(...args); }, open, onOpenRequest: row => openedRows.push(row),
      onCreate: async (...args) => {
        requests.push(args);
        return create ? create(...args) : { request: `new-${requests.length}`, amount: args[0], memo: args[1] };
      },
      onShow: request => setEntry(request ? { request, amount: requests.at(-1)?.[0], memo: requests.at(-1)?.[1] } : null),
    }));
  }
  await act(async () => { root.render(React.createElement(App)); await tick(); });
  return {
    host, stored, requests, asks, openedRows, copied, shared, themes,
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // The code shows over the whole screen, portalled out of the panel; the
    // wallet under it takes no input meanwhile, so its buttons come first.
    button(label) {
      const code = this.code();
      return [...(code?.querySelectorAll("button") ?? []), ...document.body.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label);
    },
    code() { return document.body.querySelector('[role="dialog"][aria-label="Request QR code"]'); },
    // A tap on the code's page outside its buttons closes it, back to the pad.
    async closeCode() { const code = this.code(); assert.ok(code, "the code is on show"); await act(async () => { code.click(); await tick(); }); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async settle(action) { await act(async () => { action(); await tick(); }); },
    async wait(ms) { await act(async () => { await new Promise(resolve => setTimeout(resolve, ms)); await tick(); }); },
    async escape() { await act(async () => { window.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" })); await tick(); }); },
    // The gear, as the App draws it from what the panel told.
    gear() { return this.button("Request settings"); },
    // The tab starts to slide away: Motion tells the panel it is leaving.
    async leave() { await act(async () => { present = false; rerender(); await tick(); }); },
    // Another tab, then Request again.
    async remount() {
      await act(async () => { mount(false); await tick(); });
      await act(async () => { mount(true); await tick(); });
    },
    async close() { await act(async () => root.unmount()); host.remove(); },
  };
}

test("real RequestPanel: reopening an in-flight QR edit preserves its terms and does not queue the old request", async () => {
  const gate = deferred();
  const app = await harness({ create: async (amount, memo) => { await gate.promise; return { request: "new", amount, memo }; } });
  try {
    await app.click("Delete"); await app.click("7"); await app.click("Show QR");
    assert.ok(app.code(), "Show QR shows the code");
    assert.equal(app.button("Copy").disabled, true);
    await app.closeCode();
    assert.ok(!app.code(), "closed, back to the pad");
    assert.match(app.host.textContent, /₿ 7/);
    assert.equal(app.host.querySelector("textarea"), null, "no message box while Request offers no message");
    await app.click("Show QR");
    assert.ok(app.code());
    assert.equal(app.requests.length, 1, "unchanged pending terms must not create another request");
    assert.equal(app.requests[0][1], "", "a new request carries no message the pad does not show");
    await app.settle(() => gate.resolve());
    assert.equal(app.button("Copy").disabled, false);
  } finally { gate.resolve(); await app.close(); }
});

test("real RequestPanel: a tab that starts to leave offers nothing of the request it last showed", async () => {
  const app = await harness();
  try {
    await app.click("Show QR");
    assert.equal(app.requests.length, 0, "the request on show, unchanged, is shown as it is");
    assert.equal(app.button("Copy").disabled, false);
    await app.leave();
    const copy = app.button("Copy");
    assert.ok(!copy || copy.disabled, "nothing to copy once the tab leaves");
    assert.ok(!app.code(), "and the code is gone");
  } finally { await app.close(); }
});

test("real RequestPanel: an older QR save result cannot replace a newer pending draft", async () => {
  for (const failed of [false, true]) {
    const first = deferred(); const second = deferred(); let number = 0;
    const outcome = failed ? "failure" : "success";
    const app = await harness({ create: async (amount, memo) => {
      const id = ++number;
      await (id === 1 ? first : second).promise;
      if (id === 1 && failed) throw new DOMException("Storage full", "QuotaExceededError");
      return { request: `new-${id}`, amount, memo };
    } });
    try {
      await app.click("Delete"); await app.click("7"); await app.click("Show QR");
      await app.closeCode(); await app.click("Delete"); await app.click("9"); await app.click("Show QR");
      await app.settle(() => first.resolve());
      assert.equal(app.requests.length, 2, `older ${outcome} must allow the newer save to start`);
      assert.ok(app.code(), `older ${outcome} must not return to the pad`);
      assert.equal(app.button("Copy").disabled, true, `older ${outcome} must retain the latest placeholder`);
      assert.match(app.code().textContent, /₿ 9/, outcome);
      await app.settle(() => second.resolve());
      assert.equal(app.button("Copy").disabled, false, outcome);
      assert.match(app.code().textContent, /₿ 9/, outcome);
    } finally { first.resolve(); second.resolve(); await app.close(); }
  }
});

test("real RequestPanel: Activity's Show QR opens the code at once, and Request opened on its own opens on the pad", async () => {
  const app = await harness({ initialMode: "qr" });
  try {
    assert.ok(app.code(), "Activity's Show QR opens the code at once");
    assert.match(app.code().textContent, /₿ 5/);
    assert.ok(!app.stored.has("glass_request_mode"), "no mode is kept for the next visit");
  } finally { await app.close(); }
  const nextVisit = await harness();
  try { assert.ok(nextVisit.button("Show QR")); assert.ok(!nextVisit.code()); }
  finally { await nextVisit.close(); }
});

test("real RequestPanel: a contact's Request opens the pad with Back and Ask Alice, and Back is the ordinary pad with the amount kept", async () => {
  const app = await harness({ askAlice: true });
  try {
    assert.ok(app.button("Ask Alice") && app.button("Back to the request page"), "two buttons under the keys");
    for (const label of ["Ask Alice", "Back to the request page"]) assert.equal(app.button(label).getAttribute("data-depth"), "2", `${label} has Send's depth`);
    assert.ok(!app.button("Show QR") && !app.button("Ask a contact"), "in place of the three");
    assert.ok(!app.host.querySelector('input[aria-label="Request from"]'), "no contact field");
    assert.ok(!app.gear(), "no gear on a contact's pad");
    assert.match(app.host.querySelector("header").textContent, /^Requesting from Alice/, "whom it asks, over the amount");
    await typeAmount(app.host, "25");
    await app.click("Back to the request page");
    assert.ok(app.button("Show QR") && app.button("Copy the request link") && app.button("Ask a contact"), "the ordinary pad");
    assert.match(app.host.querySelector("header").textContent, /₿ 25/, "the amount kept");
    assert.ok(!app.button("Ask Alice") && !app.code(), "no contact, and no code");
    assert.equal(app.asks.length, 0, "Back asks nobody");
  } finally { await app.close(); }
});

test("real RequestPanel: Ask Alice asks her for the pad's amount, reads Asked, then Activity", async () => {
  const app = await harness({ askAlice: true });
  try {
    await typeAmount(app.host, "25");
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 1);
    assert.equal(app.asks[0][0].name, "Alice"); assert.equal(app.asks[0][1], 25);
    assert.ok(app.button("Asked"), "the button says so for a moment");
    await app.wait(500);
    assert.equal(app.asks.length, 2); assert.equal(app.asks[1][0], null, "then Activity");
  } finally { await app.close(); }
});

test("real RequestPanel: a QR save failure returns to the pad with its draft and error", async () => {
  let blocked = true;
  const app = await harness({ create: async (amount, memo) => {
    if (blocked) throw new DOMException("Browser storage is full", "QuotaExceededError");
    return { request: "saved-retry", amount, memo };
  } });
  try {
    await app.click("Delete"); await app.click("7"); await app.click("Show QR");
    assert.ok(app.button("Show QR"), "failed save must leave a visible retry");
    assert.match(app.host.textContent, /Browser storage is full/);
    assert.match(app.host.textContent, /₿ 7/);
    assert.ok(!app.code(), "an old QR must not replace the failed draft silently");
    blocked = false;
    await app.click("Show QR");
    assert.equal(app.button("Copy").disabled, false);
    assert.match(app.code().textContent, /₿ 7/);
  } finally { await app.close(); }
});

test("real RequestPanel: a delayed QR save failure preserves navigation to the settings", async () => {
  let failSave;
  const save = new Promise((resolve, reject) => { failSave = reject; });
  const app = await harness({ create: async () => save });
  try {
    await app.click("Delete"); await app.click("7"); await app.click("Show QR");
    assert.ok(app.code());
    await app.closeCode();
    await app.click("Request settings");
    await app.settle(() => failSave(new DOMException("Storage full", "QuotaExceededError")));
    assert.equal(app.button("Show QR"), undefined, "a late failure must not force the pad back on screen");
    assert.match(app.host.querySelector('[role="alert"]').textContent, /Storage full/);
    assert.ok(app.button("Close settings"), "the settings stay open");
    assert.ok(!app.gear(), "with no gear while they show");
  } finally { await app.close(); }
});

test("real RequestPanel: Get coins is not on the code or beside the tab bar (it is in Activity's card)", async () => {
  const app = await harness({ faucet: { onOpen: () => {} } });
  try { assert.equal(app.button("Get coins"), undefined); } finally { await app.close(); }
});

test("real RequestPanel: + opens the courier form under the couriers, Cancel closes it, a courier added closes it, and Back goes to the list", async () => {
  const app = await harness({ checkCourier: async url => { if (url.includes("down")) throw new Error("That courier did not answer"); } });
  const row = text => [...app.host.querySelectorAll("button")].find(button => button.textContent.includes(text));
  try {
    await app.click("Request settings");
    await app.click(row("Courier"));
    assert.ok(row("No courier"), "the couriers are listed");
    assert.ok(app.button("Back to settings") && !app.button("Close settings"), "Back under the box, one step");
    await app.click("Add courier");
    const field = app.host.querySelector('input[aria-label="Courier URL"]');
    assert.ok(field, "the form is in the box");
    assert.equal(document.activeElement, field, "focused in the tap that opened it");
    assert.ok(row("No courier"), "under the couriers, which stay");
    assert.ok(!app.button("Add courier"), "+ gives way to the form");
    assert.ok(app.button("Cancel adding a courier") && app.button("Add"), "Cancel beside Add");
    await app.click("Cancel adding a courier");
    assert.ok(!app.host.querySelector('input[aria-label="Courier URL"]'), "Cancel closes the form");
    assert.ok(row("No courier") && app.button("Add courier"), "back to +");
    await app.click("Add courier");
    await app.fill("Courier URL", "https://down.test"); await app.click("Add");
    assert.ok(app.host.querySelector('input[aria-label="Courier URL"]'), "a courier that does not answer keeps the form");
    await app.fill("Courier URL", "https://other.test/"); await app.click("Add");
    assert.ok(!app.host.querySelector('input[aria-label="Courier URL"]'), "added: the form closes");
    assert.equal(row("other.test")?.getAttribute("aria-pressed"), "true", "and it is the courier now");
    await app.click("Add courier");
    await app.click("Back to settings");
    assert.ok(row("Hold for backup") && app.button("Close settings"), "Back goes to the list, the form and all");
    await app.click("Close settings");
    assert.ok(app.button("Show QR") && app.gear(), "Close: the pad, and its gear");
  } finally { await app.close(); }
});

test("real RequestPanel: the pad shows no balance, Any amount at ₿ 0, three buttons, and the gear; the settings have Close in its place", async () => {
  const app = await harness({ shown: null });
  try {
    const top = app.host.querySelector("header");
    assert.match(top.textContent, /₿ 0/); assert.match(top.textContent, /Any amount/);
    assert.match(top.textContent, /^Requesting/, "what the amount is, over it");
    assert.doesNotMatch(app.host.textContent, /Balance/, "Request never shows the balance");
    for (const label of ["Show QR", "Copy the request link", "Ask a contact"]) assert.ok(app.button(label), label);
    for (const label of ["Show QR", "Copy the request link", "Ask a contact"]) assert.equal(app.button(label).getAttribute("data-depth"), "2", `${label} has Send's depth`);
    for (const label of ["Show QR", "Ask a contact"]) assert.doesNotMatch(app.button(label).className, /flex-col/, `${label}: the icon left of its label, as on Send`);
    assert.match(app.button("Show QR").className, /dark:bg-white!/, "Show QR filled, as the selected tab");
    assert.doesNotMatch(app.button("Ask a contact").className, /bg-white!/, "Ask not filled");
    assert.match(app.button("Copy the request link").className, /w-11/, "Copy a key as wide as the nav bar's square buttons");
    assert.equal(app.button("Copy the request link").textContent.trim(), "", "its icon alone");
    assert.notEqual(app.host.querySelector('button[aria-label="7"]')?.getAttribute("data-depth"), "0", "the keypad's keys keep their depth");
    assert.ok(app.gear(), "the gear beside the amount");
    await typeAmount(app.host, "7");
    await app.click("Request settings");
    assert.ok(!app.gear(), "gone while the settings show");
    assert.ok(app.button("Close settings"), "Close under the box");
    assert.doesNotMatch(app.host.textContent, /Received/, "no activity in the settings");
    await app.click("Close settings");
    assert.ok(app.button("Show QR") && app.gear(), "back to the pad");
    assert.match(top.textContent, /₿ 7/, "which kept the amount");
  } finally { await app.close(); }
});

test("real RequestPanel: the open requests box counts them in words and lists only them, a tap showing one in their place", async () => {
  const none = await harness();
  try {
    const box = none.button("No open requests");
    assert.ok(box, "with none it says so"); assert.equal(box.disabled, true, "greyed, and it opens nothing");
  } finally { await none.close(); }
  const now = new Date().toISOString();
  const open = [
    { id: "to-a", kind: "sent", state: "open", name: "Alice", amount: 25, created: now },
    { id: "to-c", kind: "sent", state: "open", name: "Carol", amount: null, created: now },
  ];
  const app = await harness({ open });
  try {
    assert.ok(!app.button("One open request"));
    await app.click("Two open requests");
    assert.ok(!app.gear(), "no gear over the list");
    const rows = [...app.host.querySelectorAll("li button")].map(button => button.textContent);
    assert.equal(rows.length, 2, "only the open requests");
    assert.match(rows[0], /Alice/); assert.match(rows[0], /Asked just now/); assert.match(rows[0], /₿ 25/);
    assert.match(rows[1], /Carol/); assert.match(rows[1], /Any amount/);
    await app.click("Back to the request");
    assert.ok(app.button("Show QR"), "Back: the pad");
    await app.click("Two open requests");
    await app.click([...app.host.querySelectorAll("li button")][1]);
    assert.equal(app.openedRows.length, 0, "nothing opens in Activity");
    assert.match(app.host.textContent, /You asked Carol/, "the row tapped, in the list's place");
    assert.match(app.host.textContent, /Any amount/);
    assert.match(app.host.textContent, /Waiting for Carol to pay/, "how it stands, in words");
    assert.ok(!app.gear(), "no gear over it");
    await app.click("Back to the open requests");
    assert.equal([...app.host.querySelectorAll("li button")].length, 2, "Back: the list");
  } finally { await app.close(); }
  const one = await harness({ open: open.slice(0, 1) });
  try { assert.ok(one.button("One open request")); } finally { await one.close(); }
});

test("real RequestPanel: Ask contact lists the contacts, the Faucet and + not among them, and a tap asks one for the pad's amount at once", async () => {
  const app = await harness({ faucet: { onOpen: () => {} } });
  try {
    await typeAmount(app.host, "Delete"); await typeAmount(app.host, "25");
    await app.click("Ask a contact");
    assert.ok(!app.gear(), "no gear over the list");
    assert.ok(!app.button("Faucet") && !app.button("Ask Faucet"), "no Faucet");
    assert.ok(!app.button("Add contact"), "and no +");
    const bob = app.button("Ask Bob");
    assert.equal(bob.disabled, true, "a contact with no courier is greyed");
    assert.match(bob.textContent, /Pays directly only: no requests/);
    assert.doesNotMatch(app.button("Ask Alice").textContent, /courier\.test/, "no courier named");
    await app.click("Back to the request");
    assert.ok(app.button("Show QR"), "Back: the pad");
    assert.match(app.host.querySelector("header").textContent, /₿ 25/, "which kept the amount");
    assert.equal(app.asks.length, 0, "Back asks nobody");
    await app.click("Ask a contact");
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 1, "asked with no step between");
    assert.equal(app.asks[0][0].name, "Alice"); assert.equal(app.asks[0][0].view, "book-view", "under the book that listed her");
    assert.equal(app.asks[0][1], 25);
    assert.match(app.button("Ask Alice").textContent, /Asked/, "her row says so for a moment");
    await app.wait(500);
    assert.equal(app.asks[1][0], null, "then Activity");
  } finally { await app.close(); }
});

test("real RequestPanel: a failed ask stays on the list with the reason", async () => {
  const app = await harness({ ask: async () => { throw new Error("Courier unreachable"); } });
  try {
    await app.click("Ask a contact");
    await app.click("Ask Alice");
    assert.match(app.host.textContent, /Courier unreachable/);
    assert.ok(app.button("Ask Alice"), "still on the list");
    await app.wait(500);
    assert.equal(app.asks.length, 1, "and not on to Activity");
    await app.click("Back to the request");
    assert.doesNotMatch(app.host.textContent, /Courier unreachable/, "the reason stays with the list");
  } finally { await app.close(); }
});

test("real RequestPanel: on a desktop the pad's Copy copies the request at once, or the one made for a new amount", async () => {
  const app = await harness();
  try {
    await app.click("Copy the request link");
    assert.equal(app.copied.length, 1, "copied at once");
    assert.match(app.copied[0], /original/, "the request on show, for the amount on the pad");
    assert.equal(app.requests.length, 0, "and nothing new made");
    await typeAmount(app.host, "Delete"); await typeAmount(app.host, "9");
    await app.click("Copy the request link");
    assert.equal(app.requests.length, 1); assert.equal(app.requests[0][0], 9, "a new amount makes its request");
    assert.equal(app.copied.length, 2);
    assert.match(app.copied[1], /new-1/, "which is what is copied");
    assert.ok(!app.code(), "staying on the pad");
  } finally { await app.close(); }
});

test("real RequestPanel: on a phone the pad's middle button is Share, the share sheet with the request link", async () => {
  const app = await harness({ phone: true });
  try {
    assert.ok(!app.button("Copy the request link"));
    await app.click("Share the request link");
    assert.equal(app.shared.length, 1);
    assert.match(app.shared[0].url, /original/);
    assert.equal(app.copied.length, 0);
  } finally { await app.close(); }
});

test("real RequestPanel: Show QR puts the code over the whole screen under Requesting and the amount, with Copy, and Escape goes back to the pad", async () => {
  const app = await harness();
  try {
    await app.click("Show QR");
    const code = app.code();
    assert.ok(code);
    assert.equal(code.querySelector("h2")?.textContent, "Requesting");
    assert.match(code.textContent, /₿ 5/);
    assert.doesNotMatch(code.textContent, /original/, "the request itself is not shown");
    assert.ok(app.button("Copy"), "one action under the code");
    await app.click("Copy");
    assert.match(app.copied[0], /original/);
    await app.escape();
    assert.ok(!app.code(), "Escape: the pad");
    assert.match(app.host.querySelector("header").textContent, /₿ 5/, "which kept the amount");
    await app.click("Show QR");
    await app.closeCode();
    assert.ok(!app.code() && app.button("Show QR"), "a tap does the same");
  } finally { await app.close(); }
});

// Dollars take a decimal point, once, and two digits after it, as on
// upstream's pad: in ₿ there is no decimal point, its place left empty.
test("real RequestPanel: in dollars the pad has a decimal point, used once, with two digits after it", async () => {
  const app = await harness({ shown: null, price: 1_000_000, draft: { current: null } });
  const top = app.host.querySelector("header");
  try {
    assert.equal(app.button("Decimal point"), undefined, "none in ₿");
    await app.click("Currency: $");
    await typeAmount(app.host, "Decimal point");
    assert.match(top.textContent, /\$0\./, "a point on an empty pad is 0.");
    await typeAmount(app.host, "0");
    await typeAmount(app.host, "Decimal point");
    await typeAmount(app.host, "7");
    await typeAmount(app.host, "9");
    assert.match(top.textContent, /\$0\.07/, "a second point and a third digit after it are refused");
    await app.click("Show QR");
    assert.equal(app.requests.at(-1)[0], 7, "7 cents is ₿ 7 at this price");
    await app.closeCode();
    await app.click("Currency: ₿");
    assert.match(top.textContent, /₿ 7/);
    await app.click("Currency: $");
    assert.match(top.textContent, /\$0\.07/, "back in dollars, to the cent");
    await typeAmount(app.host, "Delete"); await typeAmount(app.host, "Delete");
    assert.match(top.textContent, /\$0\.(?!\d)/, "Delete takes the digits off one by one");
  } finally { await app.close(); }
});

test("real RequestPanel: the pad's amount and ₿/$ survive its settings, Ask contact, its code, and another tab and back", async () => {
  const app = await harness({ shown: null, price: 100_000, draft: { current: null } });
  const top = app.host.querySelector("header");
  const pressed = label => app.button(label).getAttribute("aria-pressed");
  try {
    await app.click("Currency: $");
    assert.equal(app.stored.get("glass_currency"), JSON.stringify("usd"), "the choice kept in this browser");
    await typeAmount(app.host, "12"); await typeAmount(app.host, "Decimal point"); await typeAmount(app.host, "34");
    assert.match(top.textContent, /\$12\.34/);
    await app.click("Request settings"); await app.click("Close settings");
    assert.match(top.textContent, /\$12\.34/, "through the settings");
    await app.click("Ask a contact"); await app.click("Back to the request");
    assert.match(top.textContent, /\$12\.34/, "through Ask contact");
    await app.click("Show QR");
    assert.equal(app.requests.at(-1)[0], 12_340, "the code asks for the amount in ₿");
    await app.closeCode();
    assert.match(top.textContent, /\$12\.34/, "through its code");
    await app.remount();
    assert.match(top.textContent, /\$12\.34/, "through another tab");
    assert.equal(pressed("Currency: $"), "true", "in dollars still");
  } finally { await app.close(); }
  // With no holder, the panel opened again starts afresh, in the currency
  // last chosen.
  const fresh = await harness({ shown: null, price: 100_000 });
  try {
    await fresh.click("Currency: $");
    await typeAmount(fresh.host, "1234");
    await fresh.remount();
    assert.doesNotMatch(fresh.host.querySelector("header").textContent, /12\.34/);
    assert.equal(fresh.button("Currency: $").getAttribute("aria-pressed"), "true");
  } finally { await fresh.close(); }
});

test("real RequestPanel: leading zeros are not typed, a contact's pad starts at ₿ 0 whatever the pad was left at, and a sub-cent amount stays in ₿", async () => {
  const app = await harness({ shown: null });
  try {
    await typeAmount(app.host, "0005");
    assert.match(app.host.querySelector("header").textContent, /₿ 5/);
    await typeAmount(app.host, "Delete");
    assert.match(app.host.querySelector("header").textContent, /₿ 0/, "one Delete clears it: the zeros were never typed");
  } finally { await app.close(); }
  const asking = await harness({ askAlice: true, draft: { current: { amountStr: "5000", inUsd: false, sats: 5000 } } });
  try {
    assert.match(asking.host.querySelector("header").textContent, /₿ 0/, "not the amount left on the ordinary pad");
  } finally { await asking.close(); }
  // ₿ 3 is under a cent at this price: in dollars it would read $0.00 and ask for nothing.
  const small = await harness({ shown: { request: "original", amount: 3, memo: "" }, price: 100_000, stored: new Map([["glass_currency", JSON.stringify("usd")]]) });
  try {
    assert.match(small.host.querySelector("header").textContent, /₿ 3/);
    assert.equal(small.button("Currency: ₿").getAttribute("aria-pressed"), "true");
  } finally { await small.close(); }
});

test("real RequestPanel: the settings end with Appearance, System, Light or Dark, which theme.js saves", async () => {
  const app = await harness();
  try {
    await app.click("Request settings");
    const group = app.host.querySelector('[role="group"][aria-label="Appearance"]');
    assert.ok(group, "an Appearance control");
    assert.deepEqual([...group.querySelectorAll("button")].map(button => button.textContent), ["System", "Light", "Dark"]);
    assert.ok(!group.parentElement.nextElementSibling, "the last row");
    assert.equal(app.button("Appearance: System").getAttribute("aria-pressed"), "true", "as theme.js reads it");
    await app.click("Appearance: Dark");
    assert.deepEqual(app.themes, ["dark"]);
    assert.equal(app.button("Appearance: Dark").getAttribute("aria-pressed"), "true");
    await app.click("Appearance: System");
    assert.deepEqual(app.themes, ["dark", "system"]);
  } finally { await app.close(); }
});
