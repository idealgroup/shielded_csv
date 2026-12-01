import { typeAmount } from "./native-amount.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { shellActions } from "./shell-actions.js";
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
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const motion = new Proxy({}, { get: (_, tag) => element(tag) });

async function harness({ initialMode, preferredMode = "qr", shown = { request: "original", amount: 5, memo: "existing message" }, price = 0, create, faucet, checkCourier = async () => {} } = {}) {
  const copied = [];
  const stored = new Map([["glass_request_mode", JSON.stringify(preferredMode)]]);
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const metadata = createWalletMetadata({ storage, scope: ["test"] });
  metadata.activate("test-wallet");
  const alice = { id: 1, name: "Alice", card: "alice-card", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
  const book = { contacts: [alice], introductions: [], requested: [], sent: [], received: [], addresses: {} };
  let couriers = { current: "https://courier.test", standard: "https://courier.test", known: [] };
  const paid = [];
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
    navigator: { userAgent: "Test" }, matchMedia: () => ({ matches: false }), localStorage: storage,
    URL, URLSearchParams, setTimeout, clearTimeout, setInterval, clearInterval,
    addEventListener() {}, ResizeObserver: class { observe() {} disconnect() {} },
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
          onClick, disabled, type, className, "aria-label": props["aria-label"], "aria-pressed": props["aria-pressed"],
        }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef, trailing, readOnly }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, ref: inputRef, readOnly, onChange: event => onChange?.(event.target.value) }), trailing) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(value) { copied.push(value); }, status: "" }) };
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, value, onValueChange }) =>
        React.createElement("div", { "aria-label": label }, options.map(option =>
          React.createElement("button", { key: option.value, "aria-pressed": value === option.value, onClick: () => onValueChange(option.value) }, option.label))) };
      if (name === "./motion.jsx") return { Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), EmptyState: wrapper, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, TEXT_ACTION: "", Balance: ({ balance, text }) => React.createElement("span", null, text ?? `₿ ${balance}`) };
      if (name === "./faucet.jsx") return { faucetLine: () => "Ask for coins", faucetPays: () => false, useFaucetOffers: () => ({}), useFaucetStalled: () => false };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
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
  const header = document.createElement("header"); const foot = document.createElement("footer");
  host.append(header, foot); document.body.append(host);
  const pane = document.createElement("main"); host.append(pane);
  const requests = [];
  const root = createRoot(pane);
  let present = true, rerender;
  function App() {
    const [entry, setEntry] = React.useState(shown);
    rerender = React.useReducer(n => n + 1, 0)[1];
    return React.createElement(context.module.exports.RequestPanel, {
      request: "any-amount", shown: entry, book, price,
      header, foot, initialMode, faucet, actions: { shareCard: async () => false }, acceptCards: { on: true, toggle() {} }, onCourier() {}, onAsk: async () => {}, onPay: request => paid.push(request),
      onCreate: async (...args) => {
        requests.push(args);
        return create ? create(...args) : { request: `new-${requests.length}`, amount: args[0], memo: args[1] };
      },
      onShow: request => setEntry(request ? { request, amount: requests.at(-1)?.[0], memo: requests.at(-1)?.[1] } : null),
    });
  }
  await act(async () => { root.render(React.createElement(App)); await tick(); });
  return {
    host, stored, requests, copied, paid,
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    card() { return host.querySelector('[role="group"][aria-label^="Requested amount,"]') ?? undefined; },
    amountKey(key) { return typeAmount(host, key); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async settle(action) { await act(async () => { action(); await tick(); }); },
    // The tab starts to slide away: Motion tells the panel it is leaving.
    async leave() { await act(async () => { present = false; rerender(); await tick(); }); },
    async close() { await act(async () => root.unmount()); host.remove(); },
  };
}

test("real RequestPanel: the single Request action opens a QR with Copy disabled until the draft is saved", async () => {
  const gate = deferred();
  const app = await harness({ shown: null, create: async (amount, memo) => {
    await gate.promise;
    return { request: "saved-draft", amount, memo };
  } });
  try {
    assert.ok(app.button("Ask a contact"));
    await app.click("Add amount");
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'), "the wallet's pad, in the code's place");
    assert.ok(!app.host.querySelector('input[aria-label="Amount"]'), "no field for the system keyboard");
    await app.amountKey("7");
    assert.ok(!app.button("Copy link"));
    await app.click("Done");
    assert.equal(app.button("Copy link").disabled, true);
    await app.settle(gate.resolve);
    await app.click("Copy link");
    assert.match(app.copied[0], /saved-draft/);
  } finally { gate.resolve(); await app.close(); }
});

