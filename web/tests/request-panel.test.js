import { typeAmount } from "./native-amount.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { shellActions } from "./shell-actions.js";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import { createScreenHistory } from "../client/src/screen-history.js";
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

async function harness({ preferredMode = "qr", shown = { request: "original", amount: 5, memo: "existing message" }, price = 0, create, ask, contact = null, introductions = [] } = {}) {
  const copied = [];
  const stored = new Map([["glass_request_mode", JSON.stringify(preferredMode)]]);
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const metadata = createWalletMetadata({ storage, scope: ["test"] });
  metadata.activate("test-wallet");
  const alice = { id: 1, name: "Alice", card: "alice-card", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
  const book = { contacts: [alice], introductions, requested: [], sent: [], received: [], addresses: {} };
  const asked = [];
  const retired = [];
  const closeRef = { current: null };
  const wallet = {
    subscribeEvents: () => () => {},
    handOutRequest: async (request, start) => { start(); },
    metadata,
    pendingGifts: () => [], hasStoredWallet: () => false, hasTakenWallet: () => false, isGiftSecret: () => false,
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
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(value) { copied.push(value); }, status: "" }) };
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, value, onValueChange }) =>
        React.createElement("div", { "aria-label": label }, options.map(option =>
          React.createElement("button", { key: option.value, "aria-pressed": value === option.value, onClick: () => onValueChange(option.value) }, option.label))) };
      if (name === "./motion.jsx") return { Fade: element("div"), Swap: element("span"), Collapse: wrapper, Pane: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), EmptyState: wrapper, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, TEXT_ACTION: "", Balance: ({ balance, text }) => React.createElement("span", null, text ?? `₿ ${balance}`) };
      if (name === "./faucet.jsx") return { useFaucetOffers: () => ({}), useFaucetStalled: () => false };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./theme.js") return { readTheme: () => "system", saveTheme: () => {}, watchSystemTheme: () => () => {} };
      if (name.includes("request-history")) return require("../client/src/request-history.js");
      if (name.includes("contact-book")) return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name.includes("wallet-metadata")) return require("../client/src/wallet-metadata.js");
      // Request's steps are kept in no browser history here.
      if (name === "./screen-history.js") return { useBackSteps: createScreenHistory(null).useBackSteps };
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
      header, foot, onFoot() {}, actions: {}, contact: contact && (contact === true ? alice : contact), closeRef,
      onAsk: async (...args) => { asked.push(args); await ask?.(...args); },
      onRetire: async (request) => { retired.push(request); },
      onCreate: async (...args) => {
        requests.push(args);
        return create ? create(...args) : { request: `new-${requests.length}`, amount: args[0], memo: args[1] };
      },
      onShow: request => setEntry(request ? { request, amount: requests.at(-1)?.[0], memo: requests.at(-1)?.[1] } : null),
    });
  }
  await act(async () => { root.render(React.createElement(App)); await tick(); });
  return {
    host, stored, requests, copied, asked, retired,
    output(label) { return host.querySelector(`output[aria-label="${label}"]`)?.textContent; },
    pad() { return host.querySelector('[aria-label="Number pad"]'); },
    book() { return host.querySelector('input[aria-label="Find a contact"]'); },
    // The frame's ×: one step back, or none left (it closes Request).
    async back() {
      const step = closeRef.current;
      if (!step) return false;
      await act(async () => { step(); await tick(); });
      return true;
    },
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
    assert.ok(app.button("Choose a contact to ask"));
    assert.equal(app.button("Request settings"), undefined);
    assert.equal(app.button("Settings"), undefined);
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

test("real RequestPanel: Show QR keeps the tappable amount inside the card, with no currency toggle", async () => {
  const app = await harness({ shown: null, price: 1_000_000 });
  try {
    assert.equal(app.output("Amount"), "any amount");
    assert.ok(app.card().contains(app.button("Add amount")));
    await app.click("Add amount");
    assert.ok(!app.button("$") && !app.button("₿"), "the sentence has no ₿/$ toggle");
    await app.amountKey("7");
    await app.click("Done");
    assert.equal(app.card().querySelector('output[aria-label="Amount"]').value, "7");
    assert.equal(app.requests[0][0], 7);
    assert.ok(!app.button("$") && !app.button("₿"), "nor on the code");
    assert.match(app.card().querySelector(".wallet-amount-sub").textContent, /\$/, "the other currency shows under the amount");
  } finally { await app.close(); }
});

test("real RequestPanel: the other currency sits under the amount's blank, not the contact's", async () => {
  const app = await harness({ shown: null, price: 1_000_000 });
  try {
    await app.click("Add amount");
    await app.amountKey("7");
    await app.click("Done");
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    const sub = app.card().querySelector(".wallet-amount-sub");
    assert.ok(sub.parentElement.contains(app.button("Edit amount")), "in the amount blank's own column");
    assert.ok(!sub.parentElement.contains(app.button("Choose another contact")), "never under the contact's blank");
  } finally { await app.close(); }
});

test("real RequestPanel: the sentence starts blank, any amount from anyone, over the code", async () => {
  const app = await harness({ shown: null });
  try {
    assert.equal(app.output("Amount"), "any amount");
    assert.equal(app.output("From"), "anyone");
    assert.match(app.card().getAttribute("aria-label"), /^Requested amount, any amount$/);
    assert.ok(app.button("Copy link"));
    assert.ok(!app.pad(), "no pad until the amount is tapped");
    assert.ok(!app.book(), "no address book until the contact is tapped");
    assert.ok(!app.button("Clear contact"), "nothing to clear");
    assert.ok(!app.button("Ask a contact"), "the contact's blank asks a contact");
    assert.ok(!/Ask Alice/.test(app.host.textContent));
  } finally { await app.close(); }
});

test("real RequestPanel: the amount's blank opens the pad and the contact's the address book, each hiding Copy link", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    assert.ok(app.pad());
    assert.ok(app.button("Done"));
    assert.ok(!app.button("Copy link"));
    assert.ok(!app.book());
    await app.click("Choose a contact to ask");
    assert.ok(app.book());
    assert.ok(!app.pad());
    assert.ok(!app.button("Copy link"));
    assert.ok(!app.button("Done"));
    assert.ok(!app.button("Close contact picker"), "the frame's × closes it");
  } finally { await app.close(); }
});

