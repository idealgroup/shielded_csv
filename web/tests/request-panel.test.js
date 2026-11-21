import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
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
const compile = file => transformSync(readFileSync(new URL(file, import.meta.url), "utf8"), {
  loader: "jsx", format: "cjs", jsxFactory: "h",
}).code;
const code = compile("../client/src/main.jsx");
// The faucet's own helpers (what it offers, whether it pays), as the app has them.
const faucetCode = compile("../client/src/faucet.jsx");
const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const motion = new Proxy({}, { get: (_, tag) => element(tag) });

async function harness({ initialView, shown = { request: "original", amount: 5, memo: "existing message" }, create, ask, faucet } = {}) {
  const stored = new Map();
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const metadata = createWalletMetadata({ storage, scope: ["test"] });
  metadata.activate("test-wallet");
  const alice = { id: 1, name: "Alice", card: "alice-card", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
  const book = { contacts: [alice], introductions: [], requested: [], addresses: {} };
  const wallet = {
    subscribeEvents: () => () => {},
    handOutRequest: async (request, start) => { start(); },
    metadata,
    pendingGifts: () => [], hasStoredWallet: () => false, isGiftSecret: () => false,
    createWallet: async () => {}, courier: () => ({ current: "https://courier.test", standard: "https://courier.test", known: [] }),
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
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy() {}, status: "" }) };
      // A closing modal keeps receiving children during its exit animation.
      // Rendering that exit frame lets assertions catch a blank/retitled panel.
      if (name.includes("modal")) return { Modal: ({ open, onClose, title, children }) => React.createElement("section", { "data-modal-open": String(open) },
        React.createElement("h2", null, title), React.createElement("button", { "aria-label": "Close modal", onClick: onClose }), children) };
      if (name === "./motion.jsx") return { Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: wrapper };
      if (name === "./shell.jsx") return { formatBtc: amount => `₿ ${amount}`, useFit: () => () => {} };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name.includes("request-history")) return require("../client/src/request-history.js");
      if (name.includes("contact-book")) return require("../client/src/contact-book.js");
      if (name.includes("wallet-metadata")) return require("../client/src/wallet-metadata.js");
      if (name === "./faucet.jsx") {
        const faucetContext = { ...context, module: { exports: {} } };
        vm.runInNewContext(faucetCode, faucetContext);
        return faucetContext.module.exports;
      }
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("div");
  const header = document.createElement("header"); const foot = document.createElement("footer");
  host.append(header, foot); document.body.append(host);
  const pane = document.createElement("main"); host.append(pane);
  const requests = [], asks = [], left = [];
  const root = createRoot(pane);
  let present = true, rerender;
  function App() {
    const [entry, setEntry] = React.useState(shown);
    rerender = React.useReducer(n => n + 1, 0)[1];
    return React.createElement(context.module.exports.RequestPanel, {
      request: "any-amount", shown: entry, book, price: 0,
      header, foot, initialView, faucet, onFoot() {}, actions: {}, onCourier() {},
      // The ask itself; null, once it is made, leaves for Activity.
      onAsk: async (...args) => { if (!args[0]) return void left.push(true); asks.push(args); if (ask) await ask(...args); },
      onCreate: async (...args) => {
        requests.push(args);
        return create ? create(...args) : { request: `new-${requests.length}`, amount: args[0], memo: args[1] };
      },
      onShow: request => setEntry(request ? { request, amount: requests.at(-1)?.[0], memo: requests.at(-1)?.[1] } : null),
    });
  }
  await act(async () => { root.render(React.createElement(App)); await tick(); });
  return {
    host, stored, requests, asks, left,
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    card() { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label")?.startsWith("Change the amount or message")); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"], textarea[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // The message on the pad, and the buttons that ask the faucet.
    message() { return host.querySelector('textarea[aria-label="Message"]')?.value; },
    faucetButtons() { return [...host.querySelectorAll("button")].filter(button => button.textContent.startsWith("Faucet") || button.getAttribute("aria-label") === "Ask Faucet"); },
    async settle(action) { await act(async () => { action(); await tick(); }); },
    // The tab starts to slide away: Motion tells the panel it is leaving.
    async leave() { await act(async () => { present = false; rerender(); await tick(); }); },
    async close() { await act(async () => root.unmount()); host.remove(); },
  };
}