test("real RequestPanel: Show QR keeps the tappable amount inside the card", async () => {
  const app = await harness({ shown: null, price: 1_000_000 });
  try {
    assert.match(app.card().textContent, /Any amount/);
    assert.ok(app.card().contains(app.button("Add amount")));
    await app.click("Add amount");
    await app.click("$");
    await app.amountKey("Decimal point");
    await app.amountKey("0");
    await app.amountKey("Decimal point");
    await app.amountKey("7");
    await app.amountKey("9");
    await app.click("Done");
    assert.equal(app.card().querySelector('output[aria-label="Amount"]').value, "0.07");
    assert.equal(app.requests[0][0], 7);
    await app.click("₿");
    assert.equal(app.card().querySelector('output[aria-label="Amount"]').value, "7");
    assert.equal(app.requests.length, 1, "switching currency only changes the display");
  } finally { await app.close(); }
});

test("real RequestPanel: find a contact on the QR and review the same amount", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    await app.amountKey("7");
    await app.click("Done");
    const copy = app.button("Copy link");
    const choose = app.button("Ask a contact");
    await app.click(choose);
    assert.ok(app.button("Alice"));
    assert.ok(app.button("Add contact"), "the list ends in +");
    assert.equal(app.button("Ask a contact"), choose);
    assert.equal(app.button("Copy link"), copy);
    await app.click(copy);
    assert.match(app.copied[0], /new-1/);
    await app.fill("Find a contact", "unknown");
    assert.ok(app.button("Add contact"));
    assert.ok(!app.button("Alice"));
    await app.click("Close contact picker");
    assert.ok(app.button("Copy link"));
    await app.click("Ask a contact");
    await app.fill("Find a contact", "LiC");
    const search = app.host.querySelector('input[aria-label="Find a contact"]');
    assert.equal(search.getAttribute("enterkeyhint"), "done");
    await act(async () => {
      search.focus();
      search.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, isComposing: true }));
      assert.equal(document.activeElement, search, "Enter used to compose text keeps focus");
      search.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });
    assert.notEqual(document.activeElement, search);
    assert.equal(search.value, "LiC", "Done keeps the search query");
    assert.ok(app.button("Add contact"), "the list ends in +");
    await app.click("Alice");
    assert.ok(app.button("Ask Alice"));
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').value, "7");
  } finally { await app.close(); }
});

test("real RequestPanel: reopening an in-flight QR edit preserves its terms and does not queue the old request", async () => {
  const gate = deferred();
  const app = await harness({ create: async (amount, memo) => { await gate.promise; return { request: "new", amount, memo }; } });
  try {
    await app.click("Edit amount");
    await app.amountKey("Delete"); await app.amountKey("7"); await app.click("Done");
    assert.equal(app.button("Copy link").disabled, true);
    await app.click("Edit amount");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').value, "7");
    assert.ok(!app.host.querySelector("textarea"));
    await app.click("Done");
    assert.equal(app.requests.length, 1, "unchanged pending terms must not create another request");
    await app.settle(() => gate.resolve());
    assert.equal(app.button("Copy link").disabled, false);
  } finally { gate.resolve(); await app.close(); }
});

test("real RequestPanel: a tab that starts to leave offers nothing of the request it last showed", async () => {
  const app = await harness({ initialMode: "qr" });
  try {
    assert.equal(app.button("Copy link").disabled, false);
    await app.leave();
    assert.equal(app.button("Copy link").disabled, true);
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
      await app.click("Edit amount");
      await app.amountKey("Delete"); await app.amountKey("7"); await app.click("Done");
      await app.click("Edit amount"); await app.amountKey("Delete"); await app.amountKey("9"); await app.click("Done");
      await app.settle(() => first.resolve());
      assert.equal(app.requests.length, 2, `older ${outcome} must allow the newer save to start`);
      assert.ok(app.card(), `older ${outcome} must not return to the pad`);
      assert.equal(app.button("Copy link").disabled, true, `older ${outcome} must retain the latest placeholder`);
      assert.match(app.card().getAttribute("aria-label"), /₿ 9/, outcome);
      await app.settle(() => second.resolve());
      assert.equal(app.button("Copy link").disabled, false, outcome);
      assert.match(app.card().getAttribute("aria-label"), /₿ 9/, outcome);
    } finally { first.resolve(); second.resolve(); await app.close(); }
  }
});

test("real RequestPanel: Activity can open a QR directly and a normal visit opens the any-amount QR despite a legacy contacts preference", async () => {
  const app = await harness({ initialMode: "qr", preferredMode: "contacts" });
  try {
    assert.ok(app.card());
    assert.equal(app.stored.get("glass_request_mode"), '"contacts"');
  } finally { await app.close(); }
  const nextVisit = await harness({ preferredMode: "contacts", shown: null });
  try { assert.ok(nextVisit.button("Add amount")); assert.match(nextVisit.card().textContent, /Any amount/); }
  finally { await nextVisit.close(); }
});