test("real RequestPanel: the address book finds a contact, with no contact requests and no Add contact", async () => {
  const introductions = [{ mailbox: "mailbox-1", requests: [], timestamp: 0 }];
  const app = await harness({ shown: null, introductions });
  try {
    await app.click("Choose a contact to ask");
    assert.ok(app.button("Alice"));
    assert.ok(!app.button("Add contact"));
    assert.ok(!/Contact request from/.test(app.host.textContent));
    await app.fill("Find a contact", "unknown");
    assert.match(app.host.textContent, /No contact by that name/);
    assert.ok(!app.button("Alice"));
    assert.ok(!app.button("Add contact"));
    await app.fill("Find a contact", "LiC");
    const search = app.book();
    assert.equal(search.getAttribute("enterkeyhint"), "done");
    await act(async () => {
      search.focus();
      search.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, isComposing: true }));
      assert.equal(document.activeElement, search, "Enter used to compose text keeps focus");
      search.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });
    assert.notEqual(document.activeElement, search);
    assert.equal(search.value, "LiC", "Done keeps the search query");
    assert.ok(app.button("Alice"));
  } finally { await app.close(); }
});

test("real RequestPanel: choosing a contact keeps the amount and shows Ask <name> under the code, beside Copy link", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    await app.amountKey("7");
    await app.click("Done");
    assert.equal(app.requests.length, 1);
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    assert.equal(app.output("From"), "Alice");
    assert.equal(app.output("Amount"), "7");
    assert.ok(app.button("Ask Alice"));
    assert.ok(!app.pad(), "choosing a contact does not open the pad");
    assert.ok(app.button("Copy link"), "the code stays for a chosen contact");
    const panel = app.host.querySelector("[data-request-card] .wallet-qr-panel");
    assert.ok(panel, "the code's panel");
    const row = panel.lastElementChild;
    assert.ok(row.contains(app.button("Copy link")) && row.contains(app.button("Ask Alice")), "Ask sits under the code, in Copy link's row");
    assert.match(app.card().getAttribute("aria-label"), /₿ 7, from Alice$/);
    await app.click("Copy link");
    assert.match(app.copied[0], /new-1/, "the code is the request for the amount entered");
    await app.click("Ask Alice");
    assert.equal(app.asked.length, 1);
    assert.equal(app.asked[0][0].name, "Alice");
    assert.deepEqual(app.asked[0].slice(1), [7, ""]);
    assert.equal(app.requests.length, 1, "asking a contact makes no other code");
    assert.deepEqual(app.retired, [], "a code handed out by Copy link stays in Activity");
  } finally { await app.close(); }
});