test("real RequestPanel: Request opens on an empty pad, and on its code for a request tapped in Activity", async () => {
  const app = await harness();
  try {
    assert.equal(app.card(), undefined, "Request opens on the pad, not the code");
    assert.ok(app.button("Show QR")); assert.ok(app.button("Ask a contact")); assert.ok(app.button("7"));
    assert.equal(app.message(), "", "the request on show is not typed on the pad");
    assert.match(app.host.textContent, /₿ 0/);
    assert.match(app.host.textContent, /Any amount/);
    assert.equal(app.button("Back"), undefined, "the pad has no Back");
    assert.ok(app.button("Request settings"), "the gear stays on the pad");
    assert.equal(app.button("Contacts"), undefined, "no mode switch");
    await app.click("Show QR");
    assert.equal(app.requests.length, 0, "the any-amount request issues none");
    assert.doesNotMatch(app.card().getAttribute("aria-label"), /₿ 5|existing message/, "an empty pad shows the any-amount request");
    assert.equal(app.stored.has("glass_request_mode"), false, "no mode is remembered");
  } finally { await app.close(); }
  const fromActivity = await harness({ initialView: "qr" });
  try {
    assert.match(fromActivity.card().getAttribute("aria-label"), /₿ 5, existing message/); assert.equal(fromActivity.button("Show QR"), undefined);
    await fromActivity.click(fromActivity.card());
    assert.equal(fromActivity.message(), "existing message", "its amount and message are on the pad behind it");
    assert.match(fromActivity.host.textContent, /₿ 5/);
    await fromActivity.click("Show QR");
    assert.equal(fromActivity.requests.length, 0, "showing the request on show again issues none");
    assert.match(fromActivity.card().getAttribute("aria-label"), /₿ 5, existing message/);
  }
  finally { await fromActivity.close(); }
});

test("real RequestPanel: Show QR carries the amount and message, and Back or the card keeps them on the pad", async () => {
  const app = await harness({ shown: null });
  try {
    await app.fill("Message", "Lunch"); await app.click("8"); await app.click("0"); await app.click("0");
    await app.click("Show QR");
    assert.deepEqual(app.requests.map(([amount, memo]) => [amount, memo]), [[800, "Lunch"]]);
    assert.match(app.card().getAttribute("aria-label"), /₿ 800, Lunch/);
    await app.click("Back");
    assert.equal(app.card(), undefined);
    assert.equal(app.message(), "Lunch");
    assert.match(app.host.textContent, /₿ 800/);
    await app.click("Show QR");
    assert.equal(app.requests.length, 1, "unchanged terms ask no new request");
    await app.click(app.card());
    assert.equal(app.message(), "Lunch", "a tap on the card returns to the pad too");
    assert.ok(app.button("Show QR"));
  } finally { await app.close(); }
});

test("real RequestPanel: zero asks any amount, on the code and of a contact", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Show QR");
    assert.equal(app.requests.length, 0, "an open request is the any-amount one, issued ahead");
    assert.match(app.card().getAttribute("aria-label"), /any amount/);
    await app.click("Back"); await app.click("Ask a contact");
    assert.match(app.host.textContent, /Asking for any amount/);
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 1);
    const [contact, amount, memo] = app.asks[0];
    assert.equal(contact.name, "Alice"); assert.equal(amount, 0); assert.equal(memo, "");
  } finally { await app.close(); }
});