test("real RequestPanel: a contact's page opens in the contacts card, and its × returns to the rows", async () => {
  const app = await harness({ preferredMode: "contacts", shown: null, price: 1_000_000 });
  try {
    await app.click("Add amount");
    await app.click("$");
    await app.amountKey("1");
    await app.amountKey("Decimal point");
    await app.amountKey("7");
    await app.click("Done");
    await app.click("Ask a contact");
    await app.click("Alice");
    await app.click("Close contact pad");
    await app.click("Contacts");
    const currency = app.button("$");
    const heading = currency.closest(".wallet-card-input");
    const card = app.button("Alice").closest("[data-card]");
    assert.equal(heading.querySelector('output[aria-label="Amount"]').value, "1.7");
    assert.ok(card.contains(heading));
    assert.ok(heading.classList.contains("border-b"));
    assert.ok(!app.host.querySelector('input[aria-label="Request from"]'));
    await app.click("Alice");
    await app.click("Edit Alice");
    assert.equal(app.host.querySelector('input[aria-label="Name"]').value, "Alice");
    assert.ok(!app.button("Close contacts"), "one × on the card: the page's");
    await app.click("Close contact page");
    assert.ok(app.button("Alice"), "the rows again");
    await app.click("Alice");
    await app.click("Request from Alice");
    assert.ok(app.button("Ask Alice"));
    assert.equal(app.host.querySelector('input[aria-label="Request from"]').value, "Alice");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').value, "1.7");
    assert.equal(app.button("$").getAttribute("aria-pressed"), "true", "still in dollars");
  } finally { await app.close(); }
});

test("real RequestPanel: a QR save failure returns to the pad with its draft and error", async () => {
  let blocked = true;
  const app = await harness({ create: async (amount, memo) => {
    if (blocked) throw new DOMException("Browser storage is full", "QuotaExceededError");
    return { request: "saved-retry", amount, memo };
  } });
  try {
    await app.click("Edit amount");
    await app.amountKey("Delete"); await app.amountKey("7"); await app.click("Done");
    assert.ok(app.button("Done"), "failed save must leave a visible retry");
    assert.match(app.host.textContent, /Browser storage is full/);
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').value, "7");
    assert.ok(!app.host.querySelector("textarea"));
    assert.equal(app.card(), undefined, "an old QR must not replace the failed draft silently");
    blocked = false;
    await app.click("Done");
    assert.equal(app.button("Copy link").disabled, false);
    assert.match(app.card().getAttribute("aria-label"), /₿ 7/);
  } finally { await app.close(); }
});

for (const destination of ["Ask a contact", "Request settings"]) {
  test(`real RequestPanel: a delayed QR save failure preserves navigation to ${destination}`, async () => {
    let failSave;
    const save = new Promise((resolve, reject) => { failSave = reject; });
    const app = await harness({ create: async () => save });
    try {
      await app.click("Edit amount");
      await app.amountKey("Delete"); await app.amountKey("7"); await app.click("Done");
      if (destination === "Ask a contact") {
        await app.click("Ask a contact");
        await app.click("Alice");
      } else await app.click(destination);
      await app.settle(() => failSave(new DOMException("Storage full", "QuotaExceededError")));
      assert.ok(!app.button("Done"), "a late failure must not force the pad back on screen");
      assert.match(app.host.querySelector('[role="alert"]').textContent, /Storage full/);
      if (destination === "Ask a contact") assert.ok(app.button("Ask Alice"));
      else {
        assert.ok(app.button("Close settings"));
        assert.ok(!app.host.querySelector('input[aria-label="Request"]'));
      }
    } finally { await app.close(); }
  });
}

test("real RequestPanel: Get coins is not on the code or in the foot (it is in Activity's card)", async () => {
  const app = await harness({ faucet: { onOpen: () => {} } });
  try { assert.ok(!app.button("Get coins")); } finally { await app.close(); }
});

test("real RequestPanel: the Faucet is a contact with no Edit, whose Request opens its page and whose Send needs its request", async () => {
  for (const request of [null, "faucet-request"]) {
    let opened = 0;
    const app = await harness({ initialMode: "contacts", faucet: { request, onOpen: () => { opened++; } } });
    try {
      await app.click("Faucet");
      assert.ok(!app.button("Edit Faucet"), "no page to edit");
      assert.equal(app.button("Send to Faucet").disabled, !request, "Send is greyed while the faucet names no request");
      await app.click("Request from Faucet");
      assert.equal(opened, 1, "Request opens the faucet's page");
      if (request) {
        await app.click("Send to Faucet");
        assert.deepEqual(app.paid, ["faucet-request"]);
      }
    } finally { await app.close(); }
  }
});