// Ask <name> sends a request of its own: the code's request made for the
// same amount, never handed out, leaves Activity, so one ask is one row.
test("real RequestPanel: asking a contact drops the code's own request unless it was handed out", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    await app.amountKey("1");
    await app.click("Done");
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    await app.click("Ask Alice");
    assert.deepEqual(app.asked[0].slice(1), [1, ""]);
    assert.deepEqual(app.retired, ["new-1"]);
  } finally { await app.close(); }

  // A request opened from Activity was made before: it stays.
  const saved = await harness();
  try {
    await saved.click("Choose a contact to ask");
    await saved.click("Alice");
    await saved.click("Ask Alice");
    assert.equal(saved.asked.length, 1);
    assert.deepEqual(saved.retired, []);
  } finally { await saved.close(); }
});

test("real RequestPanel: asking a contact that has not confirmed yet says so by name", async () => {
  // The wallet's refusal names the contact by number; the panel does not show it.
  const refusal = Object.assign(new Error("contact 1 has not confirmed the acceptance yet; wait for it"), { contactUnconfirmed: true });
  const app = await harness({ ask: async () => { throw refusal; } });
  try {
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    await app.click("Ask Alice");
    const alert = app.host.querySelector('[role="alert"]').textContent;
    assert.equal(alert, "Alice's wallet has not confirmed yet. Ask again once they have opened it. Nothing was sent.");
    assert.ok(app.button("Ask Alice"), "nothing was asked: Ask stays");
    assert.deepEqual(app.retired, [], "the code's request is kept");
  } finally { await app.close(); }

  // Any other failure still shows its reason.
  const down = await harness({ ask: async () => { throw new Error("the courier is down"); } });
  try {
    await down.click("Choose a contact to ask");
    await down.click("Alice");
    await down.click("Ask Alice");
    assert.match(down.host.querySelector('[role="alert"]').textContent, /The courier is down/);
  } finally { await down.close(); }
});

test("real RequestPanel: an amount typed and left for the address book is the one asked of the contact", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    await app.amountKey("9");
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    assert.equal(app.output("Amount"), "9");
    assert.ok(!app.pad());
    assert.deepEqual(app.requests.map(r => r[0]), [9], "choosing the contact makes the code for it, as Done does");
    assert.ok(app.button("Copy link") && app.button("Ask Alice"));
    await app.click("Edit amount");
    assert.ok(app.pad(), "the amount's blank opens the pad");
    await app.amountKey("1");
    await app.click("Done");
    assert.equal(app.output("Amount"), "91");
    assert.deepEqual(app.requests.map(r => r[0]), [9, 91], "Done makes the code for the new amount");
    await app.click("Ask Alice");
    assert.deepEqual(app.asked[0].slice(1), [91, ""], "Ask asks the code's amount");
  } finally { await app.close(); }
});

test("real RequestPanel: a contact can be asked for any amount", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    assert.equal(app.output("Amount"), "any amount");
    assert.ok(app.button("Copy link"), "the any-amount code stays");
    await app.click("Ask Alice");
    assert.deepEqual(app.asked[0].slice(1), [0, ""]);
  } finally { await app.close(); }
});

test("real RequestPanel: clearing the contact keeps the code, for the amount entered, without Ask", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    await app.click("Add amount");
    await app.amountKey("4");
    await app.click("Done");
    assert.ok(app.button("Ask Alice"));
    assert.ok(app.button("Copy link"));
    const clear = app.button("Clear contact");
    assert.ok(!clear.closest("[data-esc-close]"), "Escape steps back; it does not clear the contact");
    assert.match(clear.className, /border-0/, "a flat ×");
    await app.click("Clear contact");
    assert.equal(app.output("From"), "anyone");
    assert.ok(!app.button("Ask Alice"));
    assert.ok(!app.button("Clear contact"));
    assert.ok(app.button("Copy link"));
    assert.equal(app.output("Amount"), "4");
    assert.equal(app.requests.length, 1);
    assert.equal(app.requests[0][0], 4, "the code asks the amount the contact was to be asked");
    await app.click("Copy link");
    assert.match(app.copied[0], /new-1/);
  } finally { await app.close(); }
});