test("real RequestPanel: a tap on a contact asks them for the amount and message on the pad, with no second pad", async () => {
  const app = await harness({ shown: null });
  try {
    await app.fill("Message", "Rent"); await app.click("8"); await app.click("0"); await app.click("0");
    await app.click("Ask a contact");
    assert.match(app.host.textContent, /Asking for ₿ 800/);
    assert.match(app.host.textContent, /Rent/);
    assert.ok(app.button("My card")); assert.ok(app.button("Add contact"));
    assert.equal(app.button("Show QR"), undefined, "the contacts replace the pad");
    await app.click("Back");
    assert.equal(app.message(), "Rent", "Back keeps the message");
    assert.match(app.host.textContent, /₿ 800/);
    await app.click("Ask a contact");
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 1);
    assert.equal(app.asks[0][0].card, "alice-card");
    assert.deepEqual(app.asks[0].slice(1), [800, "Rent"]);
    assert.equal(app.requests.length, 0, "asking a contact does not change the request on show");
    assert.equal(app.button("7"), undefined, "no second pad opens");
    assert.match(app.host.textContent, /Asked Alice/);
  } finally { await app.close(); }
});

test("real RequestPanel: a contact ask that fails says why and can be tapped again", async () => {
  let fail = true;
  const app = await harness({ ask: async () => { if (fail) throw new Error("Courier unreachable"); } });
  try {
    await app.click("Ask a contact"); await app.click("Ask Alice");
    assert.match(app.host.querySelector('[role="alert"]').textContent, /Courier unreachable/);
    fail = false;
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 2);
    assert.match(app.host.textContent, /Asked Alice/);
  } finally { await app.close(); }
});

test("real RequestPanel: a contact ask answered after Back leaves the new draft on the pad", async () => {
  let answer;
  const app = await harness({ ask: () => new Promise(resolve => { answer = resolve; }) });
  try {
    await app.click("Ask a contact"); await app.click("Ask Alice");
    await app.click("Back");
    await app.click("7"); await app.fill("Message", "tea");
    await app.settle(() => answer());
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
    assert.deepEqual(app.left, [], "Request does not leave for Activity");
    assert.ok(app.button("Show QR"), "the pad is still up");
    assert.equal(app.message(), "tea");
    await app.click("Ask a contact");
    assert.match(app.host.textContent, /Asking for ₿ 7/);
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 2, "the contact can be asked again");
  } finally { await app.close(); }
});

test("real RequestPanel: a contact ask answered after the contacts are opened again leaves the new draft", async () => {
  let answer;
  const app = await harness({ ask: () => new Promise(resolve => { answer = resolve; }) });
  try {
    await app.click("Ask a contact"); await app.click("Ask Alice");
    await app.click("Back");
    await app.click("7"); await app.fill("Message", "tea");
    await app.click("Ask a contact");
    await app.settle(() => answer());
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
    assert.deepEqual(app.left, [], "Request does not leave for Activity");
    assert.match(app.host.textContent, /Asking for ₿ 7/);
    await app.click("Back");
    assert.equal(app.message(), "tea");
  } finally { await app.close(); }
});

test("real RequestPanel: a contact ask refused after the contacts are opened again says nothing over the new draft", async () => {
  let refuse;
  const app = await harness({ ask: () => new Promise((_, reject) => { refuse = reject; }) });
  try {
    await app.click("Ask a contact"); await app.click("Ask Alice");
    await app.click("Back");
    await app.click("7"); await app.fill("Message", "tea");
    await app.click("Ask a contact");
    await app.settle(() => refuse(new Error("Courier unreachable")));
    assert.equal(app.host.querySelector('[role="alert"]'), null, "the earlier ask's refusal is not shown");
    assert.match(app.host.textContent, /Asking for ₿ 7/);
    await app.click("Ask Alice");
    assert.equal(app.asks.length, 2, "the contact can be asked again");
  } finally { await app.close(); }
});