test("real RequestPanel: + puts the courier form in the courier box, × closes it, and a courier added returns to the list", async () => {
  const app = await harness({ checkCourier: async url => { if (url.includes("down")) throw new Error("That courier did not answer"); } });
  const row = text => [...app.host.querySelectorAll("button")].find(button => button.textContent.includes(text));
  try {
    await app.click("Request settings");
    await app.click(row("Courier"));
    assert.ok(row("No courier"), "the couriers are listed");
    await app.click("Add a courier");
    const field = app.host.querySelector('input[aria-label="Courier URL"]');
    assert.ok(field, "the form is in the box");
    assert.equal(document.activeElement, field, "focused in the tap that opened it");
    assert.equal(row("No courier"), undefined, "in place of the list");
    assert.ok(!app.button("Add a courier"), "+ reads × while the form shows");
    await app.click("Close the courier form");
    assert.ok(!app.host.querySelector('input[aria-label="Courier URL"]'));
    assert.ok(row("No courier") && app.button("Add a courier"), "the list again");
    await app.click("Add a courier");
    await app.fill("Courier URL", "https://down.test"); await app.click("Add");
    assert.ok(app.host.querySelector('input[aria-label="Courier URL"]'), "a courier that does not answer keeps the form");
    await app.fill("Courier URL", "https://other.test/"); await app.click("Add");
    assert.ok(!app.host.querySelector('input[aria-label="Courier URL"]'), "added: the list again");
    assert.equal(row("other.test")?.getAttribute("aria-pressed"), "true", "and it is the courier now");
  } finally { await app.close(); }
});

test("real RequestPanel: Contacts and Settings are under the tab bar on every screen, with no Back there", async () => {
  const app = await harness({ shown: null });
  const foot = app.host.querySelector("footer");
  // The contacts list's row, which opens to Send, Request and Edit.
  const listed = () => app.button("Alice")?.hasAttribute("aria-expanded");
  const toggles = () => [...foot.querySelectorAll("button")].map(button => button.getAttribute("aria-label"));
  try {
    assert.deepEqual(toggles(), ["Contacts", "Request settings"], "on the code");
    await app.click("Add amount");
    await app.amountKey("7");
    assert.deepEqual(toggles(), ["Contacts", "Request settings"], "on the amount pad");
    await app.click("Contacts");
    assert.ok(listed(), "the contacts list, from the pad");
    assert.equal(app.host.querySelector('.wallet-card-input output[aria-label="Amount"]').value, "7", "with the amount typed");
    assert.deepEqual(toggles(), ["Back to Request", "Request settings"]);
    await app.click("Request settings");
    assert.ok(app.button("Close settings"));
    assert.deepEqual(toggles(), ["Contacts", "Close settings"], "Contacts stays offered while the settings show");
    await app.click("Close settings");
    assert.ok(listed(), "the settings close back to the contacts");
    await app.click("Back to Request");
    assert.ok(app.card(), "the code again");
    await app.click("Contacts");
    await app.click("Close contacts");
    assert.ok(app.card(), "the list's × shows the code too");

    await app.click("Ask a contact");
    await app.click("Alice");
    assert.ok(app.button("Ask Alice"), "the contact pad");
    assert.deepEqual(toggles(), ["Contacts", "Request settings"], "on the contact pad, with no Back");
    await app.click("Close contact pad");
    assert.ok(app.button("Alice") && app.button("Close contact picker"), "back to the code's picker it was opened from");
    await app.click("Close contact picker");
    await app.click("Contacts");
    await app.click("Alice"); await app.click("Request from Alice");
    await app.click("Close contact pad");
    assert.ok(listed(), "back to the contacts list it was opened from");
    await app.click("Alice"); await app.click("Request from Alice");
    assert.ok(app.button("Ask Alice"));
    await app.click("Contacts");
    assert.ok(listed() && !app.button("Ask Alice"), "Contacts from the contact pad shows the list");
  } finally { await app.close(); }
});

test("real RequestPanel: a form in the contacts card or the code's picker has one × that returns to the rows", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Contacts");
    await app.click("Add contact");
    assert.ok(!app.button("Close contacts"), "no second ×");
    await app.click("Close add contact");
    assert.ok(app.button("Alice")?.hasAttribute("aria-expanded") && app.button("Close contacts"), "the rows again");
    await app.click("Close contacts");
    await app.click("Ask a contact");
    await app.click("Add contact");
    assert.ok(!app.button("Close contact picker") && !app.host.querySelector('input[aria-label="Find a contact"]'), "the search makes way");
    await app.click("Close add contact");
    assert.ok(app.button("Alice") && app.button("Close contact picker"), "the picker's rows again");
  } finally { await app.close(); }
});