test("real RequestPanel: opened for a contact, the sentence names them and the pad is open", async () => {
  const app = await harness({ contact: true });
  try {
    assert.equal(app.output("From"), "Alice");
    assert.equal(app.output("Amount"), "any amount");
    assert.ok(app.pad());
    assert.ok(!app.button("Copy link"));
    assert.ok(!app.button("Ask Alice"), "Done first");
    await app.amountKey("6");
    await app.click("Done");
    assert.ok(!app.pad());
    assert.ok(app.button("Ask Alice"));
    assert.ok(app.button("Copy link"), "the code shows with Ask");
    assert.equal(app.output("Amount"), "6");
    assert.deepEqual(app.requests.map(r => r[0]), [6], "Done makes the code for the amount, contact or not");
    await app.click("Ask Alice");
    assert.deepEqual(app.asked[0].slice(1), [6, ""]);
  } finally { await app.close(); }
});

test("real RequestPanel: the frame's × steps back to the card, then closes Request", async () => {
  const app = await harness({ shown: null });
  try {
    await app.click("Add amount");
    await app.amountKey("3");
    assert.ok(await app.back(), "the × closes the pad");
    assert.ok(!app.pad());
    assert.ok(app.button("Copy link"));
    assert.equal(app.output("Amount"), "any amount", "the code keeps what it asks");
    assert.equal(app.requests.length, 0);
    await app.click("Choose a contact to ask");
    assert.ok(await app.back(), "the × closes the address book");
    assert.ok(!app.book());
    assert.ok(app.button("Copy link"));
    await app.click("Add amount");
    await app.amountKey("3");
    await app.click("Choose a contact to ask");
    assert.ok(await app.back());
    assert.ok(app.pad(), "back to the pad that holds an amount the code does not ask yet");
    assert.equal(app.output("Amount"), "3");
    assert.ok(await app.back());
    assert.equal(await app.back(), false, "from the card, the × closes Request");
  } finally { await app.close(); }
  const asked = await harness({ contact: true });
  try {
    assert.ok(await asked.back(), "the × closes the pad");
    assert.ok(asked.button("Ask Alice"));
    await asked.click("Choose another contact");
    assert.ok(asked.book());
    assert.ok(await asked.back());
    assert.ok(asked.button("Ask Alice"), "the contact stays chosen");
    assert.equal(await asked.back(), false);
  } finally { await asked.close(); }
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

test("real RequestPanel: a saved request opens on its code, and a normal visit on the any-amount code despite a legacy contacts preference", async () => {
  const app = await harness({ preferredMode: "contacts" });
  try {
    assert.ok(app.card());
    assert.ok(app.button("Copy link"));
    assert.equal(app.output("Amount"), "5");
    assert.equal(app.stored.get("glass_request_mode"), '"contacts"');
  } finally { await app.close(); }
  const nextVisit = await harness({ preferredMode: "contacts", shown: null });
  try { assert.ok(nextVisit.button("Add amount")); assert.equal(nextVisit.output("Amount"), "any amount"); }
  finally { await nextVisit.close(); }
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

test("real RequestPanel: a delayed QR save failure keeps the chosen contact and returns to the pad", async () => {
  let failSave;
  let save = new Promise((resolve, reject) => { failSave = reject; });
  const app = await harness({ create: async () => save });
  try {
    await app.click("Edit amount");
    await app.amountKey("Delete"); await app.amountKey("7"); await app.click("Done");
    await app.click("Choose a contact to ask");
    await app.click("Alice");
    assert.equal(app.requests.length, 1, "the amount's code is already being made");
    await app.settle(() => failSave(new DOMException("Storage full", "QuotaExceededError")));
    assert.ok(app.button("Done"), "the code shown must not be an old one: the pad comes back to retry");
    assert.match(app.host.querySelector('[role="alert"]').textContent, /Storage full/);
    assert.equal(app.output("From"), "Alice", "the contact stays chosen");
    save = Promise.resolve({ request: "saved-retry", amount: 7, memo: "" });
    await app.click("Done");
    assert.ok(app.button("Ask Alice") && app.button("Copy link"));
  } finally { await app.close(); }
});

test("real RequestPanel: Get coins is not on the code or in the foot", async () => {
  const app = await harness();
  try { assert.ok(!app.button("Get coins")); } finally { await app.close(); }
});

test("real RequestPanel: the address book does not list the Faucet", async () => {
  const app = await harness();
  try {
    await app.click("Choose a contact to ask");
    assert.ok(!app.button("Faucet"), "the faucet is not a contact");
  } finally { await app.close(); }
});