test("real RequestPanel: a pending contact ask keeps the message it was sent with", async () => {
  let answer;
  const app = await harness({ ask: () => new Promise(resolve => { answer = resolve; }) });
  try {
    await app.fill("Message", "lunch");
    await app.click("Ask a contact"); await app.click("Ask Alice");
    await app.click("Back");
    await app.fill("Message", "tea");
    await app.click("Ask a contact");
    const status = () => app.host.querySelector('[role="status"]').textContent;
    assert.match(status(), /Asking Alice…/);
    assert.match(status(), /lunch/, "the message sent is the one shown");
    assert.doesNotMatch(status(), /tea/);
    await app.settle(() => answer());
    assert.match(status(), /Asking for any amount/);
    assert.match(status(), /tea/, "the new draft shows once the earlier ask is done");
  } finally { await app.close(); }
});

test("real RequestPanel: a contact asked from the list still leaves for Activity", async () => {
  const app = await harness();
  try {
    await app.click("Ask a contact"); await app.click("Ask Alice");
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
    assert.deepEqual(app.left, [true]);
  } finally { await app.close(); }
});

const faucetProp = ({ offers = {}, welcomed = null, claims = null, direct = false } = {}) => {
  const opened = [];
  return {
    opened,
    faucet: {
      address: "faucet-address", welcomed, claims, direct, onOpen: () => opened.push(true),
      offers: { providers: ["github"], welcome: false, amounts: { welcome: null, claim: 230, first: 800 }, checked: true, ...offers },
    },
  };
};

test("real RequestPanel: Faucet names no amount, ignores the pad, and is not a contact", async () => {
  const { faucet, opened } = faucetProp();
  const app = await harness({ faucet, shown: null });
  try {
    assert.deepEqual(app.faucetButtons().map(button => button.textContent), ["Faucet"]);
    await app.fill("Message", "ignored"); await app.click("5");
    await app.click("Faucet");
    assert.equal(opened.length, 1, "it opens the faucet as asking the Faucet did");
    assert.equal(app.requests.length, 0); assert.equal(app.asks.length, 0);
    assert.ok(app.button("Show QR"), "the pad stays, with what was typed");
    assert.equal(app.message(), "ignored");
    await app.click("Ask a contact");
    assert.ok(app.button("Ask Alice"));
    assert.deepEqual(app.faucetButtons(), [], "the Faucet is not among the contacts");
  } finally { await app.close(); }
});

test("real RequestPanel: Faucet follows what the faucet offers, and is absent with nothing left or no faucet", async () => {
  const cases = [
    // A welcome comes first, then today's claim.
    [{ offers: { providers: [], welcome: true, amounts: { welcome: 5, claim: null } } }, ["Faucet"]],
    [{ claims: { claimable: true, first: false, enrolled: true, signable: [] } }, ["Faucet"]],
    // Still being asked what it pays: the button stays.
    [{ offers: { providers: [], amounts: { welcome: null, claim: null }, checked: false } }, ["Faucet"]],
    // Nothing left: claimed today, a wallet already welcomed, or nothing offered.
    [{ claims: { claimable: false, enrolled: true, signable: [] } }, []],
    [{ offers: { providers: [], welcome: true, amounts: { welcome: 5, claim: null } }, welcomed: "2026-01-01T00:00:00Z" }, []],
    [{ offers: { providers: [] } }, []],
    // A faucet on its own origin takes another account's sign-in for this
    // wallet's address, so its button outlasts this wallet's own claims.
    [{ claims: { claimable: false, enrolled: true, signable: [] }, direct: true }, ["Faucet"]],
    [{ offers: { providers: [] }, direct: true }, []],
  ];
  for (const [settings, labels] of cases) {
    const app = await harness({ faucet: faucetProp(settings).faucet });
    try { assert.deepEqual(app.faucetButtons().map(button => button.textContent), labels, JSON.stringify(settings)); }
    finally { await app.close(); }
  }
  const none = await harness({ faucet: null });
  try { assert.deepEqual(none.faucetButtons(), []); }
  finally { await none.close(); }
});

test("real RequestPanel: reopening an in-flight QR edit preserves its terms and does not queue the old request", async () => {
  const gate = deferred();
  const app = await harness({ create: async (amount, memo) => { await gate.promise; return { request: "new", amount, memo }; } });
  try {
    await app.click("Delete"); await app.click("7"); await app.click("Show QR");
    assert.equal(app.button("Copy").disabled, true);
    await app.click(app.card());
    assert.match(app.host.textContent, /₿ 7/);
    assert.equal(app.host.querySelector("textarea").value, "");
    await app.click("Show QR");
    assert.equal(app.requests.length, 1, "unchanged pending terms must not create another request");
    await app.settle(() => gate.resolve());
    assert.equal(app.button("Copy").disabled, false);
  } finally { gate.resolve(); await app.close(); }
});

test("real RequestPanel: a tab that starts to leave offers nothing of the request it last showed", async () => {
  const app = await harness({ initialView: "qr" });
  try {
    assert.equal(app.button("Copy").disabled, false);
    await app.leave();
    assert.equal(app.button("Copy").disabled, true);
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
      await app.click(app.card()); await app.click("Delete"); await app.click("9"); await app.click("Show QR");
      await app.settle(() => first.resolve());
      assert.equal(app.requests.length, 2, `older ${outcome} must allow the newer save to start`);
      assert.ok(app.card(), `older ${outcome} must not return to the pad`);
      assert.equal(app.button("Copy").disabled, true, `older ${outcome} must retain the latest placeholder`);
      assert.match(app.card().getAttribute("aria-label"), /₿ 9/, outcome);
      await app.settle(() => second.resolve());
      assert.equal(app.button("Copy").disabled, false, outcome);
      assert.match(app.card().getAttribute("aria-label"), /₿ 9/, outcome);
    } finally { first.resolve(); second.resolve(); await app.close(); }
  }
});

test("real RequestPanel: the closing modal retains its contact title and populated form", async () => {
  const app = await harness();
  try {
    await app.click("Ask a contact");
    await app.click("Edit Alice");
    assert.equal(app.host.querySelector('[data-modal-open="true"] h2').textContent, "Contact");
    assert.equal(app.host.querySelector('input[aria-label="Name"]').value, "Alice");
    await app.click(app.host.querySelector('[data-modal-open="true"] [aria-label="Close modal"]'));
    const closing = [...app.host.querySelectorAll('[data-modal-open="false"]')].find((modal) => modal.querySelector("h2").textContent === "Contact");
    assert.ok(closing, "the contact modal keeps its title while closing");
    assert.equal(closing.querySelector('input[aria-label="Name"]').value, "Alice");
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
    assert.equal(app.host.querySelector("textarea").value, "");
    assert.equal(app.card(), undefined, "an old QR must not replace the failed draft silently");
    blocked = false;
    await app.click("Show QR");
    assert.equal(app.button("Copy").disabled, false);
    assert.match(app.card().getAttribute("aria-label"), /₿ 7/);
  } finally { await app.close(); }
});

for (const destination of ["Ask a contact", "Request settings"]) {
  test(`real RequestPanel: a delayed QR save failure preserves navigation to ${destination}`, async () => {
    let failSave;
    const save = new Promise((resolve, reject) => { failSave = reject; });
    const app = await harness({ create: async () => save });
    try {
      await app.click("Delete"); await app.click("7"); await app.click("Show QR");
      if (destination === "Ask a contact") await app.click("Back");
      await app.click(destination);
      await app.settle(() => failSave(new DOMException("Storage full", "QuotaExceededError")));
      assert.equal(app.button("Show QR"), undefined, "a late failure must not force the pad back on screen");
      assert.match(app.host.querySelector('[role="alert"]').textContent, /Storage full/);
      if (destination === "Ask a contact") assert.ok(app.button("Ask Alice"));
      else assert.equal(app.host.querySelector('input[aria-label="Request"]').value, "Settings");
    } finally { await app.close(); }
  });
}
