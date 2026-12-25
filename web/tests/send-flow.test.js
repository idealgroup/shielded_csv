import { typeAmount } from "./native-amount.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { webcrypto } from "node:crypto";
import { createRequire } from "node:module";
import { shellActions } from "./shell-actions.js";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { makeView, walletChanged } from "../client/src/wallet-view.js";
import { createScreenHistory } from "../client/src/screen-history.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
// Exercise Send's actual state machine, replacing camera/QR/token views
// whose device and network behavior is outside these transition tests.
const source = readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8");
const code = transformSync(`${source}\nif (!testCamera) Scanner = TestScanner; GiftQr = TestGiftQr; UnlockWithdrawals = TestUnlock; export { SendFlow, recentPayees };`, {
  loader: "jsx", format: "cjs", jsxFactory: "h",
}).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const motionTags = new Map();
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, element(tag));
  return motionTags.get(tag);
} });
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};
const invoice = address => ({ address, mailbox: `mailbox-of-${address}`, courier: "https://courier.test" });
const bridge = { owner: "wallet-a", min_value: 1, max_value: 100 };

// The Lightning payout service's terms, as `wallet.lightning.terms` gives them.
const payoutTerms = { network: "signet", min_sats: 1, max_sats: 100, fee_limit_sats: 10, retry_secs: 600, courier: "https://courier.test" };
const lightningInvoice = value => ({ invoice: value.toLowerCase(), expires_at: Math.floor(Date.now() / 1000) + 3_600 });
const { lightningDescription } = require("../client/src/lightning.js");

const alice = { id: 1, name: "Alice", card: "alice", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
const defaultBook = { contacts: [alice], introductions: [] };
// A book of contacts named for their cards, as `contact("shop")` is Shop.
const bookOf = (...cards) => ({ introductions: [], contacts: cards.map((card, i) => ({ ...alice, id: 10 + i, name: card[0].toUpperCase() + card.slice(1), card })) });
// No mailbox is given a name here.
const nameAtMailbox = () => undefined;

// Stands in for the wallet's decisions for a payment (`recipient`): whom it
// goes to, the contact whose card names its mailbox, else the one contact
// that sent a request to that mailbox, whom it can tell, that contact
// once it has accepted and this wallet's acceptance is confirmed
// (`unconfirmed` stands for one that is not), and whether a card can go,
// to no accepted contact.
const decide = (book, requested, parse) => async text => {
  const mailboxOf = async value => (await Promise.resolve(parse(value)).catch(() => null))?.mailbox;
  const mailbox = await mailboxOf(text);
  let payee = null;
  for (const c of book.contacts) if (!payee && await mailboxOf(c.card) === mailbox) payee = c;
  if (!payee) {
    const askers = new Set();
    for (const r of requested) if (r.from != null && await mailboxOf(r.request) === mailbox) askers.add(r.from);
    if (askers.size === 1) payee = book.contacts.find(c => askers.has(c.id)) ?? null;
  }
  const named = payee && { contact: payee.id, name: payee.name };
  // Decided under the view of the wallet the tests send from.
  return { payee: named, attribution: payee && !payee.pending && !payee.unconfirmed ? named : null, attachable: !(payee && !payee.pending), view: SEND_VIEW };
};

// The wallet these tests send from, as its view token names it.
const SEND_VIEW = makeView("wallet-a", "copy-1", 1);

const PAYEE_ACTION = /^(?:Change|Remove) the payment to (.*)$/;
const PAY = /^Pay (.*)$/;
const tipSlide = "Slide to fund tip";
const recentGroup = '[aria-label="Onboard and recent recipients"]';

// `passWarnings`: a withdrawal destination typed, pasted, scanned or opened
// with goes on past the page before its review, as Continue there does,
// for the tests about what follows; the tests of that page turn it off.
// `browser`: Send's steps are kept in a browser's history of their own
// (screen-history.js), whose back does what Escape does in the app: the
// frame's × (`closeRef`) where Send has one, else Send's innermost × that
// Escape presses. Without it they are kept nowhere, as without a History API.
async function harness({ browser = false, passWarnings = true, props = {}, book = defaultBook, requested = [], shareCard = false, readShareCard = async () => shareCard, faucet = null, start = {}, compact = false, draft = { current: null }, isGiftSecret = () => false, clipboard = async () => { throw new Error("Clipboard unavailable"); }, withdrawals = {}, lightning = {}, names = null, onSend = () => ({ accepted: true }), parseRequest = async value => {
  if (value === "alice" || value === "original") return invoice(value);
  throw new Error("Not a payment request");
}, recipient = decide(book, requested, parseRequest), onGift = async () => "https://wallet.test/#gift=test", getUserMedia, walletBusy } = {}) {
  const stored = new Map();
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const sent = [], gifts = [], shares = [], navigationTimers = new Map(), quoteTimers = new Map();
  let shortcutWidth = 330;
  // Whether the review asks the header to give way to it (`useYieldingTop`).
  let yielding = false;
  // What a refused key shook (`useAmount`'s `shake`), in order.
  const shaken = [];
  const shortcutObservers = new Map();
  let scanner, done = 0;
  // Each render's onUnlocked, so a check can answer after Back.
  const checks = [];
  // The browser's window, its history and Send's steps in it.
  const browserWindow = browser ? new JSDOM("<body></body>", { url: "https://wallet.test/" }).window : null;
  let host;
  const escape = () => {
    if (props.closeRef) return props.closeRef.current?.();
    [...host.querySelectorAll("button[data-esc-close]:not(:disabled)")].filter((button) => !button.closest("[inert]")).at(-1)?.click();
  };
  const screens = createScreenHistory(browserWindow, { back: escape });
  const wallet = {
    courier: () => ({ current: null, known: [] }), subscribeEvents: () => () => {},
    metadata: { owns: () => false }, hasStoredWallet: () => true, hasTakenWallet: () => true, settleUnusedHint: async () => false, unlockStored: async () => true,
    pendingGifts: () => [], isGiftSecret,
    parseRequest,
    withdrawals: { available: false, isAddress: async () => false, addressType: async () => undefined, addressUsed: async () => false, status: async () => bridge, used: async () => false, ...withdrawals },
    lightning: {
      available: false, quote: async () => 0, terms: async () => payoutTerms, invoice: async value => lightningInvoice(value),
      address: async () => assert.fail("no Lightning address is resolved"), pay: async () => assert.fail("Send does not pay itself"), ...lightning,
    },
    // Bound calls (`as`) are the same calls here: Send has one wallet. The
    // views they were bound to are kept (`views`).
    ...(names ? { names: { available: true, ...names, as(view) { (names.views ??= []).push(view); return this; } } } : {}),
    // Whether a call has waited a while for the lock another tab holds.
    ...(walletBusy ? { walletBusy } : {}),
  };
  // The bridge's status comes with the view of the wallet that read it, as
  // client-wallet.js gives it, unless a test says otherwise.
  const status = wallet.withdrawals.status;
  wallet.withdrawals.status = async (...args) => ({ view: SEND_VIEW, owner: SEND_VIEW.identity, ...(await status(...args)) });
  // The payout service's terms come with the view likewise.
  const terms = wallet.lightning.terms;
  wallet.lightning.terms = async (...args) => ({ view: SEND_VIEW, ...(await terms(...args)) });
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { userAgent: "Test", clipboard: { readText: clipboard }, mediaDevices: { getUserMedia } }, localStorage: storage, AbortController, URL, URLSearchParams,
    testCamera: !!getUserMedia,
    matchMedia: () => ({ matches: false }),
    addEventListener() {}, removeEventListener() {},
    setTimeout(fn, delay, ...args) {
      if (delay === 450) { const timer = {}; navigationTimers.set(timer, () => fn(...args)); return timer; }
      // The wait for a typed Lightning amount to settle, run when a test says.
      if (delay === 350) { const timer = {}; quoteTimers.set(timer, () => fn(...args)); return timer; }
      return setTimeout(fn, delay, ...args);
    },
    clearTimeout(timer) { if (!navigationTimers.delete(timer) && !quoteTimers.delete(timer)) clearTimeout(timer); },
    setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    ResizeObserver: class {
      constructor(callback) { this.callback = callback; }
      observe(target) {
        if (!target.matches(recentGroup)) return;
        const report = () => this.callback([{ target, contentRect: { width: shortcutWidth } }]);
        shortcutObservers.set(this, report);
        report();
      }
      disconnect() { shortcutObservers.delete(this); }
    },
    TestScanner: props => { scanner = props; return React.createElement("section", { "data-scanning": true }, props.close, "Scanning"); },
    TestGiftQr: ({ link, amount, onClose }) => React.createElement("section", null, link && `Gift QR for ${amount}`, React.createElement("button", { onClick: onClose }, "Close gift")),
    TestUnlock: ({ onUnlocked }) => { checks.push(onUnlocked); return React.createElement("section", null, "Unlock form", React.createElement("button", { onClick: onUnlocked }, "Post checked")); },
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), (element) => { shaken.push(element); }] };
      if (name.includes("client-wallet")) return wallet;
      if (name === "./contact-book.js") return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name === "./given-gifts.js") return { createGivenGiftStore: () => ({ list: () => [] }) };
      if (name === "./captcha.js") return { GATED: true };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled, type, ...props }) => React.createElement("button", { type: type ?? "button", onClick, disabled, "aria-label": props["aria-label"], "aria-current": props["aria-current"], "aria-pressed": props["aria-pressed"] }, children) };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef }) => React.createElement("input", { "aria-label": label, value, ref: inputRef, onChange: event => onChange(event.target.value) }) };
      // Radios named by their options, so no button shares their names;
      // Activity's tabs (Send to multiple recipients' kinds) the same way.
      if (name === "./activity-tabs.jsx") return { ActivityTabs: ({ label, options, value, onChange }) =>
        React.createElement("div", { role: "radiogroup", "aria-label": label }, options.map(option =>
          React.createElement("input", { key: option.value, type: "radio", "aria-label": option.label, checked: value === option.value, onChange: () => onChange(option.value) }))) };
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, value, onValueChange }) =>
        React.createElement("div", { role: "radiogroup", "aria-label": label }, options.map(option =>
          React.createElement("input", { key: option.value, type: "radio", "aria-label": option.label, checked: value === option.value, onChange: () => onValueChange(option.value) }))) };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel, disabled }) => {
        // As the real control does, keep the last handler it was rendered
        // with: `release` is a drag let go, which the motion library still
        // reports to a control that has been unmounted.
        const latest = React.useRef(onConfirm);
        latest.current = onConfirm;
        return React.createElement("button", { ref: node => { if (node) node.release = () => latest.current(); }, onClick: onConfirm, disabled, "data-confirmed-label": confirmedLabel }, label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), EmptyState: wrapper, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, useYieldingTop: (_pane, active) => { yielding = active; },
        // The header's figure, as its label names it (or the text in its
        // place, over its value in ₿), and the line under it.
        Balance: ({ ref, balance, label = "Balance in ₿", text, usd, sub }) => React.createElement("p", { ref }, `${text ? `${label}: ${text} (${usd})` : `${label}: ${balance}`}${sub ? ` · ${sub}` : ""}`) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./tip-batch.js") return require("../client/src/tip-batch.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./theme.js") return { readTheme: () => "system", saveTheme: () => {}, watchSystemTheme: () => () => {} };
      if (name === "./screen-history.js") return { useBackSteps: screens.useBackSteps };
      return {};
    },
  };
  vm.runInNewContext(code, context);
  host = document.createElement("main"); document.body.append(host);
  const header = document.createElement("header"), pane = document.createElement("div"), foot = document.createElement("footer");
  host.append(header, pane, foot);
  const root = createRoot(pane);
  let full;
  // Rendered again with `changed` over the props given (`setProps`).
  const sendProps = {
    start: { address: "", amount: 0, ...start }, draft, balance: 100, price: 0, header, foot, compact, onFoot() {}, onFull: value => { full = value; },
    book, nameAtMailbox, faucet, acceptCards: { on: true, toggle() {} }, actions: { shareCard: readShareCard, setShareCard: async on => { shares.push(on); }, recipient },
    onSend: (payment, onRejected) => { sent.push(payment); return onSend(payment, onRejected); }, onGift: (...args) => { gifts.push(args[0]); return onGift(...args); },
    onGiftLink() {}, onDone: () => { done++; }, ...props,
  };
  // Shown for the wallet the tests send from, as the App shows Send.
  let shownWallet = SEND_VIEW;
  const render = (changed = {}) => {
    const flow = React.createElement(context.module.exports.WalletViewContext.Provider, { value: shownWallet },
      React.createElement(context.module.exports.SendFlow, Object.assign(sendProps, changed)));
    root.render(getUserMedia ? React.createElement(React.StrictMode, null, flow) : flow);
  };
  await act(async () => {
    render();
    await tick();
  });
  const app = {
    host, sent, gifts, shares, shaken, wallet, draft, done: () => done, isFull: () => full, yielding: () => yielding,
    recentPayees: context.module.exports.recentPayees,
    async setProps(changed) { await act(async () => { render(changed); await tick(); }); },
    async setWalletView(view) {
      shownWallet = view;
      await this.settle(() => render());
    },
    async resizeShortcuts(width) {
      shortcutWidth = width;
      assert.ok(shortcutObservers.size, "the shortcut strip is observed");
      await this.settle(() => {
        for (const report of shortcutObservers.values()) report();
      });
    },
    async passWarning() { if (passWarnings && host.textContent.includes("You’re leaving the private pool") && this.button("Continue")) await this.click("Continue"); },
    async postChecked() { assert.ok(checks.length, "unlock step shown"); await this.settle(() => checks.at(-1)()); },
    checkAnswers() { assert.ok(checks.length, "unlock step shown"); checks.at(-1)(); },
    lastCheck() { assert.ok(checks.length, "unlock step shown"); return checks.at(-1); },
    buttons(label) { return [...host.querySelectorAll("button")].filter(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    // A kept payment's row opens its Edit ("Change the payment to …") and
    // Remove ("Remove the payment to …"): until it is opened, the row stands
    // for them, and clicking one opens the row first.
    // Choosing the first payee, a contact's row opens its Send ("Send to …"),
    // Request and Edit; choosing another, a tap ("Pay …") picks it at once.
    // "Pay …" stands for either.
    button(label) {
      const pay = typeof label === "string" && label.match(PAY);
      return this.buttons(label)[0]
        ?? (PAYEE_ACTION.test(label) ? this.buttons(`Payment to ${label.match(PAYEE_ACTION)[1]}`)[0] : undefined)
        ?? (pay ? this.buttons(`Send to ${pay[1]}`)[0] ?? this.buttons(pay[1]).find(button => button.hasAttribute("aria-expanded")) : undefined);
    },
    // Send opens on Send to: Scan is its field's icon, Gift is Onboard
    // someone new, and Enter payment request is on the scanner's foot.
    async choose(label) {
      if (label === "Contact") return;
      if (label === "Gift") return this.click("Onboard someone new");
      if (label === "Enter payment request") {
        if (!this.button(label)) await this.click("Scan");
        return this.click(label);
      }
      await this.click(label);
    },
    async pay(name) { await this.click(`Pay ${name}`); },
    // The page before a withdrawal's review, passed.
    async continueWithdrawal() { await this.click("Continue"); },
    // Types into Send to's field.
    async search(value) {
      const input = host.querySelector('input[aria-label="Contact, X @handle or address"]'); assert.ok(input, "Send to's field");
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    async enter() {
      const input = host.querySelector('input[aria-label="Contact, X @handle or address"]'); assert.ok(input, "Send to's field");
      await act(async () => { input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true })); await tick(); });
    },
    // The one recipient Send to reads in what was typed.
    typedRow() { return [...host.querySelectorAll("button")].find(button => /Lightning|Bitcoin|Payment request|Tip on X|Claim it into this wallet/.test(button.textContent) && !button.getAttribute("aria-label")); },
    amountKey(key) { return typeAmount(host, key); },
    // What the header Send is portaled into shows.
    headerText() { return host.querySelector(":scope > header").textContent; },
    // The review of a list: a payee's amount box, and a value typed into it.
    amountBox(name) { return host.querySelector(`input[aria-label="Amount for ${name}"]`); },
    async typeAmountFor(name, value) {
      const input = this.amountBox(name); assert.ok(input, `amount box for ${name}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, String(value));
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    async click(label) {
      if (typeof label === "string" && PAYEE_ACTION.test(label) && !this.buttons(label)[0]) await this.click(`Payment to ${label.match(PAYEE_ACTION)[1]}`);
      if (typeof label === "string" && PAY.test(label) && this.button(label)?.hasAttribute("aria-expanded")) await this.click(this.button(label));
      const button = typeof label === "string" ? this.button(label) : label;
      assert.ok(button, `button ${label}`);
      await act(async () => { button.click(); await tick(); });
    },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async scan(value) { assert.ok(scanner, "scanner mounted"); await act(async () => { scanner.onResult(value); await tick(); }); await this.passWarning(); },
    entered() { return [...[...host.querySelectorAll('[aria-label="Requests entered"] li')].map(row => row.textContent), host.querySelector("textarea")?.value]; },
    async fill(value) {
      const input = host.querySelector("input, textarea"); assert.ok(input, "typed request field available");
      const field = input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement : window.HTMLInputElement;
      // The request editor keeps finished entries as bubbles: filling it replaces them too.
      for (let chip; (chip = host.querySelector('button[aria-label^="Remove entry"]'));) await act(async () => { chip.click(); await tick(); });
      await act(async () => {
        Object.getOwnPropertyDescriptor(field.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // Send to multiple recipients, on its tab `kind`.
    async many(kind = "Contacts") {
      await this.click("Send to multiple recipients");
      if (kind !== "Contacts") await this.tab(kind);
    },
    async tab(kind) {
      const radio = host.querySelector(`[role="radiogroup"][aria-label="Recipient kind"] input[aria-label="${kind}"]`); assert.ok(radio, `tab ${kind}`);
      await act(async () => { radio.click(); await tick(); });
    },
    tabs() { return [...host.querySelectorAll('[role="radiogroup"][aria-label="Recipient kind"] input')].map(radio => radio.getAttribute("aria-label")); },
    manyField() { return host.querySelector('input[aria-label="Contacts to pay"], input[aria-label="Contact or X @handle"], input[aria-label="Addresses or payment requests"]'); },
    chips() { return [...host.querySelectorAll('[aria-label="Recipients chosen"] li')].map(row => row.textContent); },
    // Types into the page's box, as typed (a text input keeps no line break).
    async manyType(value) {
      const input = this.manyField(); assert.ok(input, "the page's box");
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    async manyPaste(text) {
      const input = this.manyField(); assert.ok(input, "the page's box");
      const event = new window.Event("paste", { bubbles: true, cancelable: true });
      event.clipboardData = { getData: () => text };
      await act(async () => { input.dispatchEvent(event); await tick(); });
    },
    async manyKey(key) {
      const input = this.manyField(); assert.ok(input, "the page's box");
      await act(async () => { input.dispatchEvent(new window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true })); await tick(); });
    },
    continueButton() { return [...host.querySelectorAll("button")].find(button => /^Continue with \d+$/.test(button.textContent)); },
    async manyContinue() { const button = this.continueButton(); assert.ok(button && !button.disabled, "Continue with N offered"); await this.click(button); },
    // Payees listed on the Addresses tab, then the review.
    async payMany(...values) { await this.many("Addresses"); await this.manyPaste(values.join("\n")); await this.manyContinue(); },
    // Contacts chosen on the Contacts tab, then the review.
    async payContacts(...names) { await this.many(); for (const name of names) await this.click(`Choose ${name}`); await this.manyContinue(); },
    async openEditor() { await this.choose("Enter payment request"); },
    async pasteFromClipboard() { await this.type(await clipboard()); },
    async type(value) { await this.openEditor(); await this.fill(value); await this.click("Done"); await this.passWarning(); },
    // Whether a typed amount's routing fee quote is still waited out.
    quoteWaiting() { return quoteTimers.size; },
    async settleQuote() { await this.settle(() => { for (const [timer, finish] of quoteTimers) { quoteTimers.delete(timer); finish(); } }); },
    async finishNavigation() { await this.settle(() => { for (const [timer, finish] of navigationTimers) { navigationTimers.delete(timer); finish(); } }); },
    // The browser's history: where it stands and how many steps Send shows
    // (`steps`), its own back and forward, each once the history and
    // Send agree again.
    history: () => ({ ...screens.status(), state: browserWindow.history.state, length: browserWindow.history.length }),
    async browserBack() { await this.travel(() => browserWindow.history.back()); },
    async browserForward() { await this.travel(() => browserWindow.history.forward()); },
    // The browser's own move, once it has landed and the screens agree,
    // waited for a few milliseconds at a time, each in React's act so what
    // the screens do meanwhile is rendered.
    // With no move, it waits for the history to follow the screens.
    async travel(move) {
      let landed = !move;
      if (move) browserWindow.addEventListener("popstate", () => { landed = true; }, { once: true });
      await act(async () => { move?.(); });
      for (let i = 0; i < 100; i++) {
        await act(async () => { await new Promise((resolve) => setTimeout(resolve, 2)); });
        const now = screens.status();
        if (landed && !now.moving && !now.stepping && now.depth === now.steps) break;
      }
    },
    async close() { await act(async () => { root.unmount(); await tick(); }); host.remove(); screens.dispose(); },
  };
  await app.passWarning();
  return app;
}

test("Send: pasted ordinary requests are reviewed in order with fixed and open amounts", async () => {
  const app = await harness({
    clipboard: async () => "  https://wallet.test/#pay=alice-fixed  \r\n\r\n web+scsv:bob\r\n cara ",
    parseRequest: async value => {
      if (value === "alice-fixed") return { ...invoice("alice"), amount: 7, memo: "Lunch" };
      return invoice(value);
    },
  });
  try {
    await app.pasteFromClipboard();
    assert.match(app.host.textContent, /Lunch/);
    assert.equal(app.host.querySelector('output[aria-label="Amount for Alice"]').textContent, "₿ 7", "a request's own amount has no box");
    assert.equal([...app.host.querySelectorAll('input[aria-label^="Amount for"]')].filter(input => input.value === "").length, 2);
    assert.ok(!app.host.querySelector('[aria-label="Number pad"]'), "no number pad on the review of a list");
    await app.typeAmountFor("cara…cara", "3");
    assert.ok(app.button("Slide to send 3 payments").disabled, "no slide until every payee has an amount");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    await app.typeAmountFor("bob…bob", "2");
    await app.click("Slide to send 3 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [
      ["alice-fixed", 7], ["bob", 2], ["cara", 3],
    ]);
  } finally { await app.close(); }
});

test("Send: receiver fields edit a batch independently and the slider confirms the displayed total", async () => {
  const app = await harness({
    clipboard: async () => "fixed\nalice\nbob",
    parseRequest: async text => ({ ...invoice(text), amount: text === "fixed" ? 7 : null }),
  });
  try {
    await app.pasteFromClipboard();
    // Each receiver without a fixed amount has a box of its own, typed
    // into with the system keyboard, in sats.
    const box = app.amountBox("Alice");
    assert.equal(box.getAttribute("inputmode"), "numeric");
    assert.doesNotMatch(box.closest("li").textContent, /\$/, "there is no fiat estimate without a price");
    assert.equal(app.host.querySelectorAll('input[aria-label^="Amount for"]').length, 2);
    await app.typeAmountFor("Alice", "21");
    await app.typeAmountFor("bob…bob", "16x");
    assert.equal(app.amountBox("bob…bob").value, "", "what is no amount is not taken");
    await app.typeAmountFor("bob…bob", "16");
    assert.match(app.host.textContent, /Total₿ 44/, "the total follows the boxes as typed");
    assert.equal(app.headerText(), "Amount to send in ₿: 44 · of ₿ 100 available", "the header shows the list's total");
    await app.typeAmountFor("bob…bob", "169");
    assert.match(app.host.textContent, /Total₿ 197/);
    assert.match(app.host.textContent, /Not enough balance/);
    assert.ok(app.button("Slide to send 3 payments").disabled, "no slide while the total exceeds the balance");
    await app.typeAmountFor("bob…bob", "16");
    await app.click("Slide to send 3 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, p => p.amount), [7, 21, 16]);
  } finally { await app.close(); }
});

test("Send: a contact's address under another mailbox is not named as the contact", async () => {
  const app = await harness({
    clipboard: async () => "forged\nbob",
    parseRequest: async value => value === "forged" ? { ...invoice("alice"), mailbox: "mailbox-of-stranger" } : invoice(value),
  });
  try {
    await app.pasteFromClipboard();
    assert.ok(!app.amountBox("Alice"), "the forged mailbox is not Alice's");
    assert.ok(app.amountBox("alice…alice"));
  } finally { await app.close(); }
});

test("Send: list errors identify original lines", async () => {
  const source = "alice-wrapped\n\nbob\nhttps://wallet.test/?pay-link#secret\nscsv:BOB\nnot-a-request";
  const app = await harness({
    clipboard: async () => source,
    parseRequest: async value => {
      if (value === "alice" || value === "alice-wrapped") return invoice("alice");
      if (value.toLowerCase() === "bob" || value === "cara") return invoice(value.toLowerCase());
      throw new Error("Not a payment request");
    },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual(app.entered(), ["alice-wrapped", "bob", "https://wallet.test/?pay-link#secret", "scsv:BOB", "not-a-request"]);
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 3: Use a Glass payment request",
      "Entry 4: Duplicate recipient",
      "Entry 5: Use a Glass payment request",
    ]);
    assert.ok(app.button("Contact list"), "the list stays in the editor");
    assert.ok(!app.button("Slide to send 3 payments"));
    assert.equal(app.sent.length, 0);

    await app.fill("alice-wrapped\nbob\ncara");
    await app.click("Done");
    await app.click("Remove the payment to cara…cara");
    await app.typeAmountFor("Alice", "5");
    await app.typeAmountFor("bob…bob", "2");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [
      ["alice-wrapped", 5], ["bob", 2],
    ]);
  } finally { await app.close(); }
});

test("Send: a late pasted list cannot replace recipient selection after leaving it", async () => {
  const parsing = deferred();
  const app = await harness({ clipboard: async () => "alice\nbob", parseRequest: () => parsing.promise });
  try {
    await app.pasteFromClipboard();
    await app.click("Contact list");
    await app.choose("Scan");
    await app.settle(() => parsing.resolve(invoice("alice")));
    assert.ok(app.button("Close scanner"));
    assert.ok(!app.host.querySelector("textarea"));
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: entries still being read when the page is left add nothing", async () => {
  const parsing = deferred();
  const closeRef = { current: null };
  const app = await harness({ props: { closeRef }, parseRequest: () => parsing.promise });
  try {
    await app.many("Addresses");
    await app.manyPaste("bob\ncara");
    assert.ok(app.continueButton().disabled, "nothing to continue with while the entries are read");
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"), "back on Send to");
    await app.settle(() => parsing.resolve(invoice("bob")));
    await app.many("Addresses");
    assert.deepEqual(app.chips(), [], "the abandoned entries add nothing");
    assert.equal(app.continueButton().textContent, "Continue with 0");
  } finally { await app.close(); }
});

test("Send: a list corrected to one other destination is read on its own", async () => {
  const app = await harness({
    clipboard: async () => "bc1-target\nthanks",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
    await app.fill("bc1-target");
    await app.click("Done");
    assert.ok(!app.host.querySelector("textarea"));
    assert.doesNotMatch(app.host.textContent, /Entry 1/);
    assert.ok(!app.button("Paste"), "the withdrawal is on the pad");
  } finally { await app.close(); }
});

test("Send: a typed list separates requests with commas, and Enter does not submit", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "nope") throw new Error("Not a payment request");
    return invoice(value);
  } });
  try {
    await app.openEditor();
    await app.fill("alice, bob,nope , bob");
    await app.settle(() => {
      app.host.querySelector("textarea").dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });
    assert.ok(app.host.querySelector("textarea"), "Enter leaves the field open");
    await app.click("Done");
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 3: Use a Glass payment request",
      "Entry 4: Duplicate recipient",
    ]);
    await app.fill("alice, bob\ncara");
    await app.click("Done");
    assert.ok(app.button("Slide to send 3 payments"));
  } finally { await app.close(); }
});

test("Send: finished entries become bubbles that can be removed or brought back", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  const type = (value) => app.settle(() => {
    const field = app.host.querySelector("textarea");
    Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set.call(field, value);
    field.dispatchEvent(new window.Event("input", { bubbles: true }));
  });
  try {
    await app.openEditor();
    await type("alice,");
    assert.deepEqual(app.entered(), ["alice", ""]);
    await type("bob\n");
    await type("cara");
    assert.deepEqual(app.entered(), ["alice", "bob", "cara"]);
    await app.click("Remove entry 1");
    assert.deepEqual(app.entered(), ["bob", "cara"]);
    await type("");
    await app.settle(() => {
      app.host.querySelector("textarea").dispatchEvent(new window.KeyboardEvent("keydown", { key: "Backspace", bubbles: true, cancelable: true }));
    });
    assert.deepEqual(app.entered(), ["bob"], "Backspace in an empty field brings the last entry back to edit");
    await type("bob, dan");
    await app.click("Done");
    assert.ok(app.button("Slide to send 2 payments"));
  } finally { await app.close(); }
});

test("Send: a comma typed after a single request is no part of it", async () => {
  const app = await harness();
  try {
    await app.openEditor();
    await app.fill("alice,");
    await app.click("Done");
    assert.ok(app.button("Slide to send"));
  } finally { await app.close(); }
});

test("Send: a Bitcoin URI keeps a comma in its label", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,Bob",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.ok(!app.host.querySelector("textarea"));
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a Bitcoin address already withdrawn to is warned of, and used only when asked for", async () => {
  const options = {
    clipboard: async () => "bc1-used",
    withdrawals: {
      available: true,
      isAddress: async value => value.startsWith("bc1-"),
      addressUsed: async (_view, value) => value === "bc1-used",
    },
  };
  // A new address instead: the warning goes, and that one withdraws
  // without asking the wallet to reuse anything.
  let app = await harness(options);
  try {
    await app.pasteFromClipboard();
    assert.match(app.host.textContent, /You already withdrew to this address\. Payouts are public on Bitcoin/);
    assert.ok(!app.button("Slide to withdraw"), "no amount is entered before the choice");
    await app.click("Use a new address");
    assert.doesNotMatch(app.host.textContent, /You already withdrew/);
    assert.ok(!app.button("Use anyway"));
    // The field it was pasted into stays open for the new one.
    await app.fill("bc1-fresh"); await app.click("Done"); await app.passWarning(); await app.amountKey("5");
    assert.equal(app.isFull(), false, "a withdrawal's review keeps the header");
    assert.equal(app.headerText(), "Amount to send in ₿: 5 · of ₿ 100 available", "showing the amount to withdraw");
    assert.equal(app.yielding(), true, "the header gives way as far as the review needs");
    assert.doesNotMatch(app.host.textContent, /You’re leaving the private pool/, "its note is not repeated after the leaving page");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0]?.withdraw?.to, "bc1-fresh");
    assert.equal(app.sent[0].withdraw.reuse, undefined);
  } finally { await app.close(); }
  // Use anyway: on to the amount, and the withdrawal says so.
  app = await harness(options);
  try {
    await app.pasteFromClipboard();
    await app.click("Use anyway");
    await app.passWarning();
    assert.doesNotMatch(app.host.textContent, /You already withdrew/);
    await app.amountKey("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0]?.withdraw?.to, "bc1-used");
    assert.equal(app.sent[0].withdraw.reuse, true);
  } finally { await app.close(); }
});

test("Send: a Bitcoin URI followed by another request is refused, not withdrawn alone", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,https://wallet.test/#pay=bob",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    parseRequest: async value => { if (value === "bob") return invoice(value); throw new Error("Not a payment request"); },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), ["Entry 1: Use a Glass payment request"]);
    assert.ok(!app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

for (const [kind, next] of [
  ["a bare Glass address", "ab".repeat(32)],
  ["an unprefixed request", "tscsv1request"],
  ["a Lightning address", "bob@example.com"],
  ["a legacy Bitcoin address", "1LegacyBase58Address"],
  ["a raw output script", "0014abcdef"],
]) {
  test(`Send: a Bitcoin URI followed by ${kind} is refused, not withdrawn alone`, async () => {
    const app = await harness({
      clipboard: async () => `bitcoin:bc1-target?label=Alice, ${next}`,
      withdrawals: { available: true, isAddress: async value => ["bc1-target", "1LegacyBase58Address", "0014abcdef"].includes(value) },
      lightning: { available: true },
      parseRequest: async value => { if (["ab".repeat(32), "tscsv1request"].includes(value)) return invoice(value); throw new Error("Not a payment request"); },
    });
    try {
      await app.pasteFromClipboard();
      assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
      assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", next]);
      assert.ok(!app.button("Slide to withdraw"));
    } finally { await app.close(); }
  });
}

test("Send: a mistyped request after a Bitcoin URI is shown for correction", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,scsv:bad-request",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 1: Use a Glass payment request", "Entry 2: Use a Glass payment request",
    ]);
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", "scsv:bad-request"]);
    assert.ok(!app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a gift fragment after a Bitcoin URI does not take over the paste", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,#gift=00112233445566778899aabbccddeeff",
    isGiftSecret: value => value === "00112233445566778899aabbccddeeff",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", "#gift=00112233445566778899aabbccddeeff"]);
    assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
    assert.ok(!app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: an invoice the parser refuses after a Bitcoin URI stays in view", async () => {
  const expired = `lnbc10u1p${"q".repeat(120)}`;
  const app = await harness({
    clipboard: async () => `bitcoin:bc1-target?label=Alice,${expired}`,
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { available: true, invoice: async () => { throw new Error("invoice expired"); } },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", expired]);
    assert.ok(!app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: two listed payees with one receiving address are refused, at Continue and at the slide", async () => {
  const twin = { ...alice, id: 2, name: "Alias", card: "alice-copy" };
  // Alias's card pays Alice's address under a mailbox of its own.
  const parseRequest = async value => value === "alice-copy" ? { ...invoice("alice"), mailbox: "mailbox-of-copy" } : invoice(value);
  let app = await harness({ book: { contacts: [alice, twin], introductions: [] }, parseRequest });
  try {
    await app.payContacts("Alice", "Alias");
    assert.match(app.host.textContent, /Alias: Duplicate recipient/);
    assert.ok(!app.button("Slide to send 2 payments"), "still choosing");
  } finally { await app.close(); }
  // A batch that holds them all the same (given back by a failure's Review
  // payments) is refused at its slide.
  const entry = async (id, address, amount) => ({ id, intent: {}, address, amount, recipient: await parseRequest(address), kept: true, pasted: true });
  app = await harness({ parseRequest, start: { draft: true }, draft: { current: { list: [await entry(1, "alice", 1), await entry(2, "bob", 2), await entry(3, "alice-copy", 3)], at: 0, many: true } } });
  try {
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Two payments have the same recipient/);
    await app.click("Remove the payment to Alice");
    assert.doesNotMatch(app.host.textContent, /Two payments have the same recipient/, "removing a duplicate retires the refusal");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["bob", 2], ["alice-copy", 3]]);
  } finally { await app.close(); }
});

test("Send: a corrected list's last line that does not read stays in the field", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.pasteFromClipboard();
    await app.fill("not-a-request");
    await app.click("Done");
    assert.equal(app.host.querySelector("textarea")?.value, "not-a-request");
    assert.match(app.host.textContent, /Not a payment request/);
  } finally { await app.close(); }
});

test("Send: a failed correction keeps list checks and the text for the next one", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.pasteFromClipboard();
    await app.fill("not-a-request");
    await app.click("Done");
    await app.fill("still-not");
    await app.click("Done");
    assert.equal(app.host.querySelector("textarea")?.value, "still-not");
    await app.fill("alice\nalice");
    await app.click("Done");
    assert.match(app.host.textContent, /Entry 2: Duplicate recipient/);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a slide begun before a row was removed cannot send what is left", async () => {
  const app = await harness({
    clipboard: async () => "alice\nbob",
    parseRequest: async value => value === "alice" ? { ...invoice("alice"), amount: 7 } : invoice(value),
  });
  try {
    await app.pasteFromClipboard();
    await app.typeAmountFor("bob…bob", "2");
    const held = app.button("Slide to send 2 payments");
    await app.click("Remove the payment to bob…bob");
    await app.settle(() => { held.release(); });
    assert.equal(app.sent.length, 0, "the old slide confirmed a batch that no longer exists");
    await app.click("Slide to send");
    assert.deepEqual([app.sent[0].address, app.sent[0].amount], ["alice", 7]);
  } finally { await app.close(); }
});

test("Send: a request read waiting for the wallet another tab holds says so, until it has it", async () => {
  const parsing = deferred();
  const listeners = new Set();
  let busy = false;
  const walletBusy = { now: () => busy, subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); } };
  const tell = (now) => { busy = now; for (const listener of listeners) listener(now); };
  const app = await harness({ start: { address: "alice", amount: 5 }, parseRequest: () => parsing.promise, walletBusy });
  try {
    assert.match(app.host.textContent, /Reading request…/);
    await app.settle(() => tell(true));
    assert.match(app.host.textContent, /Waiting for the wallet in another tab…/);
    assert.doesNotMatch(app.host.textContent, /Reading request/);
    await app.settle(() => tell(false));
    assert.match(app.host.textContent, /Reading request…/);
    await app.settle(() => parsing.resolve(invoice("alice")));
    assert.doesNotMatch(app.host.textContent, /Reading request|Waiting for the wallet/);
  } finally { await app.close(); }
});

test("Send: confirming during restoration leaves its request read running", async () => {
  const parsing = deferred();
  const app = await harness({ start: { address: "alice", amount: 5 }, parseRequest: () => parsing.promise });
  try {
    assert.match(app.host.textContent, /Reading request/);
    await app.click("Slide to send");
    assert.equal(app.sent.length, 0);
    assert.ok(app.button("Slide to send"), "loading keeps the active payment on the pad");
    await app.settle(() => parsing.resolve(invoice("alice")));
    await app.click("Slide to send");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].address, "alice");
    assert.equal(app.sent[0].amount, 5);
  } finally { await app.close(); }
});

for (const isBitcoin of [false, true]) {
  test(`Send: choosing Gift discards a late ${isBitcoin ? "Bitcoin" : "ordinary request"} address check`, async () => {
    const addressCheck = deferred();
    const app = await harness({ clipboard: async () => "alice", withdrawals: { available: true, isAddress: () => addressCheck.promise } });
    try {
      await app.pasteFromClipboard();
      await app.choose("Gift");
      await app.amountKey("5");
      await app.settle(() => addressCheck.resolve(isBitcoin));
      assert.ok(app.button("Slide to fund gift"), "an earlier request must not replace Gift confirmation");
      assert.deepEqual(app.gifts, []);
      await app.click("Slide to fund gift");
      assert.deepEqual(app.gifts, [5]);
      assert.equal(app.sent.length, 0);
    } finally { await app.close(); }
  });
}

test("Send: Send opens on Send to, and the amount is entered on the review", async () => {
  let reads = 0;
  const closeRef = { current: null };
  const app = await harness({ clipboard: async () => { reads++; return "alice"; }, withdrawals: { available: true }, lightning: { available: true }, props: { closeRef } });
  try {
    assert.ok(app.host.querySelector('input[aria-label="Contact, X @handle or address"]'), "the field");
    assert.equal(app.host.querySelector('input[aria-label="Contact, X @handle or address"]').placeholder, "Contact, X @handle or address");
    assert.ok(app.button("Scan"));
    assert.ok(app.button("Onboard someone new"));
    assert.ok(app.button("Pay Alice"), "the contacts, a tap paying one");
    assert.equal(app.host.querySelector('[aria-label="Number pad"]'), null, "no keypad before a recipient");
    for (const label of ["Slide to continue", "Contact", "Gift", "Withdraw", "Enter payment request", "Send settings"]) {
      assert.equal(app.button(label), undefined, label);
    }
    assert.equal(closeRef.current, null, "Back closes Send from Send to");
    assert.equal(app.isFull(), true);
    assert.equal(app.headerText(), "Balance in ₿: 100", "picking a recipient keeps the balance");
    // The scanner's foot keeps Enter payment request, for a request or a list.
    await app.click("Scan");
    assert.ok(app.button("Enter payment request"), "the scanner's foot");
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"), "Back from the scanner returns to Send to");
    await app.click("Scan");
    await app.click("Enter payment request");
    assert.ok(document.activeElement === app.host.querySelector("textarea"));
    assert.equal(reads, 0);
    await app.fill("alice"); await app.click("Done");
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'), "the review has the keypad");
    assert.equal(app.headerText(), "Amount to send in ₿: 0 · of ₿ 100 available", "the review's header is the amount to send, at zero");
    await app.amountKey("5");
    assert.equal(app.headerText(), "Amount to send in ₿: 5 · of ₿ 100 available", "over the balance");
    assert.equal(app.yielding(), false, "a payee's review keeps the header's size");
    // A key the balance does not cover shakes the payee's own amount box.
    await app.amountKey("5"); await app.amountKey("5");
    assert.equal(app.shaken.length, 1);
    assert.ok(app.shaken[0] && !app.shaken[0].closest("main > header"), "the payee's amount, not the header");
    assert.deepEqual(app.sent, []);
    await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 55);
  } finally { await app.close(); }
});

test("Send: a fixed request scanned on Send to supplies the amount", async () => {
  const app = await harness({ parseRequest: async text => ({ ...invoice(text), amount: 4 }) });
  try {
    await app.click("Scan"); await app.scan("fixed");
    assert.ok(!app.button("9"), "no keypad for a fixed request");
    assert.equal(app.sent.length, 0);
    await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 4);
  } finally { await app.close(); }
});

test("Send: the frame's × on the review returns to Send to with nothing kept", async () => {
  const closeRef = { current: null };
  const app = await harness({ props: { closeRef } });
  try {
    await app.pay("Alice"); await app.amountKey("3");
    assert.ok(!app.button("Cancel the payment") && !app.button("Cancel"), "the frame's × is the way back");
    assert.equal(typeof closeRef.current, "function");
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"));
    assert.equal(app.draft.current, null);
  } finally { await app.close(); }
  // Without the frame's ×, the review's own close does the same.
  const inline = await harness();
  try {
    await inline.pay("Alice"); await inline.amountKey("3");
    const close = inline.button("Cancel the payment");
    assert.ok(close && close.textContent === "", "a close with no text");
    await inline.click(close);
    assert.ok(inline.button("Onboard someone new"));
    assert.equal(inline.draft.current, null);
  } finally { await inline.close(); }
});

test("Send: typing filters the contacts, and a request typed shows one row that opens its review", async () => {
  const app = await harness({ parseRequest: async value => { if (value === "alice" || value === "bob-request") return invoice(value); throw new Error("Not a payment request"); } });
  try {
    await app.search("ali");
    assert.ok(app.button("Pay Alice"), "a contact's name filters the contacts");
    assert.equal(app.typedRow(), undefined, "a name reads as no recipient");
    assert.ok(!app.button("Onboard someone new"), "Onboard steps aside while a filter is typed");
    await app.search("bob-request");
    assert.ok(!app.button("Pay Alice"));
    const row = app.typedRow();
    assert.ok(row, "one row for what Send reads in it");
    assert.match(row.textContent, /Payment request/);
    await app.click(row);
    assert.ok(app.button("Payment to bob-r…uest") || app.button("Slide to send"), "on to the review");
    assert.equal(app.host.querySelector('input[aria-label="Contact, X @handle or address"]'), null);
  } finally { await app.close(); }
});

test("Send: Enter in Send to's field reads what was typed, and says why where it is nothing", async () => {
  const app = await harness();
  try {
    await app.search("nonsense");
    assert.equal(app.typedRow(), undefined);
    await app.enter();
    assert.match(app.host.textContent, /Not a payment request/);
    assert.ok(app.button("Onboard someone new") === undefined, "the text stays in the field");
    await app.search("original");
    await app.enter();
    assert.ok(app.button("Slide to send"), "a request typed in full opens its review");
  } finally { await app.close(); }
});

test("Send: Onboard someone new opens Gift's page at zero, and funds only once an amount is typed", async () => {
  const closeRef = { current: null };
  const app = await harness({ props: { closeRef } });
  try {
    await app.click("Onboard someone new");
    assert.equal(app.headerText(), "Amount to send in ₿: 0 · of ₿ 100 available", "a gift link's header is the amount to fund");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]'), null, "the card does not show the amount again");
    assert.equal(app.host.querySelector("h2")?.textContent, "Fund a gift link. Anyone with it can claim the gift.", "the page says what it makes");
    assert.equal(app.button("Slide to fund gift").disabled, true, "no amount, no funding");
    assert.doesNotMatch(app.host.textContent, /Choose an amount/);
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, []);
    await app.amountKey("7");
    assert.equal(app.button("Slide to fund gift").disabled, false);
    // A slide begun on an earlier amount funds nothing.
    const stale = app.button("Slide to fund gift");
    await app.amountKey("1");
    await app.settle(() => stale.release());
    assert.deepEqual(app.gifts, [], "the slide for 7 cannot fund 71");
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"), "Back returns to Send to");
    await app.click("Onboard someone new");
    assert.equal(app.headerText(), "Amount to send in ₿: 0 · of ₿ 100 available", "it opens at zero again");
    await app.amountKey("7");
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [7]);
    assert.ok(!app.button("7"), "the gift page has no keypad");
  } finally { await app.close(); }
});

test("Send: Gift link's card keeps the currency switch and says a refused key in its title's place", async () => {
  const app = await harness({ props: { price: 100_000 } });
  try {
    await app.click("Onboard someone new");
    const title = () => app.host.querySelector("h2");
    const refusal = () => [...app.host.querySelectorAll('[role="alert"]')].find(el => el.textContent === "Only ₿ 100 available");
    await app.amountKey("9"); await app.amountKey("9"); await app.amountKey("9");
    assert.equal(app.headerText(), "Amount to send in ₿: 99 · of ₿ 100 available", "the refused key is not shown");
    assert.ok(refusal(), "the refusal names the most the pad takes");
    assert.match(title().className, /invisible/, "in the title's place, so the keypad does not move");
    assert.equal(app.shaken.length, 1, "the refused key shakes the amount");
    assert.equal(app.shaken[0]?.closest("main > header"), app.host.querySelector(":scope > header"), "the header's, the gift's only amount");
    await app.amountKey("Delete"); await app.amountKey("Delete");
    // Typed in dollars, the header's figure is what is typed, over its ₿.
    const usd = app.host.querySelector('[role="radiogroup"][aria-label="Currency"] input[aria-label="$"]');
    assert.ok(usd, "the card keeps the ₿/$ switch");
    await act(async () => { usd.click(); await tick(); });
    await app.amountKey("Delete");
    await app.amountKey("0"); await app.amountKey("Decimal point"); await app.amountKey("05");
    // At $100,000 a bitcoin, a cent is 10 sats.
    assert.equal(app.headerText(), "Amount to send in $: $0.05 (₿ 50) · of ₿ 100 available", "named in dollars as it is typed in them");
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [50]);
  } finally { await app.close(); }
});

test("Send: an X handle typed on Send to reaches Tip on X", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.search("@carol");
    const row = app.typedRow();
    assert.ok(row && /Tip on X/.test(row.textContent), "one row for the handle");
    assert.deepEqual(names.calls ?? [], [], "nothing is asked of the tip service while typing");
    await app.click(row);
    assert.equal(handleField(app)?.value, "carol");
    assert.ok(!app.button("Slide to fund gift"));
    assert.match(app.host.textContent, /Their wallet/);
    await app.amountKey("3");
    assert.equal(app.headerText(), "Amount to send in ₿: 3 · of ₿ 100 available", "Tip on X's header shows the tip");
    await app.click(tipSlide);
    assert.equal(app.sent[0].tip.handle, "carol");
    assert.equal(app.sent[0].tip.amount, 3);
  } finally { await app.close(); }
});

test("Send: Enter resolves an explicit @handle even when a contact matches the query", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const book = { introductions: [], contacts: [{ ...alice, name: "Alice (@Carol)" }] };
  const app = await harness({ book, names });
  try {
    await app.search("@Carol");
    assert.ok(app.typedRow(), "a matching contact does not hide the exact X handle");
    assert.deepEqual(names.calls, []);
    await app.enter();
    assert.equal(handleField(app)?.value, "Carol", "shown as typed, looked up lowercased");
    assert.match(app.host.textContent, /Their wallet/);
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

const recipientRows = (app) => [...app.host.querySelectorAll('ul[aria-label="Recipients"] li button')];
const recipientNames = (app) => recipientRows(app).map((row) => row.getAttribute("aria-label"));

test("Send: contacts, starter X handles and past tip recipients share an alphabetical list and search", async () => {
  const names = tipNames({
    alexa: { registered: true, handle: "alexa", address: "a".repeat(64) },
    robin_linus: { registered: false, handle: "robin_linus", address: null },
  });
  const app = await harness({
    book: bookOf("zora", "alba", "mira"),
    names,
    props: {
      recents: [{ handle: "alexa" }, { handle: "Berta" }],
      tipped: ["yves", "berta", "liameagen"],
      profiles: {
        berta: { handle: "BerTa", name: "Berta", picture: false, at: 1 },
        liameagen: { handle: "LIAMEagen", name: "Liam", picture: false, at: 1 },
      },
    },
  });
  try {
    assert.deepEqual(recipientNames(app), [
      "Pay Alba", "Tip @alexa on X", "Tip @BerTa on X", "Tip @LIAMEagen on X", "Tip @lucidLuckyLee on X",
      "Pay Mira", "Tip @robin_linus on X", "Tip @therealyingtong on X", "Tip @yves on X", "Pay Zora",
    ]);
    for (const row of recipientRows(app)) {
      const mark = row.querySelector(".wallet-x-recipient-mark");
      assert.equal(mark?.getAttribute("aria-hidden") ?? null, row.getAttribute("aria-label").startsWith("Tip") ? "true" : null);
    }
    await app.search("AL");
    assert.deepEqual(recipientNames(app), ["Pay Alba", "Tip @alexa on X", "Tip @therealyingtong on X"]);
    await app.search("Yv");
    assert.deepEqual(recipientNames(app), ["Tip @yves on X"]);
    await app.search("@Yves");
    assert.deepEqual(recipientNames(app), ["Tip @yves on X"]);
    assert.equal(app.typedRow(), undefined, "an exact remembered handle needs no duplicate result");
    await app.search("@rObIn_LiNuS");
    assert.deepEqual(recipientNames(app), ["Tip @robin_linus on X"]);
    assert.equal(app.typedRow(), undefined, "an exact starter handle also needs no duplicate result");
    assert.deepEqual(names.calls, [], "listing and filtering do not resolve a payment route");

    await app.click(recipientRows(app)[0]);
    assert.equal(handleField(app)?.value, "robin_linus");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').value, "0");
    assert.match(app.host.textContent, /held by the tip service/);
    assert.deepEqual(names.calls, [["resolve", "robin_linus"]]);
    assert.equal(app.sent.length, 0);
    await app.click("Close tip");

    // The review shows a handle as the list does: a starter's casing, a
    // saved profile's; it is still looked up lowercased.
    await app.click(recipientRows(app).find((row) => row.getAttribute("aria-label") === "Tip @lucidLuckyLee on X"));
    assert.equal(handleField(app)?.value, "lucidLuckyLee");
    assert.deepEqual(names.calls.at(-1), ["resolve", "lucidluckylee"]);
    await app.click("Close tip");
    await app.click(recipientRows(app).find((row) => row.getAttribute("aria-label") === "Tip @LIAMEagen on X"));
    assert.equal(handleField(app)?.value, "LIAMEagen");
    await app.click("Close tip");

    await app.click(recipientRows(app).find((row) => row.getAttribute("aria-label") === "Tip @alexa on X"));
    assert.equal(handleField(app)?.value, "alexa");
    assert.match(app.host.textContent, /Their wallet/);
    assert.deepEqual(names.calls, [["resolve", "robin_linus"], ["resolve", "lucidluckylee"], ["resolve", "liameagen"], ["resolve", "alexa"]]);
    assert.equal(app.sent.length, 0);
    await app.amountKey("3");
    await app.click(tipSlide);
    assert.equal(app.sent[0].tip.handle, "alexa");
    assert.equal(app.sent[0].tip.amount, 3);
  } finally { await app.close(); }
});

test("Send: a starter handle keeps its case over a saved all-lowercase profile", async () => {
  const names = tipNames({ lucidluckylee: { registered: true, handle: "lucidluckylee", address: "a".repeat(64) } });
  const app = await harness({ names, props: { profiles: { lucidluckylee: { handle: "lucidluckylee", name: "Lee", picture: false, at: 1 } } } });
  try {
    const row = recipientRows(app).find((r) => r.getAttribute("aria-label") === "Tip @lucidLuckyLee on X");
    assert.ok(row, "the list shows the starter's case");
    await app.click(row);
    assert.equal(handleField(app)?.value, "lucidLuckyLee", "and so does the review");
    assert.deepEqual(names.calls, [["resolve", "lucidluckylee"]]);
  } finally { await app.close(); }
});

// Send to lists the wallet's saved X contacts (`xContacts`), not the
// starters: a handle removed is gone unless the wallet tipped it, and one
// saved keeps the case it was saved in.
test("Send: Send to lists the wallet's saved X contacts in place of the starters", async () => {
  const names = tipNames({ erin_x: { registered: false, handle: "erin_x", address: null } });
  const app = await harness({ names, props: {
    tipped: ["robin_linus"],
    xContacts: [{ handle: "erin_x", shown: "Erin_X", name: "Erin" }, { handle: "liameagen", shown: "liameagen", name: "" }],
  } });
  try {
    assert.deepEqual(recipientNames(app), ["Pay Alice", "Tip @Erin_X on X", "Tip @liameagen on X", "Tip @robin_linus on X"], "a removed starter the wallet tipped stays, from history");
    await app.click(recipientRows(app).find((row) => row.getAttribute("aria-label") === "Tip @Erin_X on X"));
    assert.equal(handleField(app)?.value, "Erin_X", "the review shows the saved case");
    assert.deepEqual(names.calls, [["resolve", "erin_x"]]);
  } finally { await app.close(); }
});

// A handle removed from the saved X contacts (`xRemoved`) is left out of
// Send to though the wallet tipped it; typed as @handle it is still read.
test("Send: a removed X contact the wallet tipped is not listed, and can still be typed", async () => {
  const names = tipNames({ robin_linus: { registered: false, handle: "robin_linus", address: null } });
  const app = await harness({ names, props: {
    tipped: ["robin_linus", "yves"],
    recents: [{ handle: "robin_linus" }],
    xContacts: [{ handle: "liameagen", shown: "liameagen", name: "" }],
    xRemoved: ["robin_linus"],
  } });
  try {
    assert.deepEqual(recipientNames(app), ["Pay Alice", "Tip @liameagen on X", "Tip @yves on X"], "history does not bring a removed handle back");
    await app.search("@robin_linus");
    assert.deepEqual(recipientNames(app), []);
    const row = app.typedRow();
    assert.ok(row && /Tip on X/.test(row.textContent), "the typed handle is read");
    await app.click(row);
    assert.equal(handleField(app)?.value, "robin_linus");
    assert.deepEqual(names.calls, [["resolve", "robin_linus"]]);
  } finally { await app.close(); }
});

const chipButtons = (app) =>[...app.host.querySelectorAll(`${recentGroup} button`)];
const chipNames = (app) => chipButtons(app).map((button) => button.getAttribute("aria-label"));

test("Send: Onboard and four recent payees fill the shortcut strip", async () => {
  const book = { introductions: [], contacts: [{ ...alice, name: "Alice Rivera" }, { ...alice, id: 2, name: "Bob", card: "original" }] };
  const names = tipNames({});
  const app = await harness({ book, names, props: { recents: [{ handle: "carol" }, { contact: 2 }, { handle: "shieldedcsv" }, { contact: 1 }, { handle: "dave" }] } });
  try {
    assert.deepEqual(chipNames(app), ["Onboard someone new", "Tip @carol on X", "Pay Bob", "Tip @shieldedcsv on X", "Pay Alice Rivera"]);
    const labels = chipButtons(app).map((button) => button.textContent);
    assert.deepEqual(labels, ["Onboard", "@carol", "BBob", "@shieldedcsv", "AAlice Rivera"], "a contact's whole name, which the chip cuts short with an ellipsis");
    const label = chipButtons(app).at(-1).querySelector("span:last-child");
    assert.match(label.className, /\btruncate\b/);
    assert.deepEqual(names.calls, [], "no chip asks the tip service anything");
    assert.equal(app.host.querySelector(`${recentGroup} img`), null, "no picture where none is saved");
  } finally { await app.close(); }
});

test("Send: the shortcut strip shows only Onboard before the wallet has paid recipients", async () => {
  const app = await harness({ names: tipNames({}) });
  try {
    assert.deepEqual(chipNames(app), ["Onboard someone new"]);
    await app.many();
    assert.ok(app.button("Choose Alice"));
    assert.ok(!app.button("Choose @liameagen"), "Multiple offers X handles only with batch tipping");
  } finally { await app.close(); }
});

test("Send: with no tip service, Send to's chips suggest no handle", async () => {
  const app = await harness({ props: { recents: [{ handle: "carol" }, { contact: 1 }], tipped: ["yves"] } });
  try {
    assert.deepEqual(chipNames(app), ["Onboard someone new", "Pay Alice"]);
    assert.deepEqual(recipientNames(app), ["Pay Alice"]);
  } finally { await app.close(); }
});

test("Send: a contact's chip opens its review, and a handle's opens Tip on X with it", async () => {
  const app = await harness({ props: { recents: [{ contact: 1 }] } });
  try {
    await app.click(app.host.querySelector(`${recentGroup} button[aria-label="Pay Alice"]`));
    assert.ok(app.button("Slide to send"), "Alice's review");
    await app.amountKey("2");
    await app.click("Slide to send");
    assert.equal(app.sent[0].address, "alice");
  } finally { await app.close(); }
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const tip = await harness({ names, props: { recents: [{ handle: "carol" }] } });
  try {
    await tip.click(tip.host.querySelector(`${recentGroup} button[aria-label="Tip @carol on X"]`));
    assert.equal(handleField(tip)?.value, "carol");
    assert.ok(tip.button(tipSlide));
    assert.ok(!tip.button("Slide to fund gift"));
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
  } finally { await tip.close(); }
});

test("Send: Send to's chips step aside while something is typed", async () => {
  const app = await harness({ names: tipNames({}), props: { recents: [{ contact: 1 }] } });
  try {
    assert.ok(app.host.querySelector(recentGroup));
    await app.search("@car");
    assert.equal(app.host.querySelector(recentGroup), null);
    await app.search("");
    assert.equal(chipNames(app)[1], "Pay Alice");
  } finally { await app.close(); }
});

test("Send: Send to lists contacts by name alone", async () => {
  const direct = { ...alice, id: 2, name: "Dee", card: "original", card_courier: null };
  const app = await harness({ book: { introductions: [], contacts: [alice, direct] } });
  try {
    const rows = [...app.host.querySelectorAll(".wallet-contact-row")];
    assert.deepEqual(rows.map((row) => row.textContent), ["Alice", "Dee"]);
    assert.equal(rows[0].getAttribute("aria-description"), "courier.test");
    assert.equal(rows[1].getAttribute("aria-description"), "Pays directly only: no requests");
    assert.match(rows[1].firstElementChild.className, /opacity-50/, "a contact paid only by the proof file is greyed");
    assert.doesNotMatch(rows[0].firstElementChild.className, /opacity-50/);
  } finally { await app.close(); }
});

test("Send: recent payees include every paid contact and tipped handle once, newest first", async () => {
  const app = await harness({ names: tipNames({}) });
  try {
    const contacts = { p1: { id: 1 }, p2: { id: 2 } };
    const transfers = [
      { direction: "OUTGOING", created: "2026-01-01", payee: "p1" },
      { direction: "OUTGOING", created: "2026-01-05", tip: { handle: "Carol" } },
      { direction: "INCOMING", created: "2026-01-09", payee: "p2" },
      { direction: "OUTGOING", created: "2026-01-04", payee: "p2" },
      { direction: "OUTGOING", created: "2026-01-06", payee: "p1" },
      { direction: "OUTGOING", created: "2026-01-07" },
      { direction: "OUTGOING", tip: { handle: "dave" } },
      { direction: "OUTGOING", created: "2026-01-03", tip: { handle: "carol" } },
    ];
    // From Send's own context: compared as plain data.
    const plain = (value) => JSON.parse(JSON.stringify(value));
    assert.deepEqual(plain(app.recentPayees(transfers, (tx) => contacts[tx.payee])), [{ handle: "dave" }, { contact: 1 }, { handle: "carol" }, { contact: 2 }]);
    const many = Array.from({ length: 9 }, (_, i) => ({ direction: "OUTGOING", created: `2026-01-1${i}`, tip: { handle: `h${i}` } }));
    const recents = app.recentPayees(many, () => undefined);
    assert.deepEqual(plain(recents.map((r) => r.handle)), ["h8", "h7", "h6", "h5", "h4", "h3", "h2", "h1", "h0"]);
  } finally { await app.close(); }
});

test("Send: shortcut slots fit the measured strip and leave older recipients in the list", async () => {
  const handles = ["h8", "h7", "h6", "h5", "h4", "h3", "h2", "h1", "h0"];
  const recents = handles.map((handle) => ({ handle }));
  const app = await harness({ names: tipNames({}), props: { recents } });
  try {
    const onboard = "Onboard someone new";
    const shortcuts = [onboard, ...handles.map((handle) => `Tip @${handle} on X`)];
    for (const [width, count] of [[280, 4], [285, 4], [286, 5], [343, 5], [344, 6]]) {
      await app.resizeShortcuts(width);
      assert.deepEqual(chipNames(app), shortcuts.slice(0, count), `${count} chips fit at ${width}px`);
    }
    assert.deepEqual(recipientNames(app).filter((label) => /^Tip @h\d on X$/.test(label)), shortcuts.slice(1).reverse(),
      "every handle remains in the alphabetically ordered mixed list");
    const lastShortcut = chipButtons(app).at(-1);
    lastShortcut.focus();
    assert.equal(document.activeElement, lastShortcut);
    await app.resizeShortcuts(343);
    assert.ok(!lastShortcut.isConnected, "the last shortcut no longer fits");
    assert.equal(document.activeElement, chipButtons(app)[0], "focus moves to Onboard");
    const keptShortcut = chipButtons(app)[1];
    keptShortcut.focus();
    await app.resizeShortcuts(280);
    assert.equal(document.activeElement, keptShortcut, "a shortcut that still fits keeps focus");
  } finally { await app.close(); }
});

test("Send: a Bitcoin address typed shows one row, then the page before its review", async () => {
  const closeRef = { current: null };
  const app = await harness({
    passWarnings: false, props: { closeRef },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { available: true },
  });
  try {
    await app.search("bc1-target");
    const row = app.typedRow();
    assert.ok(row && /Bitcoin/.test(row.textContent), "one row for the address");
    await app.click(row);
    assert.match(app.host.textContent, /You’re leaving the private pool/);
    assert.match(app.host.textContent, /payout amount and destination publicly visible on-chain/);
    assert.match(app.host.textContent, /To a Bitcoin address\. Network fee taken from the amount\./);
    assert.doesNotMatch(app.host.textContent, /payout service can see/);
    assert.equal(app.host.querySelector('[aria-label="Number pad"]'), null, "no review yet");
    assert.ok(app.button("Continue"));
    assert.ok(!app.button("Cancel"), "the frame's × is the way back");
    // The frame's ×: back to Send to, nothing kept.
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"));
    assert.equal(app.host.querySelector('input[aria-label="Contact, X @handle or address"]').value, "");
    assert.equal(app.draft.current, null, "nothing kept");
    // Entered with Enter, the same.
    await app.search("bc1-target");
    await app.enter();
    assert.ok(app.button("Continue"));
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"));
    assert.equal(app.draft.current, null);
    // Continue: the review, with Slide to withdraw, and no repeat of the
    // page just passed.
    await app.search("bc1-target");
    await app.click(app.typedRow());
    await app.click("Continue");
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'));
    assert.doesNotMatch(app.host.textContent, /You’re leaving the private pool/);
    await app.amountKey("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0].withdraw.to, "bc1-target");
    assert.equal(app.sent[0].withdraw.amount, 5);
  } finally { await app.close(); }
});

test("Send: a Lightning destination shows the Lightning wording before its review", async () => {
  const app = await harness({ passWarnings: false, lightning: { available: true } });
  try {
    await app.search("lntbs1amountless");
    assert.match(app.typedRow()?.textContent ?? "", /Lightning/);
    await app.enter();
    assert.match(app.host.textContent, /You’re leaving the private pool/);
    assert.match(app.host.textContent, /For Lightning, the payout service can see the amount and destination\./);
    assert.match(app.host.textContent, /To an invoice or name@domain\. Routing fee shown before you pay\./);
    assert.doesNotMatch(app.host.textContent, /publicly visible on-chain/);
    await app.click("Continue");
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a withdrawal tried again, or kept from before, skips the page before its review", async () => {
  const withdrawals = { available: true, isAddress: async value => value === "bc1-target" };
  let app = await harness({ passWarnings: false, withdrawals, start: { address: "bc1-target", amount: 5, retried: true } });
  try {
    assert.doesNotMatch(app.host.textContent, /Continue/);
    assert.ok(app.button("Slide to withdraw"), "straight to the review");
    assert.match(app.host.textContent, /You’re leaving the private pool\. Bitcoin withdrawals make the payout amount/, "the review says it in a line, the page skipped");
    assert.equal(app.yielding(), true, "the header gives way as far as the review and its note need");
  } finally { await app.close(); }
  // Opened with a new destination (a link), it shows the page.
  app = await harness({ passWarnings: false, withdrawals, start: { address: "bc1-target" } });
  try {
    assert.ok(app.button("Continue"));
  } finally { await app.close(); }
  // A draft kept past the page reopens on its review when a failure's
  // Review payments gives it back; a plain opening starts afresh.
  const draft = { current: null };
  app = await harness({ passWarnings: false, withdrawals, draft });
  try {
    await app.search("bc1-target"); await app.enter();
    assert.equal(draft.current, null, "not kept while the page shows");
    await app.click("Continue"); await app.amountKey("4");
  } finally { await app.close(); }
  assert.ok(draft.current, "kept once continued");
  const kept = draft.current;
  app = await harness({ passWarnings: false, withdrawals, draft });
  try {
    assert.ok(app.button("Onboard someone new"), "a plain opening is Send to");
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
  draft.current = kept;
  app = await harness({ passWarnings: false, withdrawals, draft, start: { draft: true } });
  try {
    assert.ok(!app.button("Continue"));
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a destination of a rail the network does not pay out to is refused by name", async () => {
  let app = await harness({ withdrawals: { available: true, isAddress: async () => false } });
  try {
    await app.search("lnbc1" + "q".repeat(90)); await app.enter();
    assert.match(app.host.textContent, /This network does not pay out over Lightning/);
  } finally { await app.close(); }
  app = await harness({ lightning: { available: true }, withdrawals: { available: false, isAddress: async value => value === "bc1-target" } });
  try {
    await app.search("bc1-target"); await app.enter();
    assert.match(app.host.textContent, /This network does not pay out to Bitcoin addresses/);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Contact, Scan and Gift take the amount typed after the recipient", async () => {
  for (const method of ["Contact", "Scan", "Gift"]) {
    const app = await harness();
    try {
      if (method === "Contact") await app.pay("Alice");
      if (method === "Scan") { await app.choose("Scan"); await app.scan("alice"); }
      if (method === "Gift") await app.choose("Gift");
      await app.amountKey("7");
      assert.equal(app.sent.length, 0);
      if (method === "Gift") {
        assert.deepEqual(app.gifts, []);
        await app.click("Slide to fund gift");
        assert.deepEqual(app.gifts, [7]);
        assert.ok(app.button("Close gift"));
        assert.ok(!app.button("7"), "the gift page has no keypad");
      } else {
        await app.click("Slide to send");
        assert.equal(app.sent[0].amount, 7);
      }
    } finally { await app.close(); }
  }
});

test("Send: Send to multiple recipients sits at Send to's foot, and opens its page with two tabs", async () => {
  const closeRef = { current: null };
  let app = await harness({ props: { closeRef } });
  try {
    assert.ok(app.button("Send to multiple recipients"), "below the contacts");
    await app.search("ali");
    assert.ok(!app.button("Send to multiple recipients"), "not offered while a filter is typed");
    await app.search("");
    await app.many();
    assert.deepEqual(app.tabs(), ["Contacts", "Addresses"]);
    assert.ok(!app.button("Scan"), "scanning is for one recipient");
    assert.ok(!app.button("Close multiple recipients"), "the frame's × closes it");
    assert.equal(app.continueButton().textContent, "Continue with 0");
    assert.ok(app.continueButton().disabled);
    assert.equal(app.isFull(), true, "the page has the balance header's room");
    await app.settle(() => closeRef.current());
    assert.ok(app.button("Onboard someone new"), "the frame's × steps back to Send to");
  } finally { await app.close(); }
  app = await harness({ props: { onTipList: () => {} }, names: batchNames({}) });
  try {
    await app.many();
    assert.deepEqual(app.tabs(), ["Contacts", "Addresses"], "no tab of its own for X handles");
    assert.ok(app.button("Close multiple recipients"), "without the frame's ×, its own");
    await app.click("Close multiple recipients");
    assert.ok(app.button("Onboard someone new"));
  } finally { await app.close(); }
});

test("Send: the Contacts tab filters and chooses contacts as chips, and Continue reviews them with an amount box each", async () => {
  const book = bookOf("bob", "cara", "dan");
  const app = await harness({ book, names: batchNames({}), props: { tipped: ["carol"] }, faucet: { request: "faucet-request", mailbox: "mailbox-of-faucet-request" }, parseRequest: async value => invoice(value) });
  try {
    await app.many();
    assert.equal(app.manyField().getAttribute("aria-label"), "Contacts to pay");
    assert.equal(app.manyField().placeholder, "Find a contact");
    assert.ok(!app.button("Choose Faucet"), "the faucet is not listed among the contacts");
    assert.ok(!app.button("Choose @carol"), "no handles without a tip list");
    await app.manyType("ca");
    assert.ok(app.button("Choose Cara") && !app.button("Choose Bob"), "the box filters the contacts");
    await app.click("Choose Cara");
    assert.deepEqual(app.chips(), ["Cara"]);
    assert.equal(app.manyField().value, "", "a contact chosen clears the filter");
    assert.equal(app.button("Choose Cara").getAttribute("aria-pressed"), "true", "a chosen row is marked");
    await app.click("Choose Bob"); await app.click("Choose Dan");
    await app.click("Choose Dan");
    assert.deepEqual(app.chips(), ["Cara", "Bob"], "a tap on a chosen row drops it");
    await app.click("Choose Dan");
    await app.manyKey("Backspace");
    assert.deepEqual(app.chips(), ["Cara", "Bob"], "Backspace in the empty box drops the last chip");
    await app.click("Remove Cara");
    await app.click("Choose Cara");
    assert.equal(app.continueButton().textContent, "Continue with 2");
    await app.manyContinue();
    assert.ok(app.amountBox("Bob") && app.amountBox("Cara"), "each listed on the review with its own box");
    assert.ok(!app.host.querySelector('[aria-label="Number pad"]'));
    assert.ok(!app.button("Tell Cara it was me"), "no switch of each contact's own");
    const tell = app.button("Tell recipients it was me");
    assert.equal(tell.getAttribute("aria-pressed"), "false", "one switch, off by default");
    await app.typeAmountFor("Bob", "2");
    await app.typeAmountFor("Cara", "3");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount, tell }) => [address, amount, tell]), [["bob", 2, false], ["cara", 3, false]]);
    assert.ok(app.sent[0].batch.every((p) => p.reviewed.disclosure.tell === null), "nobody told while it is off");
  } finally { await app.close(); }
});

test("Send: the review of a list's one switch tells every contact that can be told", async () => {
  const book = bookOf("bob", "cara");
  book.contacts[1] = { ...book.contacts[1], pending: true };
  const app = await harness({ book, parseRequest: async value => invoice(value) });
  try {
    await app.payContacts("Bob", "Cara");
    await app.typeAmountFor("Bob", "2");
    await app.typeAmountFor("Cara", "3");
    await app.click("Tell recipients it was me");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, tell, reviewed }) => [address, tell, reviewed.disclosure.tell]),
      [["bob", true, book.contacts[0].id], ["cara", false, null]], "a contact that cannot be told yet is not");
  } finally { await app.close(); }
});

test("Send: with no contact that can be told, the review of a list offers no Tell switch", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.payMany("bob", "cara");
    assert.ok(!app.button("Tell recipients it was me"), "addresses are never told");
  } finally { await app.close(); }
});

test("Send: Multiple amounts stay in whole sats and show an estimated USD equivalent", async () => {
  const app = await harness({ props: { price: 100_000 }, parseRequest: async value => invoice(value) });
  try {
    await app.payMany("bob", "cara");
    assert.match(app.amountBox("bob…bob").parentElement.textContent, /₿/);
    assert.equal(app.host.querySelector('[role="radiogroup"][aria-label="Currency"]'), null, "the review has no currency switch");
    assert.equal(app.amountBox("bob…bob").getAttribute("inputmode"), "numeric");
    assert.equal(app.amountBox("cara…cara").getAttribute("inputmode"), "numeric");
    await app.typeAmountFor("bob…bob", "30");
    await app.typeAmountFor("cara…cara", "5.5");
    assert.equal(app.amountBox("cara…cara").value, "", "fractional sats are rejected");
    await app.typeAmountFor("cara…cara", "50");
    // At $100,000 a bitcoin, a cent is 10 sats.
    assert.match(app.amountBox("bob…bob").closest("li").textContent, /\$0\.03/);
    assert.match(app.amountBox("cara…cara").closest("li").textContent, /\$0\.05/);
    assert.match(app.host.textContent, /Total₿ 80/);
    assert.deepEqual(["bob…bob", "cara…cara"].map((name) => app.amountBox(name).value), ["30", "50"]);
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ amount }) => amount), [30, 50]);
  } finally { await app.close(); }
});

test("Send: the Addresses tab reads each entry into a chip, refuses what a batch cannot pay, and switching tab clears it", async () => {
  const app = await harness({
    names: batchNames({}),
    props: { onTipList: () => {} },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { available: true },
    parseRequest: async value => {
      if (value === "fixed") return { ...invoice("fixed"), amount: 7 };
      if (["bob", "cara"].includes(value)) return invoice(value);
      throw new Error("Not a payment request");
    },
  });
  try {
    await app.many("Addresses");
    await app.manyPaste("bob\nbc1-target, nope @dave cara");
    assert.deepEqual(app.chips(), ["bob…bob", "cara…cara"], "each entry that reads is a chip");
    const alert = app.host.querySelector('ul[role="alert"]');
    assert.ok(alert.className.includes("text-center"));
    assert.deepEqual([...alert.querySelectorAll("li")].map(row => row.textContent), [
      "bc1-target: A withdrawal is made on its own",
      "nope: Use a Glass payment request",
      "@dave: A tip is made on its own",
    ]);
    await app.manyType("bob ");
    assert.match(app.host.textContent, /bob: Duplicate recipient/);
    await app.manyType("fixed");
    assert.deepEqual(app.chips(), ["bob…bob", "cara…cara"], "an entry still being typed is no chip");
    assert.equal(app.continueButton().textContent, "Continue with 3", "but counts, as Continue reads it first");
    await app.manyKey("Enter");
    assert.equal(app.continueButton().textContent, "Continue with 3");
    // Another tab drops what this one collected.
    await app.tab("Contacts");
    assert.deepEqual(app.chips(), []);
    assert.equal(app.host.querySelector('ul[role="alert"]'), null);
    await app.click("Choose Alice");
    await app.tab("Addresses");
    assert.deepEqual(app.chips(), [], "nothing is carried from tab to tab");
    await app.manyPaste("fixed\n");
    // An entry left in the box that does not read stays, with why.
    await app.manyType("nope");
    await app.manyContinue();
    assert.match(app.host.textContent, /nope: Use a Glass payment request/);
    assert.deepEqual(app.chips(), ["fixed…fixed"], "Continue goes no further");
    // The last entry typed in full, with no separator after it.
    await app.manyType("bob");
    assert.deepEqual(app.chips(), ["fixed…fixed"]);
    await app.manyContinue();
    assert.equal(app.host.querySelector('output[aria-label="Amount for fixed…fixed"]').textContent, "₿ 7", "a request's own amount is kept");
    assert.ok(app.button("Slide to send 2 payments").disabled);
    await app.typeAmountFor("bob…bob", "4");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["fixed", 7], ["bob", 4]]);
    assert.equal(app.sent[0].tips, undefined, "addresses are sent on their own");
  } finally { await app.close(); }
});

test("Send: an address typed while Continue reads the last entry is not left behind", async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const app = await harness({
    parseRequest: async value => {
      if (value === "slow") await gate;
      if (["slow", "bob", "cara"].includes(value)) return invoice(value);
      throw new Error("Not a payment request");
    },
  });
  try {
    await app.many("Addresses");
    await app.manyPaste("bob\n");
    await app.manyType("slow");
    await app.manyContinue();
    // While "slow" reads, another address is typed, then one finished.
    await app.manyType("cara");
    await app.settle(() => release());
    assert.equal(app.amountBox("bob…bob"), null, "the review does not open over what was typed");
    assert.deepEqual(app.chips(), ["bob…bob", "slow…slow"]);
    assert.equal(app.continueButton().textContent, "Continue with 3", "the address typed counts");
    await app.manyContinue();
    assert.ok(app.amountBox("cara…cara"), "and Continue pressed again lists it");
    assert.ok(app.amountBox("slow…slow"));
  } finally { await app.close(); }
});

test("Send: the frame's × steps back from the review to Send to multiple recipients, chips and amounts kept", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob" };
  const closeRef = { current: null };
  const app = await harness({ props: { closeRef }, book: { contacts: [alice, bob], introductions: [] }, parseRequest: async value => invoice(value) });
  try {
    await app.payContacts("Alice", "Bob");
    assert.ok(app.amountBox("Alice") && app.amountBox("Bob"), "both listed on the review");
    await app.typeAmountFor("Alice", "2");
    await app.typeAmountFor("Bob", "3");
    await app.settle(() => closeRef.current());
    assert.deepEqual(app.chips(), ["Alice", "Bob"], "back on the page, the chips kept");
    assert.equal(app.button("Choose Alice").getAttribute("aria-pressed"), "true");
    await app.manyContinue();
    assert.equal(app.amountBox("Alice").value, "2", "a payee listed before keeps its amount");
    await app.settle(() => closeRef.current());
    await app.click("Remove Bob");
    await app.manyContinue();
    assert.ok(!app.amountBox("Bob"), "a chip removed leaves the review");
    await app.click("Slide to send");
    assert.deepEqual([app.sent[0].address, app.sent[0].amount], ["alice", 2]);
  } finally { await app.close(); }
});

test("Send: Multiple sorts contacts, starter X handles and past tip recipients together and offers a new typed handle", async () => {
  const names = batchNames({});
  const app = await harness({
    names,
    book: bookOf("zora", "alba", "mira"),
    props: {
      onTipList: () => {},
      recents: [{ handle: "alexa" }, { handle: "carol" }],
      tipped: ["yves", "carol", "LIAMEAGEN"],
    },
  });
  const rows = () => [...app.host.querySelectorAll('ul[aria-label="Recipients"] button')];
  const labels = () => rows().map((button) => button.getAttribute("aria-label"));
  try {
    await app.many();
    assert.equal(app.manyField().getAttribute("aria-label"), "Contact or X @handle");
    assert.equal(app.manyField().placeholder, "Contact or X @handle");
    assert.deepEqual(labels(), [
      "Choose Alba", "Choose @alexa", "Choose @carol", "Choose @liameagen", "Choose @lucidLuckyLee",
      "Choose Mira", "Choose @robin_linus", "Choose @therealyingtong", "Choose @yves", "Choose Zora",
    ]);
    for (const button of rows()) {
      const mark = button.querySelector(".wallet-x-recipient-mark");
      assert.equal(mark?.getAttribute("aria-hidden") ?? null, button.getAttribute("aria-label").startsWith("Choose @") ? "true" : null);
    }
    await app.manyType("AL");
    assert.deepEqual(labels(), ["Choose Alba", "Choose @alexa", "Choose @therealyingtong"], "typing filters both kinds together");
    await app.manyType("@carol");
    assert.deepEqual(labels(), ["Choose @carol"], "a remembered handle appears once");
    await app.manyType("@LIAMEAGEN");
    assert.deepEqual(labels(), ["Choose @liameagen"], "a starter this wallet has also tipped appears once");
    await app.manyType("@Zed_9");
    assert.deepEqual(labels(), ["Choose @zed_9"], "a handle typed that is not listed is offered");
    await app.manyKey("Enter");
    assert.deepEqual(app.chips(), ["@zed_9"], "Enter adds it as a chip");
    assert.equal(app.manyField().value, "");
    await app.manyType("@not a handle");
    assert.ok(!app.button("Choose @not a handle"));
    await app.manyType("");
    await app.click("Choose @carol");
    await app.click("Choose @lucidLuckyLee");
    assert.deepEqual(app.chips(), ["@zed_9", "@carol", "@lucidLuckyLee"]);
    assert.deepEqual(names.calls, [["loadTipBatch"]], "nothing is asked of the tip service until Continue");
  } finally { await app.close(); }
});

test("Send: contacts and handles go on one review, the contacts paid first and the handles as one tip list", async () => {
  const names = batchNames({
    carol: { registered: true, handle: "carol", address: "a".repeat(64), name: "Carol" },
    dave: { registered: false, handle: "dave" },
  });
  const bob = { ...alice, id: 2, name: "Bob", card: "bob" };
  const app = await harness({ names, book: { contacts: [alice, bob], introductions: [] }, props: { onTipList: () => {} }, parseRequest: async value => invoice(value) });
  try {
    await app.many();
    await app.click("Choose Alice");
    await app.manyType("@carol"); await app.manyKey("Enter");
    await app.manyType("@dave"); await app.manyKey("Enter");
    await app.manyContinue();
    assert.deepEqual(names.calls.filter(([call]) => call !== "loadTipBatch").map(([call, handle]) => [call, handle]),
      [["resolve", "carol"], ["resolve", "dave"], ["batchLimits", undefined]], "each route is read at Continue");
    assert.ok(app.amountBox("Alice") && app.amountBox("@carol") && app.amountBox("@dave"));
    assert.match(app.host.textContent, /Carol · Tip on X · Direct/);
    assert.match(app.host.textContent, /Tip on X · Claimable/);
    const escrowNote = /Held in escrow\. You can take it back from Activity until it’s claimed\./;
    assert.match(app.amountBox("@dave").closest("li").textContent, escrowNote);
    for (const payee of ["Alice", "@carol"]) {
      assert.doesNotMatch(app.amountBox(payee).closest("li").textContent, escrowNote);
    }
    await app.typeAmountFor("Alice", "5");
    await app.typeAmountFor("@carol", "3");
    assert.ok(app.button("Slide to send 3 payments").disabled, "every payee needs an amount");
    await app.typeAmountFor("@dave", "4");
    assert.match(app.host.textContent, /Total₿ 12/);
    await app.click("Tell recipients it was me");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 1, "one slide, one handoff");
    const [sent] = app.sent;
    assert.deepEqual([sent.address, sent.amount, sent.tell, sent.reviewed.disclosure.tell], ["alice", 5, true, alice.id], "the contact paid as one payment, told");
    assert.deepEqual(JSON.parse(JSON.stringify(sent.tips.recipients)), [
      { handle: "carol", route: "registered", address: "a".repeat(64), name: "Carol", amount: 3 },
      { handle: "dave", route: "escrow", address: null, name: "", amount: 4 },
    ], "each handle with its own amount, on the route confirmed");
    assert.equal(sent.tips.view, SEND_VIEW);
  } finally { await app.close(); }
});

test("Send: handles alone on the review are only a tip list", async () => {
  const names = batchNames({ carol: { registered: false, handle: "carol" } });
  const app = await harness({ names, props: { onTipList: () => {}, tipped: ["unread_mock"] } });
  try {
    await app.many();
    await app.click("Choose @unread_mock");
    await app.manyType("@carol"); await app.manyKey("Enter");
    await app.manyContinue();
    assert.match(app.host.textContent, /The tip service cannot be reached/, "a handle the tip service cannot read stays on the page");
    await app.click("Remove @unread_mock");
    await app.manyContinue();
    assert.ok(!app.button("Tell recipients it was me"), "a handle is never told");
    await app.typeAmountFor("@carol", "6");
    await app.click("Slide to send");
    assert.equal(app.sent[0].batch, undefined);
    assert.equal(app.sent[0].address, undefined);
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0].tips.recipients)), [{ handle: "carol", route: "escrow", address: null, name: "", amount: 6 }]);
  } finally { await app.close(); }
});

test("Send: handles are refused at Continue while a saved tip list is still to send, which the page offers", async () => {
  const names = batchNames({ carol: { registered: false, handle: "carol" } }, { saved: true });
  const opened = [];
  const app = await harness({ names, props: { onTipList: () => opened.push(true) } });
  try {
    await app.many();
    assert.match(app.host.textContent, /A tip list has not been sent yet/);
    await app.click("Open tip list");
    assert.equal(opened.length, 1);
    await app.manyType("@carol"); await app.manyKey("Enter");
    await app.manyContinue();
    assert.match(app.host.textContent, /A tip list saved earlier has not been sent/);
    assert.ok(app.manyField(), "still on the page");
    assert.ok(!names.calls.some(([call]) => call === "resolve"), "no route is read");
  } finally { await app.close(); }
});

test("Send: a handle X has no account for is refused at Continue", async () => {
  const names = batchNames({ ghost: { registered: false, handle: "ghost" } });
  names.profile = async () => ({ state: "missing", handle: "ghost" });
  const app = await harness({ names, props: { onTipList: () => {} } });
  try {
    await app.many();
    await app.manyType("@ghost"); await app.manyKey("Enter");
    await app.manyContinue();
    assert.match(app.host.textContent, /No X account called @ghost/);
    assert.ok(app.manyField());
  } finally { await app.close(); }
});

test("Send: more claimable tips than the wallet has room for hold the slide", async () => {
  const names = batchNames({ carol: { registered: false, handle: "carol" }, dave: { registered: false, handle: "dave" } }, { escrows: 1 });
  const app = await harness({ names, props: { onTipList: () => {} } });
  try {
    await app.many();
    await app.manyType("@carol"); await app.manyKey("Enter");
    await app.manyType("@dave"); await app.manyKey("Enter");
    await app.manyContinue();
    await app.typeAmountFor("@carol", "1");
    await app.typeAmountFor("@dave", "1");
    assert.match(app.host.textContent, /This wallet has room for 1 more claimable tips/);
    assert.ok(app.button("Slide to send 2 payments").disabled);
    await app.click("Remove the tip to @dave");
    await app.click("Slide to send");
    assert.equal(app.sent[0].tips.recipients.length, 1);
  } finally { await app.close(); }
});

test("Send: the frame's × keeps the handles and their amounts on the way back to the page", async () => {
  const names = batchNames({ carol: { registered: false, handle: "carol" } });
  const closeRef = { current: null };
  const app = await harness({ names, props: { closeRef, onTipList: () => {} }, parseRequest: async value => invoice(value) });
  try {
    await app.many();
    await app.click("Choose Alice");
    await app.manyType("@carol"); await app.manyKey("Enter");
    await app.manyContinue();
    await app.typeAmountFor("@carol", "8");
    await app.settle(() => closeRef.current());
    assert.deepEqual(app.chips(), ["Alice", "@carol"]);
    await app.manyContinue();
    assert.equal(app.amountBox("@carol").value, "8");
  } finally { await app.close(); }
});

test("Send: a restored withdrawal keeps its address and amount when the bridge cannot be reached", async () => {
  const draft = { current: null };
  let reachable = true;
  const options = { draft, start: { draft: true }, withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: async () => {
    if (!reachable) throw new Error("Bridge unavailable");
    return bridge;
  } } };
  const first = await harness(options);
  try {
    await first.type("bc1-target"); await first.amountKey("5");
  } finally { await first.close(); }
  reachable = false;
  const failed = await harness(options);
  try {
    assert.match(failed.host.textContent, /Bridge unavailable/);
    assert.equal(Boolean(failed.button("Slide to withdraw")), false, "an unchecked withdrawal cannot be confirmed");
    const saved = failed.draft.current?.list[failed.draft.current.at];
    assert.equal(saved?.address, "bc1-target", "one failed bridge read does not discard the payee");
    assert.equal(saved?.amount, 5, "or its amount");
  } finally { await failed.close(); }
  reachable = true;
  const app = await harness(options);
  try {
    assert.ok(app.button("Slide to withdraw"), "the next open reads the same withdrawal again");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0]?.withdraw?.to, "bc1-target");
    assert.equal(app.sent[0]?.withdraw?.amount, 5);
  } finally { await app.close(); }
});

test("Send: no withdrawal starts outside the window the bridge or the Lightning payout service names", async () => {
  let app = await harness({ start: { address: "bc1-target" }, withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: async () => ({ ...bridge, opens: "2999-01-01" }) } });
  try {
    assert.match(app.host.textContent, /Withdrawals open 1 January 2999/);
    assert.ok(!app.button("Slide to withdraw"), "nothing to confirm");
  } finally { await app.close(); }
  app = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true, terms: async () => ({ ...payoutTerms, opens: "1999-12-01", closes: "2000-01-01" }) } });
  try {
    assert.match(app.host.textContent, /Withdrawals closed on 1 January 2000/);
    assert.ok(!app.button("Slide to withdraw"), "nothing to confirm");
  } finally { await app.close(); }
  // Within the window, as without one: the review as ever.
  app = await harness({ start: { address: "bc1-target" }, withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: async () => ({ ...bridge, opens: "2000-01-01", closes: "2999-12-31" }) } });
  try {
    assert.doesNotMatch(app.host.textContent, /Withdrawals (open|closed)/);
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a background refusal before navigation keeps the payment on the pad without reporting Sent", async () => {
  const completion = deferred();
  let retryAccepted = false;
  const app = await harness({ onSend: (_payment, onRejected) => {
    if (!retryAccepted) completion.promise.then(reason => onRejected?.(reason));
    return { accepted: true };
  } });
  try {
    await app.pay("Alice"); await app.amountKey("5"); await app.click("Slide to send");
    assert.equal(app.button("Slide to send").getAttribute("data-confirmed-label"), "Sending");
    await app.click("Slide to send");
    assert.equal(app.sent.length, 1, "an accepted in-flight task prevents another submission");
    await app.settle(() => completion.resolve("Payment was not made"));
    assert.ok(app.button("Slide to send"), "a refused send remains available to retry");
    assert.ok(app.draft.current, "a refusal does not consume the draft");
    assert.match(app.host.textContent, /Payment was not made/);
    await app.finishNavigation();
    assert.equal(app.done(), 0);
    retryAccepted = true;
    await app.click("Slide to send"); await app.finishNavigation();
    assert.equal(app.sent.length, 2);
    assert.equal(app.done(), 1, "an accepted retry can complete the flow");
  } finally { await app.close(); completion.resolve("Payment was not made"); }
});

for (const kind of ["ordinary payment", "batch", "withdrawal"]) {
  test(`Send: handing off a pending ${kind} returns to Activity promptly without reporting Sent`, async () => {
    const completion = deferred();
    let finished = false;
    const app = await harness({
      onSend: (_payment, onRejected) => {
        completion.promise.then(reason => { finished = true; if (reason) onRejected?.(reason); });
        return { accepted: true };
      },
      withdrawals: { available: kind === "withdrawal", isAddress: async value => value === "bc1-target" },
    });
    try {
      if (kind === "withdrawal") await app.type("bc1-target");
      else if (kind === "batch") await app.payMany("alice", "original");
      else await app.pay("Alice");
      if (kind === "batch") {
        await app.typeAmountFor("Alice", "2"); await app.typeAmountFor("original…original", "3");
      } else await app.amountKey("5");
      const label = kind === "withdrawal" ? "Slide to withdraw" : kind === "batch" ? "Slide to send 2 payments" : "Slide to send";
      await app.click(label);
      assert.equal(app.sent.length, 1);
      assert.equal(app.button(label).getAttribute("data-confirmed-label"), "Sending", "handoff does not yet establish that a payment was made");
      await app.click(label);
      assert.equal(app.sent.length, 1, "an accepted in-flight task cannot be submitted twice");
      await app.finishNavigation();
      assert.equal(app.done(), 1, "the 450 ms handoff transition does not wait for the payment or bridge");
      assert.equal(finished, false, "the sender continues its task in the background");
      await app.settle(() => completion.resolve("Background payment failure"));
      assert.doesNotMatch(app.host.textContent, /Background payment failure/, "a late outcome belongs to Activity after the handoff closes");
      assert.equal(app.done(), 1);
    } finally { await app.close(); completion.resolve(undefined); }
  });
}

test("Send: a rejected handoff shows its reason on the pad without consuming the payment", async () => {
  const reason = "Wallet changed; retry with the current wallet";
  const app = await harness({ onSend: () => ({ accepted: false, reason }) });
  try {
    await app.pay("Alice"); await app.amountKey("5"); await app.click("Slide to send");
    assert.match(app.host.textContent, /Wallet changed; retry with the current wallet/);
    assert.ok(app.button("Slide to send"));
    assert.ok(app.draft.current, "a payment known not to have been made stays available to correct");
    await app.finishNavigation();
    assert.equal(app.done(), 0, "a known refusal must not be reported as Sent or close the pad");
  } finally { await app.close(); }
});

test("Send: a slide confirms one frozen intent, the same again for nothing changed, a new one for new terms", async () => {
  const app = await harness({ onSend: () => ({ accepted: false, reason: "Could not send payment" }) });
  try {
    await app.pay("Alice"); await app.amountKey("5"); await app.click("Slide to send");
    const [first] = app.sent.map((p) => p.reviewed);
    assert.ok(Object.isFrozen(first) && Object.isFrozen(first.disclosure));
    assert.deepEqual({ to: first.to, amount: first.amount, disclosure: { ...first.disclosure }, view: first.view }, { to: "alice", amount: 5, disclosure: { tell: null, attach: false }, view: SEND_VIEW });
    // Refused unmade: the same review slid again is the same intent.
    await app.click("Slide to send");
    assert.equal(app.sent[1].reviewed, first, "the same object, under the same id");
    // Another amount, or another disclosure, is another review.
    await app.amountKey("Delete"); await app.amountKey("6"); await app.click("Slide to send");
    assert.notEqual(app.sent[2].reviewed.id, first.id);
    assert.equal(app.sent[2].reviewed.amount, 6);
    await app.click("Tell Alice it was me"); await app.click("Slide to send");
    assert.equal(app.sent[3].reviewed.disclosure.tell, 1, "Tell on: Alice is told");
    assert.notEqual(app.sent[3].reviewed.id, app.sent[2].reviewed.id);
  } finally { await app.close(); }
});

test("Send: after a refused disclosure every payee of a batch is decided again before any slide", async () => {
  const answers = [];
  const recipient = (text) => new Promise((resolve) => answers.push({ text, resolve }));
  let rejectSlide;
  const app = await harness({ book: bookOf("first", "second"), parseRequest: async (value) => invoice(value), recipient, onSend: (_payment, onRejected) => { rejectSlide = onRejected; return { accepted: true }; } });
  const answerAll = () => app.settle(() => { for (const a of answers.splice(0)) a.resolve({ payee: null, attribution: null, attachable: false, view: SEND_VIEW }); });
  try {
    await app.payContacts("First", "Second"); await answerAll();
    await app.typeAmountFor("first…first", "2"); await app.typeAmountFor("second…second", "3");
    await app.click("Slide to send 2 payments");
    assert.equal(app.sent.length, 1);
    await app.settle(() => rejectSlide({ reason: "Who is told or whether your card goes has changed; nothing was sent", disclosureChanged: true }));
    assert.equal(answers.length, 2, "both payees are asked of the wallet again");
    await app.click("Slide to send 2 payments");
    assert.equal(app.sent.length, 1, "no slide while any payee is undecided");
    // One answers: still no slide.
    await app.settle(() => answers.shift().resolve({ payee: null, attribution: null, attachable: false, view: SEND_VIEW }));
    await app.click("Slide to send 2 payments");
    assert.equal(app.sent.length, 1, "nor while one of them is");
    await answerAll();
    await app.click("Slide to send 2 payments");
    assert.equal(app.sent.length, 2, "every payee decided afresh: the batch can go");
  } finally { await app.close(); }
});

// A payee listed with no one to tell, whom the wallet attributes to a
// contact when it decides again after a refusal, is told only once the
// review's one switch is turned on for it.
test("Send: a listed payee decided again after a refusal is told only once the switch is turned on", async () => {
  const strangers = { payee: null, attribution: null, attachable: false, view: SEND_VIEW };
  const toAlice = { payee: { contact: 1, name: "Alice" }, attribution: { contact: 1, name: "Alice" }, attachable: false, view: SEND_VIEW };
  let shop = strangers;
  let rejectSlide;
  const app = await harness({
    book: bookOf("shop", "other"),
    parseRequest: async (value) => invoice(value),
    recipient: async (text) => (text === "shop" ? shop : strangers),
    onSend: (_payment, onRejected) => { rejectSlide = onRejected; return { accepted: true }; },
  });
  // Each payee's frozen disclosure, and whether it is told as App reads it.
  const frozen = (n) => JSON.stringify(app.sent[n].batch.map((p) => [p.address, p.reviewed.disclosure, p.tell]));
  try {
    await app.payContacts("Shop", "Other");
    await app.typeAmountFor("shop…shop", "2"); await app.typeAmountFor("other…other", "3");
    assert.ok(!app.button("Tell recipients it was me"), "listed with no one to tell");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(0), '[["shop",{"tell":null,"attach":false},false],["other",{"tell":null,"attach":false},false]]');
    shop = toAlice;
    await app.settle(() => rejectSlide({ reason: "Who is told or whether your card goes has changed; nothing was sent", disclosureChanged: true }));
    assert.ok(app.amountBox("Alice"), "decided again: the shop's request is now Alice's");
    assert.equal(app.button("Tell recipients it was me").getAttribute("aria-pressed"), "false", "the switch shows, off");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(1), '[["shop",{"tell":null,"attach":false},false],["other",{"tell":null,"attach":false},false]]', "left off: anonymous");
    await app.settle(() => rejectSlide({ reason: "Could not send payment" }));
    await app.click("Tell recipients it was me");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(2), '[["shop",{"tell":1,"attach":false},true],["other",{"tell":null,"attach":false},false]]', "turned on: Alice is told, the address is not");
  } finally { await app.close(); }
});

for (const delayed of [false, true]) {
  for (const all of [false, true]) {
    test(`Send: a ${delayed ? "background" : "synchronous"} queued-row refusal reconciles ${all ? "an emptied list" : "a list"} immediately`, async () => {
      const reason = "A queued payment was removed. Nothing was sent.";
      const list = ["alice", "original", "third"].map((address, i) => ({
        id: i + 1, address, amount: i + 2, recipient: invoice(address), queued: `q-${i}`, kept: true, intent: {}, pasted: true,
      }));
      const removedQueued = all ? ["q-0", "q-1", "q-2"] : ["q-0"];
      let reject, attempts = 0;
      const app = await harness({ start: { draft: true }, draft: { current: { list, at: 0, many: true } }, parseRequest: async value => invoice(value), onSend: (_payment, onRejected) => {
        if (++attempts > 1) return { accepted: true };
        reject = onRejected;
        return delayed ? { accepted: true } : { accepted: false, reason, removedQueued };
      } });
      try {
        await app.click("Slide to send 3 payments");
        if (delayed) await app.settle(() => reject({ reason, removedQueued }));
        assert.equal(Boolean(app.amountBox("Alice") || app.host.querySelector('output[aria-label="Amount for Alice"]')), false, "the removed payee leaves the list");
        await app.finishNavigation();
        assert.equal(app.done(), 0, "a refused batch stays available to correct");
        if (all) {
          assert.ok(app.button("Onboard someone new"), "back on Send to");
          assert.equal(Boolean(app.button("Slide to send")), false);
          assert.equal(app.draft.current, null);
        } else {
          assert.match(app.host.textContent, /A queued payment was removed\. Nothing was sent\./);
          assert.equal(app.amountBox("original…original").value, "3", "the others stay as they were");
          await app.click("Slide to send 2 payments");
          assert.deepEqual(Array.from(app.sent[1].batch, ({ address, amount }) => ({ address, amount })), [{ address: "original", amount: 3 }, { address: "third", amount: 4 }]);
        }
      } finally { await app.close(); }
    });
  }
}

for (const acknowledgement of [undefined, true]) {
  test(`Send: ${acknowledgement === undefined ? "an absent" : "a boolean"} acknowledgement cannot claim a payment was accepted`, async () => {
    const app = await harness({ onSend: () => acknowledgement });
    try {
      await app.pay("Alice"); await app.amountKey("5"); await app.click("Slide to send");
      assert.ok(app.draft.current, "handoff requires an explicit acceptance result");
      await app.finishNavigation();
      assert.equal(app.done(), 0);
    } finally { await app.close(); }
  });
}

test("Send: choosing a replacement payee on the first step detaches the original queue ID", async () => {
  const app = await harness({ start: { address: "original", amount: 5, queued: "q-original" }, parseRequest: async value => {
    if (value === "original") throw new Error("Old request unavailable");
    return invoice(value);
  } });
  try {
    await app.pay("Alice");
    await app.amountKey("Delete"); await app.amountKey("3"); await app.click("Slide to send");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].address, "alice");
    assert.equal(app.sent[0].queued, undefined, "paying the replacement cannot complete the old queued intent");
  } finally { await app.close(); }
});

test("Send: a key the balance does not cover is refused beside the review's close, outside the payee list", async () => {
  const app = await harness();
  try {
    await app.pay("Alice");
    await app.amountKey("9"); await app.amountKey("9"); await app.amountKey("9");
    const alert = [...app.host.querySelectorAll('[role="alert"]')].find(el => el.textContent === "Only ₿ 100 available");
    assert.ok(alert, "the refusal shows, naming the most the pad takes");
    assert.equal(alert.closest(".send-review-receivers"), null, "outside the payee list, which is too short for it");
    assert.ok(alert.parentElement.parentElement.contains(app.button("Cancel the payment")), "in the row over the pad");
  } finally { await app.close(); }
});

test("Send: a QR with only whitespace leaves a message and a working scan retry", async () => {
  const app = await harness();
  try {
    await app.choose("Scan"); await app.scan("  \n\t ");
    assert.ok(app.button("Onboard someone new"), "the stopped scanner returns to recipient selection");
    assert.match(app.host.textContent, /request|address/i);
    await app.choose("Scan"); await app.scan("alice");
    assert.ok(app.button("Slide to send"), "the scanner can read a subsequent valid request");
  } finally { await app.close(); }
});

test("Send: camera denial shows site settings, retry and dismissal without another automatic request", async () => {
  const requests = [];
  const app = await harness({ getUserMedia: async ({ video }) => {
    requests.push(video?.facingMode?.ideal ?? video);
    throw Object.assign(new Error("Blocked"), { name: "NotAllowedError" });
  } });
  try {
    assert.deepEqual(requests, []);
    await app.choose("Scan");
    assert.deepEqual(requests, ["environment"], "the initial request runs once under StrictMode and denial does not fall back");
    const scanner = app.host.querySelector('[aria-label="QR scanner"]');
    assert.match(scanner.querySelector('[role="alert"]').textContent, /site's browser settings, then try again/i);
    await app.click("Try again");
    assert.deepEqual(requests, ["environment", "environment"], "retry makes one new request");
    assert.ok(scanner.querySelector('[role="alert"]'));
    await app.click("Dismiss");
    assert.ok(scanner.contains(app.button("Click to scan")));
    assert.equal(scanner.querySelector('[role="alert"]'), null);
    assert.ok(scanner.contains(app.button("Close scanner")));
    await app.click("Close scanner");
    assert.ok(!app.host.querySelector('[aria-label="QR scanner"]'));
    await app.choose("Scan");
    assert.equal(requests.length, 2, "reopening requires a tap");
    assert.ok(app.button("Click to scan"));
    await app.click("Click to scan");
    assert.deepEqual(requests, ["environment", "environment", "environment"]);
  } finally { await app.close(); }
});

test("Send: a missing environment camera falls back and closing stops a late stream", async () => {
  const request = deferred();
  const requests = [];
  let stopped = 0;
  const app = await harness({ getUserMedia: async ({ video, audio }) => {
    assert.equal(audio, false);
    requests.push(video?.facingMode?.ideal ?? video);
    if (video !== true) throw Object.assign(new Error("No environment-facing camera"), { name: "OverconstrainedError" });
    return request.promise;
  } });
  try {
    await app.choose("Scan");
    assert.deepEqual(requests, ["environment", true]);
    await app.click("Close scanner");
    await app.settle(() => request.resolve({ getTracks: () => [{ stop: () => { stopped++; } }] }));
    assert.equal(stopped, 1);
    assert.deepEqual(requests, ["environment", true]);
    assert.ok(!app.host.querySelector('[aria-label="QR scanner"]'));
  } finally { await app.close(); }
});

test("Send: a camera failure after closing Scan does not fall back", async () => {
  const request = deferred();
  let requests = 0;
  const app = await harness({ getUserMedia: () => {
    requests++;
    return request.promise;
  } });
  try {
    await app.choose("Scan");
    await app.click("Close scanner");
    await app.settle(() => request.reject(Object.assign(new Error("No environment-facing camera"), { name: "NotFoundError" })));
    assert.equal(requests, 1);
  } finally { await app.close(); }
});

test("Send: Gift swaps the action row and only opens the QR when funding succeeds", async () => {
  const funding = deferred();
  const app = await harness({ onGift: () => funding.promise });
  try {
    await app.choose("Gift");
    assert.equal(app.isFull(), false, "the header stays above the gift keypad");
    assert.equal(app.button("Slide to fund gift").disabled, true, "nothing to fund at zero");
    assert.ok(!app.host.querySelector('[role="alert"]'), "no refusal before an amount is asked for");
    await app.amountKey("5");
    assert.deepEqual(app.gifts, []);
    const canceled = app.button("Slide to fund gift");
    assert.ok(!app.button("Close gift").closest("footer"));
    assert.ok(!app.button("Send settings"));
    assert.equal(app.headerText(), "Amount to send in ₿: 5 · of ₿ 100 available");
    for (const label of ["Onboard someone new", "Scan", "Back"]) assert.ok(!app.button(label), label);
    await app.click("Close gift");
    assert.ok(app.button("Onboard someone new"), "back to Send to");
    await app.settle(() => canceled.release());
    assert.deepEqual(app.gifts, []);
    await app.choose("Gift");
    await app.amountKey("5");
    const slide = app.button("Slide to fund gift");
    await app.settle(() => {
      slide.click();
      slide.click();
    });
    assert.deepEqual(app.gifts, [5]);
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'), "the page stays while it funds");
    assert.equal(app.button("Close gift").disabled, true);
    assert.doesNotMatch(app.host.textContent, /Gift QR/);
    await app.settle(() => funding.resolve("https://wallet.test/#gift=test"));
    assert.match(app.host.textContent, /Gift QR for 5/);
    assert.equal(app.isFull(), true, "the Gift QR uses the space previously reserved for the balance");
    await app.click("Close gift");
    assert.ok(app.button("Onboard someone new"), "closing the QR returns to Send to");
    await app.pay("Alice"); await app.click("Slide to send");
    assert.equal(app.sent.length, 0, "the gift amount belongs only to that gift");
    await app.amountKey("3"); await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 3);
  } finally { await app.close(); }
});

test("Send: editing the amount renews the gift slide and funding errors stay on Onboard's page", async () => {
  const funding = deferred();
  const app = await harness({ onGift: () => funding.promise });
  try {
    await app.choose("Gift");
    await app.amountKey("5");
    const edited = app.button("Slide to fund gift");
    await app.amountKey("2");
    await app.settle(() => edited.release());
    assert.deepEqual(app.gifts, [], "a slide begun on the earlier amount funds nothing");
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [52]);
    await app.settle(() => funding.reject(new Error("Publisher unavailable")));
    assert.match(app.host.textContent, /Check Activity before trying again/);
    assert.doesNotMatch(app.host.textContent, /Gift QR/);
    assert.equal(app.headerText(), "Amount to send in ₿: 0 · of ₿ 100 available");
    assert.equal(app.button("Slide to fund gift").disabled, true, "a failed attempt does not keep a possibly committed amount ready to send again");
    assert.deepEqual(app.gifts, [52]);
  } finally { await app.close(); }
});

test("Send: opening manual entry clears an earlier request error", async () => {
  const app = await harness();
  try {
    await app.choose("Scan"); await app.scan("invalid-request");
    assert.match(app.host.textContent, /Not a payment request/);
    await app.openEditor();
    assert.ok(app.host.querySelector("textarea"));
    assert.doesNotMatch(app.host.textContent, /Not a payment request/, "manual entry starts a new attempt without the previous error");
    await app.fill("alice"); await app.click("Done");
    assert.ok(app.button("Slide to send"));
  } finally { await app.close(); }
});

test("Send: an invalid submitted request keeps its text and error for correction", async () => {
  const app = await harness({ clipboard: async () => "invalid-request" });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.host.querySelector("textarea")?.value, "invalid-request");
    assert.match(app.host.textContent, /Not a payment request/, "the field preserves the reason for the failed request");
    await app.fill("alice");
    assert.doesNotMatch(app.host.textContent, /Not a payment request/, "editing the request retires the error for its old value");
  } finally { await app.close(); }
});

test("Send: a withdrawal accepts a destination pasted into its field", async () => {
  let reads = 0;
  const app = await harness({
    start: {},
    clipboard: async () => { reads++; return "bc1-target"; },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(reads, 1);
    assert.ok(app.button("Slide to withdraw"), "the address the clipboard held is taken");
  } finally { await app.close(); }
});

test("Send: opening Unlock waits for its bridge without offering recipient selection", async () => {
  const status = deferred();
  const app = await harness({ start: { unlock: true }, withdrawals: { available: true, status: () => status.promise } });
  try {
    assert.equal(Boolean(app.button("Scan")), false);
    assert.equal(Boolean(app.button("Paste")), false);
    assert.match(app.host.textContent, /checking|loading/i);
    assert.ok(app.button("Close"));
    await app.settle(() => status.reject(new Error("Bridge offline")));
    assert.match(app.host.textContent, /Bridge offline/);
    assert.ok(app.button("Retry"));
    app.wallet.withdrawals.status = async () => ({ ...bridge, view: SEND_VIEW, owner: SEND_VIEW.identity, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" });
    await app.click("Retry");
    assert.match(app.host.textContent, /Unlock form/);
    assert.equal(Boolean(app.button("Scan")), false);
    await app.click("Close");
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});

const gated = { ...bridge, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" };
const gatedWithdrawal = (options = {}) => harness({
  start: { address: "bc1-target", amount: 5 },
  withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: async () => gated },
  ...options,
});

test("Send: a withdrawal waiting on the post goes out once the post is checked", async () => {
  const app = await gatedWithdrawal();
  try {
    await app.click("Slide to withdraw");
    assert.match(app.host.textContent, /Unlock form/);
    assert.equal(app.sent.length, 0, "no token yet, so nothing is sent");
    await app.click("Post checked");
    assert.equal(app.sent.length, 1, "the slide already asked for it: no second slide");
    assert.equal(app.sent[0].withdraw.to, "bc1-target");
    assert.equal(app.sent[0].withdraw.amount, 5);
    assert.deepEqual(app.sent[0].withdraw.gate, gated.gate);
    await app.postChecked();
    assert.equal(app.sent.length, 1, "a second answer cannot send it again");
  } finally { await app.close(); }
});

test("Send: Back from the post step drops the withdrawal its check would send", async () => {
  const app = await gatedWithdrawal();
  try {
    await app.click("Slide to withdraw");
    await app.click("Close");
    await app.amountKey("1");
    await app.postChecked();
    assert.equal(app.sent.length, 0, "the check answering after Back sends nothing");
    assert.ok(app.button("Slide to withdraw"), "the pad stays, with its new amount to slide");
  } finally { await app.close(); }
});

test("Send: overlapping post checks send the withdrawal once", async () => {
  const app = await gatedWithdrawal();
  try {
    await app.click("Slide to withdraw");
    await app.settle(() => { app.checkAnswers(); app.checkAnswers(); });
    assert.equal(app.sent.length, 1, "both answer before React commits the first: only one sends");
  } finally { await app.close(); }
});

test("Send: a post check answering after Send closes sends nothing", async () => {
  const app = await gatedWithdrawal();
  await app.click("Slide to withdraw");
  await app.close();
  await act(async () => { app.checkAnswers(); await tick(); });
  assert.equal(app.sent.length, 0);
});

test("Send: a check from an abandoned post step does not send the next slide's withdrawal", async () => {
  const app = await gatedWithdrawal();
  try {
    await app.click("Slide to withdraw");
    const abandoned = app.lastCheck();
    await app.click("Close");
    await app.amountKey("1");
    await app.click("Slide to withdraw");
    assert.match(app.host.textContent, /Unlock form/);
    await app.settle(abandoned);
    assert.equal(app.sent.length, 0, "the earlier step's answer leaves the new one waiting");
    assert.match(app.host.textContent, /Unlock form/);
    await app.postChecked();
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].withdraw.amount, 51);
  } finally { await app.close(); }
});

test("Send: Lightning asks for no post, even where Bitcoin withdrawals do", async () => {
  const app = await gatedWithdrawal({
    start: { address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, quote: async () => 3 },
  });
  try {
    await app.click("Slide to withdraw");
    assert.doesNotMatch(app.host.textContent, /Unlock form/);
    assert.equal(app.sent.length, 1);
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "lntbs1amountless", amount: 2, feeCap: 3, budget: 5, view: { ...SEND_VIEW } } });
    assert.equal(app.sent[0].withdraw, undefined, "no withdrawal, so no token");
  } finally { await app.close(); }
});

test("Send: Lightning whose service takes a withdrawal token goes through the unlock step", async () => {
  const app = await gatedWithdrawal({
    start: { address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, quote: async () => 3, terms: async () => ({ ...payoutTerms, token_required: true }) },
  });
  try {
    assert.match(app.host.textContent, /your coins come back automatically, and you can try again, over Lightning only\./);
    await app.click("Slide to withdraw");
    assert.match(app.host.textContent, /Unlock form/);
    assert.equal(app.sent.length, 0);
    await app.click("Post checked");
    assert.equal(app.sent.length, 0, "its fee is quoted again, for a slide that shows it");
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a Lightning service that takes tokens the bridge does not give is refused", async () => {
  const app = await harness({
    start: { address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, quote: async () => 3, terms: async () => ({ ...payoutTerms, token_required: true }) },
  });
  try {
    assert.match(app.host.textContent, /need a token this network's bridge does not give/);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a Bitcoin withdrawal's review shows the bridge's network fee and what the address receives", async () => {
  const types = [];
  const app = await harness({
    start: { address: "bc1-target" },
    withdrawals: {
      available: true, isAddress: async value => value === "bc1-target",
      addressType: async value => { types.push(value); return "p2wpkh"; },
      status: async () => ({ ...bridge, fees: { p2tr: 4, p2wpkh: 3 } }),
    },
  });
  try {
    assert.match(app.host.textContent, /From a demo pool/);
    assert.match(app.host.textContent, /Network fee about ₿ 3(?! ·)/, "the fee alone before an amount");
    assert.match(app.host.textContent, /, less the network fee/);
    await app.amountKey("5");
    assert.match(app.host.textContent, /Network fee about ₿ 3 · the address receives about ₿ 2/);
    await app.amountKey("0");
    assert.match(app.host.textContent, /Network fee about ₿ 3 · the address receives about ₿ 47/);
    assert.deepEqual(types, ["bc1-target"], "the type is asked once for the address, not as the amount is typed");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0].withdraw.amount, 50, "the amount withdrawn is the one entered, the fee coming out of it");
  } finally { await app.close(); }
});

test("Send: a withdrawal's review shows no fee where the bridge names none for the address's type", async () => {
  for (const [why, withdrawals] of [
    ["no fees", { status: async () => ({ ...bridge, fees: {} }), addressType: async () => "p2wpkh" }],
    ["an older bridge", { addressType: async () => "p2wpkh" }],
    ["an unknown type", { status: async () => ({ ...bridge, fees: { p2wpkh: 3 } }), addressType: async () => undefined }],
    ["a type with no fee", { status: async () => ({ ...bridge, fees: { p2wpkh: 3 } }), addressType: async () => "p2pkh" }],
    ["a failed lookup", { status: async () => ({ ...bridge, fees: { p2wpkh: 3 } }), addressType: async () => { throw new Error("No wallet"); } }],
    ["a lookup that throws at once", { status: async () => ({ ...bridge, fees: { p2wpkh: 3 } }), addressType: () => { throw new Error("No wallet"); } }],
  ]) {
    const app = await harness({
      start: { address: "bc1-target" },
      withdrawals: { available: true, isAddress: async value => value === "bc1-target", ...withdrawals },
    });
    try {
      await app.amountKey("5");
      assert.match(app.host.textContent, /From a demo pool/, why);
      assert.doesNotMatch(app.host.textContent, /Network fee about|receives about/, why);
      assert.ok(app.button("Slide to withdraw"), `${why}: the review still withdraws`);
    } finally { await app.close(); }
  }
});

test("Send: a Lightning review shows no network fee, whatever the bridge's fees", async () => {
  const types = [];
  const app = await harness({
    start: { address: "lightning:LNTBS1AMOUNTLESS" },
    withdrawals: {
      available: true, isAddress: async value => value === "bc1-target",
      addressType: async value => { types.push(value); return "p2tr"; },
      status: async () => ({ ...bridge, fees: { p2tr: 4 } }),
    },
    lightning: { available: true },
  });
  try {
    await app.amountKey("5");
    assert.ok(app.button("Slide to withdraw"));
    assert.doesNotMatch(app.host.textContent, /Network fee about|receives about/);
    assert.deepEqual(types, [], "no address type is asked for a Lightning payment");
  } finally { await app.close(); }
});

test("Send: a Lightning invoice that expires on the pad returns to the first step", async () => {
  const invoice = lightningInvoice("lntbs1amountless");
  const app = await harness({
    start: { address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, invoice: async () => invoice },
  });
  try {
    invoice.expires_at = Math.floor(Date.now() / 1000) - 1;
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /expired\. Paste a new one/);
    assert.ok(app.button("Scan") && app.button("Onboard someone new"), "a new invoice can be entered from Send to");
  } finally { await app.close(); }
});

for (const when of ["at once", "after the handoff"]) {
  test(`Send: a withdrawal refused ${when} after the post check shows why on the pad`, async () => {
    let refuse;
    const app = await gatedWithdrawal({ onSend: (payment, onRejected) => {
      if (when === "at once") return { accepted: false, reason: "Bridge refused" };
      refuse = onRejected;
      return { accepted: true };
    } });
    try {
      await app.click("Slide to withdraw");
      await app.click("Post checked");
      if (refuse) await app.settle(() => refuse("Bridge refused"));
      assert.match(app.host.textContent, /Bridge refused/);
      assert.ok(app.button("Slide to withdraw"), "on the pad, to slide again");
    } finally { await app.close(); }
  });
}

test("Send: an amountless Lightning invoice is paid at the chosen amount through the confirmation handoff", async () => {
  const app = await harness({
    start: { address: "lightning:LNTBS1AMOUNTLESS" },
    lightning: { available: true },
  });
  try {
    assert.match(app.host.textContent, /Lightning ·/);
    assert.match(app.host.textContent, /Choose a total including routing fee/);

    assert.match(app.host.textContent, /Paid within seconds\. If Lightning fails, your coins come back automatically\./);
    assert.doesNotMatch(app.host.textContent, /bridge/i);
    const digit = new window.KeyboardEvent("keydown", { key: "4", bubbles: true, cancelable: true });
    await app.settle(() => document.body.dispatchEvent(digit));
    assert.equal(digit.defaultPrevented, true, "Lightning keeps physical keyboard amount entry");
    await app.click("5");
    assert.ok(!app.button("Add another payee"), "a Lightning payment is made on its own, with no + key");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "lntbs1amountless", amount: 45, feeCap: 0, view: { ...SEND_VIEW } } });
    assert.equal(app.draft.current, null, "the accepted payment retires its draft");
    await app.finishNavigation();
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});

// A quote has the payout service look up and price a real route, which an
// aborted fetch does not stop: a typed amount is quoted once it settles.
const quoteLog = (answer = async () => 1) => {
  const asked = [];
  return { asked, quote: (to, sats, signal) => { asked.push({ to, sats, signal }); return answer(sats, asked.length); } };
};
const slide = app => app.button("Slide to withdraw");

test("Send: a typed Lightning amount is quoted once, for the amount it settles on", async () => {
  const log = quoteLog();
  const app = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
  try {
    // Within a balance of ₿ 100.
    await app.click("9"); await app.click("8");
    assert.deepEqual(log.asked, [], "no quote for an amount passed through while typing");
    assert.equal(app.quoteWaiting(), 1, "one wait, for the latest amount");
    assert.match(app.host.textContent, /Checking routing fee…/);
    assert.equal(slide(app).disabled, true, "no slide without a quote");
    await app.settleQuote();
    assert.deepEqual(log.asked.map(q => q.sats), [98]);
    assert.match(app.host.textContent, /Routing fee cap/);
    assert.equal(slide(app).disabled, false);
  } finally { await app.close(); }
});

test("Send: a Lightning amount already fixed is quoted at once, as is Retry", async () => {
  const fixed = quoteLog(async () => 3);
  const invoiced = await harness({
    start: { address: "lntbs210n1fixed" },
    lightning: { available: true, quote: fixed.quote, invoice: async value => ({ ...lightningInvoice(value), amount_msat: 21_000 }) },
  });
  try {
    assert.deepEqual(fixed.asked.map(q => q.sats), [21], "an invoice naming its amount");
    assert.equal(invoiced.quoteWaiting(), 0);
  } finally { await invoiced.close(); }

  const reopened = quoteLog(async () => 3);
  const restored = await harness({ start: { address: "lntbs1amountless", amount: 5 }, lightning: { available: true, quote: reopened.quote } });
  try {
    assert.deepEqual(reopened.asked.map(q => q.sats), [5], "a review reopened with its amount");
    assert.equal(restored.quoteWaiting(), 0);
  } finally { await restored.close(); }

  const retried = quoteLog(async (sats, n) => { if (n === 1) throw new Error("Lightning payout service is busy"); return 2; });
  const app = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true, quote: retried.quote } });
  try {
    await app.click("7");
    await app.settleQuote();
    const retry = [...app.host.querySelectorAll("button")].find(button => / · Retry$/.test(button.textContent));
    assert.ok(retry, "a failed quote offers Retry");
    assert.equal(slide(app).disabled, true);
    await app.click(retry);
    assert.deepEqual(retried.asked.map(q => q.sats), [7, 7], "Retry asks again at once");
    assert.equal(app.quoteWaiting(), 0);
    assert.match(app.host.textContent, /Routing fee cap/);
  } finally { await app.close(); }
});

test("Send: leaving a Lightning review before its amount settles asks for no quote", async () => {
  const log = quoteLog();
  const app = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
  await app.click("4");
  assert.equal(app.quoteWaiting(), 1);
  await app.close();
  assert.equal(app.quoteWaiting(), 0, "the wait is cancelled");
  assert.deepEqual(log.asked, []);
});

test("Send: a routing fee quote for an earlier amount is never shown", async () => {
  const answers = [deferred(), deferred()];
  const log = quoteLog((sats, n) => answers[n - 1].promise);
  const app = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
  try {
    await app.click("3");
    await app.settleQuote();
    assert.deepEqual(log.asked.map(q => q.sats), [3]);
    await app.click("0");
    assert.equal(log.asked[0].signal.aborted, true, "a change cancels the outstanding fetch");
    await app.settle(() => answers[0].resolve(2));
    assert.doesNotMatch(app.host.textContent, /Routing fee cap/, "the answer for ₿ 3 is not shown for ₿ 30");
    assert.match(app.host.textContent, /Checking routing fee…/);
    assert.equal(slide(app).disabled, true);
    await app.settleQuote();
    assert.deepEqual(log.asked.map(q => q.sats), [3, 30]);
    await app.settle(() => answers[1].resolve(4));
    assert.deepEqual([...app.host.querySelectorAll("dd")].map(el => el.textContent.match(/[0-9]+/g)?.join("")), ["26", "4", "30"]);
    await app.click("Slide to withdraw");
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "lntbs1amountless", amount: 26, feeCap: 4, budget: 30, view: { ...SEND_VIEW } } });
  } finally { await app.close(); }
});

for (const failure of ["unreachable", "sub-satoshi amount", "expired"]) {
  test(`Send: ${failure} Lightning invoice cannot start a payment`, async () => {
    const app = await harness({
      start: { address: "lntbs1amountless" },
      lightning: {
        available: true,
        invoice: async value => {
          if (failure === "sub-satoshi amount") return { ...lightningInvoice(value), amount_msat: 1_500 };
          return { ...lightningInvoice(value), ...(failure === "expired" ? { expires_at: 1 } : {}) };
        },
        terms: async () => { if (failure === "unreachable") throw new Error(""); return payoutTerms; },
      },
    });
    try {
      if (failure === "expired") {
        await app.click("1"); await app.settleQuote(); await app.click("Slide to withdraw");
      }
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to withdraw")), false, "a refused invoice returns to recipient selection");
      assert.match(app.host.textContent, failure === "unreachable" ? /Lightning cannot be reached/ : failure === "sub-satoshi amount" ? /invoice for whole sats/ : /invoice has expired/);
      assert.ok(app.button("Scan"), "a replacement invoice can be selected");
    } finally { await app.close(); }
  });
}

test("Send: choosing Gift discards a late Lightning invoice read", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "lntbs1amountless",
    lightning: { available: true, invoice: () => parsing.promise },
  });
  try {
    await app.pasteFromClipboard();
    await app.choose("Gift");
    await app.amountKey("5");
    await app.settle(() => parsing.resolve(lightningInvoice("lntbs1amountless")));
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(Boolean(app.button("Slide to withdraw")), false);
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [5]);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Lightning preview checks the Lightning payout service's network before confirmation", async () => {
  const networks = [];
  const app = await harness({
    start: { address: "lnbc1amountless" },
    lightning: {
      available: true,
      invoice: async (value, expectedNetwork) => {
        networks.push(expectedNetwork);
        if (expectedNetwork === "signet") throw new Error("A Lightning invoice of another network");
        return lightningInvoice(value);
      },
    },
  });
  try {
    assert.deepEqual(networks, [undefined, "signet"]);
    assert.match(app.host.textContent, /invoice of another network/);
    assert.equal(Boolean(app.button("Slide to withdraw")), false);
    assert.equal(app.sent.length, 0);
    assert.ok(app.button("Scan"), "a same-network replacement can be selected");
  } finally { await app.close(); }
});

test("Send: the Lightning payout service's limits refuse an amount before confirmation", async () => {
  const app = await harness({
    start: { address: "lntbs1amountless" },
    lightning: { available: true, terms: async () => ({ ...payoutTerms, min_sats: 10, max_sats: 50 }) },
  });
  try {
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Pay at least ₿ 10 over Lightning/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Pay at most ₿ 50 over Lightning at a time/);
  } finally { await app.close(); }
});

test("Send: no slide is taken while the Lightning payout service's terms are read", async () => {
  const terms = deferred();
  const app = await harness({
    start: { address: "lntbs1amountless" },
    lightning: { available: true, terms: () => terms.promise },
  });
  try {
    await app.click("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Checking Lightning/);
    await app.settle(() => terms.resolve(payoutTerms));
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
  } finally { await app.close(); }
});

// Terms asked outside the wallet's turn are refused once another wallet is
// installed, or given up when the service does not answer: either way Send
// takes no slide and offers another destination.
for (const failure of ["wallet changed", "no answer"]) {
  test(`Send: Lightning terms refused as ${failure} start no payment`, async () => {
    const terms = deferred();
    const app = await harness({
      start: { address: "refund@lnurl.mutinynet.com" },
      lightning: { available: true, address: async () => payRequest(), terms: () => terms.promise },
    });
    try {
      await app.settle(() => terms.reject(failure === "wallet changed" ? walletChanged() : new Error("The Lightning payout service did not answer")));
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to withdraw")), false);
      assert.match(app.host.textContent, failure === "wallet changed" ? /Wallet changed; retry with the current wallet/ : /Lightning payout service did not answer/);
      assert.ok(app.button("Scan"), "another destination can be chosen");
    } finally { await app.close(); }
  });
}

test("Send: Lightning needs no bridge, and Bitcoin withdrawals need no payout service", async () => {
  const lightningOnly = await harness({ start: { address: "lntbs1amountless" }, lightning: { available: true } });
  try {
    assert.ok(lightningOnly.button("Slide to withdraw"));
  } finally { await lightningOnly.close(); }
  const bitcoinOnly = await harness({
    start: { address: `lntbs1${"q".repeat(90)}` },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { invoice: async () => assert.fail("no invoice is read without a Lightning payout service") },
  });
  try {
    assert.equal(Boolean(bitcoinOnly.button("Slide to withdraw")), false);
    assert.match(bitcoinOnly.host.textContent, /This network does not pay out over Lightning/);
  } finally { await bitcoinOnly.close(); }
});

test("Send: paying a contact tells them who paid only when the payer turns it on", async () => {
  for (const tell of [true, false]) {
    const app = await harness();
    try {
      await app.pay("Alice"); await app.amountKey("5");
      assert.ok(app.button("Tell Alice it was me"), "a contact's card offers the switch");
      assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "false", "off by default");
      assert.ok(app.button("Change the payment to Alice"));
      if (tell) await app.click("Tell Alice it was me");
      await app.click("Slide to send");
      assert.equal(app.sent[0].address, "alice");
      assert.equal(app.sent[0].tell, tell, tell ? "told once turned on" : "anonymous by default");
    } finally { await app.close(); }
  }
});

test("Send: a request a contact sent offers the opt-in, and one nobody vouches for does not", async () => {
  const app = await harness({ requested: [{ request: "alice-request", from: 1, fromName: "Alice", address: "a1" }], parseRequest: async value => invoice(value) });
  try {
    await app.type("alice-request"); await app.amountKey("5");
    assert.ok(app.button("Tell Alice it was me"));
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "false", "off by default");
    assert.ok(app.button("Change the payment to Alice"));
    await app.click("Tell Alice it was me");
    await app.click("Slide to send");
    assert.equal(app.sent[0].tell, true, "told once turned on");
  } finally { await app.close(); }
  const stranger = await harness({ requested: [{ request: "alice-request", from: 1, fromName: "Alice", address: "a1" }], parseRequest: async value => invoice(value) });
  try {
    await stranger.type("someone-else"); await stranger.amountKey("5");
    assert.equal(stranger.button("Tell Alice it was me"), undefined);
    assert.equal(stranger.button("Change the payment to Alice"), undefined);
    await stranger.click("Slide to send");
    assert.equal(stranger.sent[0].tell, false);
  } finally { await stranger.close(); }
});

test("Send: the opt-in names the contact the wallet attributes the payment to, and only when there is one", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol" };
  const book = { contacts: [alice, carol], introductions: [] };
  // Carol passed on Alice's request, listed first; the wallet decides Alice.
  const requested = [{ request: "shared-request", from: 2, fromName: "Carol", address: "a1" }, { request: "shared-request", from: 1, fromName: "Alice", address: "a1" }];
  const asked = [];
  const app = await harness({ book, requested, parseRequest: async value => invoice(value), recipient: async text => { asked.push(text); return { payee: { contact: 1, name: "Alice" }, attribution: { contact: 1, name: "Alice" }, view: SEND_VIEW }; } });
  try {
    await app.type("shared-request"); await app.amountKey("5");
    assert.deepEqual(asked, ["shared-request"], "the wallet is asked about the request read");
    assert.ok(app.button("Tell Alice it was me"));
    assert.ok(!app.button("Tell Carol it was me"));
    assert.ok(app.button("Change the payment to Alice"));
    await app.click("Tell Alice it was me");
    await app.click("Slide to send");
    assert.equal(app.sent[0].tell, true);
    assert.equal(app.sent[0].reviewed.disclosure.tell, 1, "the contact told is the one the switch named");
  } finally { await app.close(); }
  // The wallet attributes it to nobody: no opt-in, though contacts sent it.
  const nobody = await harness({ book, requested, parseRequest: async value => invoice(value), recipient: async () => ({ payee: null, attribution: null, view: SEND_VIEW }) });
  try {
    await nobody.type("shared-request"); await nobody.amountKey("5");
    assert.equal(nobody.button("Tell Alice it was me"), undefined);
    assert.equal(nobody.button("Tell Carol it was me"), undefined);
    assert.equal(nobody.button("Change the payment to Carol"), undefined, "the last contact listed names nobody the wallet does not");
    await nobody.click("Slide to send");
    assert.equal(nobody.sent[0].tell, false);
  } finally { await nobody.close(); }
});

test("Send: a contact's card another contact passed on is named for its holder, on the payment and on the switch", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol" };
  const book = { contacts: [alice, carol], introductions: [] };
  // Carol passed on a copy of Alice's card: another text, Alice's mailbox.
  const requested = [{ request: "alice-copy", from: 2, fromName: "Carol", address: "alice" }];
  const app = await harness({ book, requested, parseRequest: async value => invoice(value === "alice-copy" ? "alice" : value) });
  try {
    await app.type("alice-copy"); await app.amountKey("5");
    assert.ok(app.button("Change the payment to Alice"), "the card's holder");
    assert.ok(!app.button("Change the payment to Carol"), "not the contact that passed it on");
    assert.ok(app.button("Tell Alice it was me"));
  } finally { await app.close(); }
});

test("Send: pasted payments are named as the wallet decides, and offer no switch", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol" };
  const book = { contacts: [alice, carol], introductions: [] };
  const requested = [{ request: "alice-copy", from: 2, fromName: "Carol", address: "alice" }];
  const app = await harness({ book, requested, clipboard: async () => "alice-copy\nbob", parseRequest: async value => invoice(value === "alice-copy" ? "alice" : value) });
  try {
    await app.pasteFromClipboard();
    assert.ok(app.amountBox("Alice"));
    assert.ok(app.amountBox("bob…bob"));
    assert.ok(!app.button("Tell recipients it was me") && !app.button("Tell Alice it was me"), "a pasted payment is told nobody");
  } finally { await app.close(); }
});

// Anyone can pair Alice's address with a mailbox of their own: a shop's
// invoice that does pays her address and is not her request. The wallet's
// answers for Alice's pasted request and for the shop's come late, hers
// first.
const replaced = ({ clipboard }) => {
  const late = { alice: deferred(), shop: deferred() };
  return {
    late,
    aliceAnswer: { payee: { contact: 1, name: "Alice" }, attribution: { contact: 1, name: "Alice" }, view: SEND_VIEW },
    shopAnswer: { payee: { contact: 3, name: "Shop" }, attribution: { contact: 3, name: "Shop" }, view: SEND_VIEW },
    options: {
      clipboard,
      parseRequest: async value => value === "shop" ? { ...invoice("alice"), mailbox: "mailbox-of-shop" } : invoice(value),
      recipient: async text => late[text]?.promise ?? { payee: null, attribution: null, view: SEND_VIEW },
    },
  };
};

test("Send: an answer for a request replaced since names nothing on the pad", async () => {
  const { late, aliceAnswer, shopAnswer, options } = replaced({ clipboard: async () => "alice\nbob" });
  const app = await harness(options);
  try {
    await app.pasteFromClipboard();
    // Alice's pasted payment is listed, the wallet not yet answered; the
    // list is dropped and the shop's request typed in its place.
    await app.click("Back to recipients");
    await app.click("Close multiple recipients");
    await app.search("shop"); await app.enter();
    await app.settle(() => late.alice.resolve(aliceAnswer));
    await app.settle(() => late.shop.resolve(shopAnswer));
    // Asserted as booleans: a failing comparison would print the element.
    assert.ok(!app.button("Change the payment to Alice"), "Alice's answer is for her request alone");
    assert.ok(!app.button("Tell Alice it was me"));
    assert.ok(app.button("Change the payment to Shop"), "the shop's answer names its payment");
    assert.ok(app.button("Tell Shop it was me"));
  } finally { await app.close(); }
});

test("Send: an answer for a request replaced since names no pasted payment", async () => {
  const closeRef = { current: null };
  const { late, aliceAnswer, shopAnswer, options } = replaced({});
  const app = await harness({ ...options, props: { closeRef } });
  try {
    await app.payMany("alice", "bob");
    await app.typeAmountFor("bob…bob", "5");
    await app.click("Remove the payment to alice…alice");
    // Back on the page, the shop's request, which pays Alice's address,
    // is listed in Alice's place.
    await app.settle(() => closeRef.current());
    await app.manyPaste("shop\ncara");
    await app.manyContinue();
    await app.settle(() => late.alice.resolve(aliceAnswer));
    await app.settle(() => late.shop.resolve(shopAnswer));
    assert.ok(!app.amountBox("Alice"), "Alice's answer is for her request alone");
    assert.ok(app.amountBox("Shop"), "the shop's answer names its payment");
  } finally { await app.close(); }
});

test("Send: the contact picker and review keep wallet settings out of Send", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.choose("Contact");
    assert.ok(app.button("Pay Alice"));
    assert.ok(!app.button("Send settings"));
    assert.ok(!app.button("Attach my card by default"));
    await app.type("someone-else"); await app.amountKey("5");
    assert.ok(app.button("Attach my contact card"), "the payment-specific choice still appears");
    assert.ok(!app.button("Attach my card by default"));
  } finally { await app.close(); }
});

test("Send: a payee that is no accepted contact gets the attach switch, starting as the setting says", async () => {
  for (const shareCard of [false, true]) {
    for (const flip of [false, true]) {
      const app = await harness({ shareCard, parseRequest: async value => invoice(value) });
      try {
        await app.type("someone-else"); await app.amountKey("5");
        assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), String(shareCard), "the setting is its default");
        if (flip) await app.click("Attach my contact card");
        await app.click("Slide to send");
        // Left alone, it sends what it showed: the setting as read.
        assert.equal(app.sent[0].attach, flip ? !shareCard : shareCard);
        assert.equal(JSON.stringify(app.shares), "[]", "the setting itself is not changed from the pad");
      } finally { await app.close(); }
    }
  }
  const pending = await harness({ book: { contacts: [{ ...alice, pending: true }], introductions: [] } });
  try {
    await pending.pay("Alice"); await pending.amountKey("5");
    assert.equal(pending.button("Tell Alice it was me"), undefined);
    await pending.click("Attach my contact card");
    await pending.click("Slide to send");
    assert.equal(pending.sent[0].attach, true, "a contact that has not accepted yet is no different");
  } finally { await pending.close(); }
});


test("Send: a contact whose acceptance is not confirmed yet is neither told nor offered a card", async () => {
  const app = await harness({ shareCard: true, book: { contacts: [{ ...alice, unconfirmed: true }], introductions: [] } });
  try {
    await app.pay("Alice"); await app.amountKey("5");
    assert.ok(!app.button("Tell Alice it was me"));
    assert.ok(!app.button("Attach my contact card"), "the wallet attaches no card to an accepted contact");
    await app.click("Slide to send");
    assert.equal(app.sent[0].attach, false);
  } finally { await app.close(); }
});

test("Send: no payment is offered a card while the faucet's request is not known", async () => {
  for (const mailbox of [null, "mailbox-of-faucet-request"]) {
    const app = await harness({ shareCard: true, faucet: { request: null, mailbox }, parseRequest: async value => invoice(value) });
    try {
      await app.type("someone-else"); await app.amountKey("5");
      assert.equal(Boolean(app.button("Attach my contact card")), Boolean(mailbox), mailbox ? "known: others get the switch" : "unknown: any payee could be the faucet");
      await app.click("Slide to send");
      assert.equal(app.sent[0].attach, Boolean(mailbox));
    } finally { await app.close(); }
  }
});

test("Send: an accepted contact, a gift, a withdrawal and the faucet get no attach switch", async () => {
  const contact = await harness({ shareCard: true });
  try {
    await contact.pay("Alice"); await contact.amountKey("5");
    assert.ok(contact.button("Tell Alice it was me"));
    assert.equal(contact.button("Attach my contact card"), undefined);
    await contact.click("Slide to send");
    assert.equal(contact.sent[0].attach, false);
  } finally { await contact.close(); }
  const gift = await harness({ shareCard: true });
  try {
    await gift.choose("Gift"); await gift.amountKey("5");
    assert.equal(gift.button("Attach my contact card"), undefined);
  } finally { await gift.close(); }
  const withdrawal = await harness({
    shareCard: true, start: { address: "lightning:LNTBS1AMOUNTLESS" },
    lightning: { available: true },
  });
  try {
    assert.match(withdrawal.host.textContent, /Lightning ·/);
    assert.equal(withdrawal.button("Attach my contact card"), undefined);
  } finally { await withdrawal.close(); }
  const faucet = await harness({ shareCard: true, faucet: { request: "faucet-request" }, parseRequest: async value => invoice(value) });
  try {
    await faucet.type("faucet-request"); await faucet.amountKey("5");
    assert.equal(faucet.button("Attach my contact card"), undefined);
    await faucet.click("Slide to send");
    assert.equal(faucet.sent[0].attach, false, "the faucet is sent no card whatever the setting");
  } finally { await faucet.close(); }
});

test("Send: the review of a list's one Attach switch starts from the setting and covers every payee that can take a card", async () => {
  for (const setting of [false, true]) {
    const app = await harness({ shareCard: setting, parseRequest: async value => invoice(value) });
    try {
      // Alice is an accepted contact: no card goes to her.
      await app.payMany("first", "second", "alice");
      await app.typeAmountFor("first…first", "2"); await app.typeAmountFor("second…second", "3"); await app.typeAmountFor("Alice", "1");
      assert.equal(app.buttons("Attach my contact card").length, 1, "one switch for the list");
      assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), String(setting), "it starts as the setting says");
      if (!setting) await app.click("Attach my contact card");
      await app.click("Slide to send 3 payments");
      assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, p.attach, p.reviewed.disclosure.attach])),
        '[["first",true,true],["second",true,true],["alice",false,false]]');
    } finally { await app.close(); }
  }
});

test("Send: a held slide expires when Attach changes, even if it changes back", async () => {
  const reading = deferred();
  const app = await harness({ readShareCard: () => reading.promise, parseRequest: async value => invoice(value) });
  try {
    await app.type("first"); await app.amountKey("2");
    const held = app.button("Slide to send");
    await app.settle(() => reading.resolve(true));
    await app.settle(() => held.release());
    await app.click("Attach my contact card");
    await app.settle(() => held.release());
    assert.equal(app.sent.length, 0);
    await app.click("Slide to send");
    assert.equal(app.sent[0].attach, false);
  } finally { await app.close(); }
});

test("Send: each row of the review of a list has its Remove, and the review's own × goes back to the page", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob" };
  const app = await harness({ book: { contacts: [alice, bob], introductions: [] }, parseRequest: async value => invoice(value) });
  try {
    await app.click("Pay Alice"); await app.amountKey("2");
    assert.ok(!app.button("Add another payee"), "a payee picked on Send to is paid alone");
    await app.click("Cancel the payment");
    await app.payContacts("Alice", "Bob");
    assert.ok(!app.button("Add another payee"), "payees are added on Send to multiple recipients");
    assert.ok(app.button("Remove the payment to Alice") && app.button("Remove the payment to Bob"));
    await app.click("Remove the payment to Alice");
    assert.ok(!app.amountBox("Alice"));
    await app.click("Back to recipients");
    assert.deepEqual(app.chips(), ["Bob"], "back on the page with what is left");
    await app.click("Close multiple recipients");
    assert.ok(app.button("Onboard someone new"), "back to Send to");
    await app.many();
    assert.deepEqual(app.chips(), [], "and nothing chosen");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a contact that has not accepted yet is paid like any other", async () => {
  const pending = { ...alice, pending: true };
  const app = await harness({ book: { contacts: [pending], introductions: [] } });
  try {
    await app.choose("Contact");
    assert.ok(app.button("Pay Alice"));
    // Send to shows names alone: the row's line is for screen readers.
    assert.equal(app.button("Pay Alice").getAttribute("aria-description"), "Added");
    assert.doesNotMatch(app.host.textContent, /Added/);
  } finally { await app.close(); }
});

test("Send: a scanned request link pays its request, and a bare address is no longer a payment", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "alice") return invoice(value);
    throw new Error("malformed payment request");
  } });
  try {
    await app.choose("Scan");
    await app.scan("web+scsv:alice");
    await app.amountKey("5");
    assert.ok(app.button("Slide to send"), "a web+scsv link reads as its request");
    await app.click("Slide to send");
    assert.equal(app.sent[0].address, "alice");
  } finally { await app.close(); }
  const bare = await harness({ parseRequest: async () => { throw new Error("malformed payment request"); } });
  try {
    await bare.choose("Scan");
    await bare.scan("ab".repeat(32));
    assert.match(bare.host.textContent, /Not a payment request/);
    assert.equal(bare.button("Slide to send"), undefined);
  } finally { await bare.close(); }
});

test("Send: Send to offers no Add contact, with contacts or without", async () => {
  const empty = await harness({ book: { contacts: [], introductions: [] } });
  try {
    await empty.choose("Contact");
    assert.equal(empty.button("Add contact"), undefined, "contacts are added on the Contacts tab");
    assert.match(empty.host.textContent, /No contacts yet/);
    assert.doesNotMatch(empty.host.textContent, /Add one with their contact card/);
    assert.ok(!empty.host.querySelector('textarea[aria-label="Their contact card"]'));
  } finally { await empty.close(); }
  const app = await harness();
  try {
    await app.choose("Contact");
    assert.equal(app.button("Add contact"), undefined, "none at the list's end");
    await app.search("zzz");
    assert.match(app.host.textContent, /No contact by that name/);
    assert.equal(app.button("Add contact"), undefined, "none beside No contact by that name");
  } finally { await app.close(); }
});

test("Send: a Lightning invoice naming its amount fixes the pad to it", async () => {
  const app = await harness({
    start: { address: "lntbs210n1fixed" },
    lightning: { available: true, quote: async () => 3, invoice: async value => ({ ...lightningInvoice(value), amount_msat: 21_000 }) },
  });
  try {
    assert.equal(Boolean(app.button("5")), false, "the fixed invoice hides the keypad");
    assert.equal(app.headerText(), "Amount to send in ₿: 21 · of ₿ 100 available", "the header shows the invoice's amount");
    assert.equal(app.yielding(), true, "the header gives way as far as the review needs");
    assert.deepEqual([...app.host.querySelectorAll("dd")].map(el => el.textContent.match(/[0-9]+/g)?.join("")), ["21", "3", "24"]);
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].lightning.to, "lntbs210n1fixed");
    assert.equal(app.sent[0].lightning.amount, 21, "the invoice's own amount, not the keypad's");
  } finally { await app.close(); }
});

// A Lightning address's terms through the Lightning payout service, as for
// refund@lnurl.mutinynet.com, with the description `wallet.lightning.address`
// reads from its metadata.
const METADATA = JSON.stringify([["text/identifier", "refund@lnurl.mutinynet.com"], ["text/plain", "Sats for refund"]]);
const payRequest = (overrides = {}) => {
  const terms = { address: "refund@lnurl.mutinynet.com", min_msat: 1_000, max_msat: 11_000_000_000, metadata: METADATA, ...overrides };
  return { ...terms, description: lightningDescription(terms.metadata) };
};

for (const prefix of ["", "lightning:", "LIGHTNING:"]) {
  test(`Send: a Lightning address${prefix ? ` with ${prefix}` : ""} is resolved through the Lightning payout service and paid by name at the chosen amount`, async () => {
    const asked = [];
    const app = await harness({
      start: { address: `${prefix}Refund@lnurl.mutinynet.com` },
      lightning: { available: true, address: async name => { asked.push(name); return payRequest(); }, invoice: async () => assert.fail("no invoice is read for an address") },
    });
    try {
      assert.deepEqual(asked, ["refund@lnurl.mutinynet.com"]);
      assert.match(app.host.textContent, /Lightning · refund@lnurl\.mutinynet\.com/);
      assert.match(app.host.textContent, /₿ 1 to ₿ 100/, "the address's limits within the service's");
      assert.equal(app.host.querySelector('[aria-label="Payment description"]')?.textContent, "“Sats for refund”", "the description in full, not in the truncated row");
      assert.match(app.host.textContent, /your coins come back automatically/);
      await app.click("4"); await app.click("5");
      await app.settleQuote();
      await app.click("Slide to withdraw");
      assert.equal(app.sent.length, 1);
      assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "refund@lnurl.mutinynet.com", amount: 45, feeCap: 0, view: { ...SEND_VIEW }, metadata: payRequest().metadata } }, "the Lightning payout service fetches the invoice, under the details shown");
      assert.equal(asked.length, 1, "the pad asks once");
    } finally { await app.close(); }
  });
}

test("Send: the Lightning address shown and paid is the one entered, whatever the lookup's answer names", async () => {
  const app = await harness({
    start: { address: "refund@lnurl.mutinynet.com" },
    lightning: { available: true, address: async () => payRequest({ address: "mallory@example.com" }) },
  });
  try {
    assert.match(app.host.textContent, /Lightning · refund@lnurl\.mutinynet\.com/);
    assert.doesNotMatch(app.host.textContent, /mallory/);
    await app.click("4"); await app.click("5");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].lightning.to, "refund@lnurl.mutinynet.com");
  } finally { await app.close(); }
});

test("Send: a Lightning address's own limits refuse an amount before confirmation", async () => {
  const app = await harness({
    start: { address: "refund@lnurl.mutinynet.com" },
    lightning: { available: true, address: async () => payRequest({ min_msat: 10_000, max_msat: 50_000 }) },
  });
  try {
    assert.match(app.host.textContent, /₿ 10 to ₿ 50/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /takes at least ₿ 10/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /takes at most ₿ 50/);
  } finally { await app.close(); }
});

// The total on the pad is what the routing fee cap comes out of: one under
// the minimum is refused with no quote asked, and the service's own reason
// for refusing a total at the minimum (a cap leaving the recipient short) is
// shown rather than a generic one.
test("Send: a Lightning total under the minimum is refused unquoted, and the service's refusal is shown", async () => {
  const log = quoteLog(async (sats) => {
    if (sats < 12) throw new Error("Recipient amount outside payout limits after routing fee");
    return 2;
  });
  const app = await harness({
    start: { address: "refund@lnurl.mutinynet.com" },
    lightning: { available: true, quote: log.quote, address: async () => payRequest({ min_msat: 10_000, max_msat: 50_000 }) },
  });
  try {
    assert.match(app.host.textContent, /₿ 10 to ₿ 50 plus routing fee/);
    await app.click("9");
    await app.settleQuote();
    assert.deepEqual(log.asked, [], "no quote for a total under the minimum");
    assert.match(app.host.textContent, /takes at least ₿ 10, plus the routing fee/);
    assert.ok(![...app.host.querySelectorAll("button")].some(button => / · Retry$/.test(button.textContent)), "nothing to retry");
    assert.equal(slide(app).disabled, true);
    await app.click("Delete");
    await app.click("1"); await app.click("0");
    await app.settleQuote();
    assert.deepEqual(log.asked.map(q => q.sats), [10]);
    assert.match(app.host.textContent, /Recipient amount outside payout limits after routing fee · Retry/);
    assert.equal(slide(app).disabled, true);
  } finally { await app.close(); }
});

for (const failure of ["unreachable", "refused", "no payout service"]) {
  test(`Send: a Lightning address that is ${failure} cannot start a payment`, async () => {
    const app = await harness({
      start: { address: "refund@lnurl.mutinynet.com" },
      lightning: {
        available: true,
        address: async () => {
          if (failure === "unreachable") throw new Error("");
          if (failure === "refused") throw new Error("refund@lnurl.mutinynet.com: Unknown user");
          return payRequest();
        },
        terms: async () => { if (failure === "no payout service") throw new Error(""); return payoutTerms; },
      },
    });
    try {
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to withdraw")), false);
      assert.match(app.host.textContent, {
        unreachable: /Could not reach refund@lnurl\.mutinynet\.com/,
        refused: /refund@lnurl\.mutinynet\.com: Unknown user/,
        "no payout service": /Lightning cannot be reached/,
      }[failure]);
      assert.ok(app.button("Scan"), "another destination can be chosen");
    } finally { await app.close(); }
  });
}

test("Send: a Lightning address is refused by name where only Bitcoin is paid out to, and is no payment where neither is", async () => {
  let app = await harness({ start: { address: "refund@lnurl.mutinynet.com" }, withdrawals: { available: true } });
  try {
    assert.match(app.host.textContent, /This network does not pay out over Lightning/);
  } finally { await app.close(); }
  app = await harness({ start: { address: "refund@lnurl.mutinynet.com" } });
  try {
    assert.match(app.host.textContent, /Not a payment request/);
  } finally { await app.close(); }
});

test("Send: a Lightning address read late is discarded", async () => {
  const reading = deferred();
  const app = await harness({
    clipboard: async () => "refund@lnurl.mutinynet.com",
    lightning: { available: true, address: () => reading.promise },
  });
  try {
    await app.pasteFromClipboard();
    await app.choose("Gift");
    await app.amountKey("5");
    await app.settle(() => reading.resolve(payRequest()));
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(Boolean(app.button("Slide to withdraw")), false);
  } finally { await app.close(); }
});

const { lightningAddress } = require("../client/src/lightning.js");

test("Lightning address: only name@domain forms are recognised", () => {
  assert.equal(lightningAddress("lightning:Refund@LNURL.mutinynet.com "), "refund@lnurl.mutinynet.com");
  assert.equal(lightningAddress("a.b+c_d-e@example.co"), "a.b+c_d-e@example.co");
  for (const text of ["refund@", "@lnurl.mutinynet.com", "refund@localhost", "refund@127.0.0.1", "re fund@x.com", "refund@x.com/path", "lntbs1amountless", "https://x.com/a@b.com"]) {
    assert.equal(lightningAddress(text), null, text);
  }
});

// Tips to X handles (web/README.md, Tips), where network.json names a names
// service: `@handle` on Send asks who it names and pays it on its own.
const EDITED_TIP_START = "tip_example";
const tipNames = (answers, calls = []) => ({
  calls,
  resolve: async (handle) => {
    calls.push(["resolve", handle]);
    const answer = handle === EDITED_TIP_START ? { registered: false, handle, address: null } : answers[handle];
    if (answer instanceof Error) throw answer;
    return answer;
  },
  forget: async (handle) => { calls.push(["forget", handle]); delete answers[handle].namesCode; answers[handle] = { registered: true, handle, address: "b".repeat(64) }; return true; },
});

// A names service with the tip list's calls too, as `names.as(view)`
// gives them: the saved list (`saved`: one is saved already), the
// wallet's room (`escrows`), and every call kept (`calls`).
const batchNames = (answers, { saved = false, escrows = 10, balance = 100 } = {}) => {
  const names = tipNames(answers);
  names.resolve = async (handle) => {
    names.calls.push(["resolve", handle]);
    const answer = answers[handle];
    if (answer instanceof Error) throw answer;
    if (!answer) throw Object.assign(new Error("unreachable"), { namesCode: "unreachable" });
    return answer;
  };
  names.loadTipBatch = async () => { names.calls.push(["loadTipBatch"]); return { draft: saved ? { id: "0".repeat(32), recipients: [] } : null, ids: [], delivery: [], resumable: true }; };
  names.batchLimits = async () => { names.calls.push(["batchLimits"]); return { balance, escrows }; };
  return names;
};

// Tip on X's field, typed into as a person does.
const handleField = (app) => app.host.querySelector("input[aria-label='X handle']");
const typeHandle = (app, value) => app.settle(() => {
  const field = handleField(app);
  Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(field, value);
  field.dispatchEvent(new window.Event("input", { bubbles: true }));
});

async function openTipForEditing(app, calls) {
  await app.search(`@${EDITED_TIP_START}`);
  await app.enter();
  await typeHandle(app, "");
  calls.length = 0;
}

async function pressTipEnter(app) {
  await app.settle(() => {
    const field = handleField(app);
    const enter = new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    if (field.dispatchEvent(enter)) field.form?.requestSubmit();
  });
}

test("Send: the single tip review places the editable recipient and amount above the keypad", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", name: "Carol Chen", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.search("@carol");
    await app.enter();
    const field = handleField(app);
    assert.ok(field);
    const recipient = field.closest(".send-review-receivers");
    const amount = app.host.querySelector('output[aria-label="Amount"]');
    const keypad = app.host.querySelector('[aria-label="Number pad"]');
    const total = [...app.host.querySelectorAll("span")].find((element) => element.textContent === "Total");
    const tip = app.button(tipSlide);
    assert.equal(field.value, "carol");
    assert.ok(!field.readOnly && !field.disabled);
    assert.ok(recipient?.contains(amount));
    const summary = recipient.cloneNode(true);
    summary.querySelector('input[aria-label="X handle"]').closest("label").remove();
    assert.doesNotMatch(summary.textContent, /@carol/i, "the handle appears in its editable field only");
    const follows = window.Node.DOCUMENT_POSITION_FOLLOWING;
    assert.ok(recipient.compareDocumentPosition(keypad) & follows);
    assert.ok(keypad.compareDocumentPosition(total) & follows);
    assert.ok(total.compareDocumentPosition(tip) & follows);
    await app.amountKey("5");
    assert.equal(amount.value, "5");
    assert.match(total.parentElement.textContent, /₿ 5/);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: completing the single-tip slide hands the displayed tip off once", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names, start: { address: "@carol", amount: 3 } });
  try {
    const slide = app.button(tipSlide);
    assert.ok(slide && !slide.disabled);
    assert.equal(app.sent.length, 0);
    await app.settle(() => {
      slide.release();
      slide.release();
    });
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.handle, "carol");
    assert.equal(app.sent[0].tip.amount, 3);
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
  } finally { await app.close(); }
});

test("Send: release from before a tip amount or handle edit cannot fund the new tip", async () => {
  const names = tipNames({
    carol: { registered: true, handle: "carol", address: "a".repeat(64) },
    dave: { registered: false, handle: "dave", address: null },
  });
  const app = await harness({ names, start: { address: "@carol", amount: 3 } });
  try {
    const beforeAmount = app.button(tipSlide);
    await app.amountKey("2");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "32");
    await app.settle(() => beforeAmount.release());
    assert.equal(app.sent.length, 0, "release begun at 3 cannot fund 32");
    const beforeHandle = app.button(tipSlide);
    await typeHandle(app, "@dave");
    assert.equal(app.button(tipSlide).disabled, true, "an edited handle needs a route");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    await app.click("Check handle");
    assert.equal(app.button(tipSlide).disabled, false);
    await app.settle(() => beforeHandle.release());
    assert.equal(app.sent.length, 0, "release begun for Carol cannot fund Dave");
    assert.deepEqual(names.calls, [["resolve", "carol"], ["resolve", "dave"]]);
    await app.click(tipSlide);
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.handle, "dave");
    assert.equal(app.sent[0].tip.amount, 32);
  } finally { await app.close(); }
});

test("Send: replacing the wallet invalidates an open single-tip slide", async () => {
  const names = tipNames({ carol: { registered: false, handle: "carol", address: null } });
  const app = await harness({ names, start: { address: "@carol", amount: 3 } });
  try {
    const slide = app.button(tipSlide);
    assert.ok(!slide.disabled);
    await app.setWalletView(makeView("wallet-a", "copy-2", 2));
    assert.equal(app.button(tipSlide).disabled, true);
    await app.settle(() => slide.release());
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: an X tip uses whole sats and keeps warnings beside the keypad", async () => {
  const names = tipNames({ carol: { registered: false, handle: "carol", address: null } });
  const app = await harness({ names, start: { address: "@carol", amount: 30 }, props: { price: 100_000 } });
  try {
    const amount = app.host.querySelector('output[aria-label="Amount"]');
    assert.equal(app.host.querySelector('[aria-label="Currency"]'), null);
    assert.match(amount.parentElement.textContent, /₿/);
    assert.match(app.host.textContent, /\$0\.03/);
    assert.equal(app.button("Decimal point").disabled, true);

    const warning = (text) => [...app.host.querySelectorAll('[role="alert"]')].find((el) => text.test(el.textContent));
    await app.amountKey("0");
    const balance = warning(/^Only ₿ \d+ available$/);
    assert.ok(balance);
    assert.equal(balance.closest(".send-review-receivers"), null);
    assert.equal(amount.value, "30");

    await typeHandle(app, "@not-a-handle");
    const handle = warning(/Not an X handle/);
    assert.ok(handle);
    assert.equal(handle.closest(".send-review-receivers"), null);
    assert.equal(app.button(tipSlide).disabled, true);
  } finally { await app.close(); }
});

test("Send: @handle of a registered wallet pays its kept address as a tip", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.type("@Carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.equal(handleField(app).value, "Carol");
    assert.match(app.host.textContent, new RegExp(`Their wallet · ${"a".repeat(10)}…${"a".repeat(10)}`));
    assert.doesNotMatch(app.host.textContent, /They can claim the tip by signing in with X/);
    assert.equal(app.sent.length, 0, "a handle read on Send is shown, not tipped");
    assert.equal(app.button(tipSlide).disabled, true, "nothing to tip before an amount");
    await app.click(tipSlide);
    assert.equal(app.sent.length, 0);
    await app.amountKey("5");
    assert.match(app.host.textContent, /Their wallet/, "the keypad sets the amount and keeps the row");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 5, registered: true, address: "a".repeat(64), view: SEND_VIEW } }]), "the tip names the wallet its route was read for");
    assert.ok(names.views.length && names.views.every((view) => view === SEND_VIEW), "the route is read in Send's wallet");
  } finally { await app.close(); }
});

// A registered handle this wallet keeps no address for is shown by its
// wallet alone: the check takes no bundle (only `resolve`, which asks the
// tip service by `/names/key`), and the tip, confirmed for the account
// shown, takes it.
test("Send: @handle of a registered wallet with no kept address says the address comes with the tip, and pays the account shown", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: null, user_id: "9", key: "c".repeat(64), name: "Carol", kept: false } });
  const app = await harness({ names, start: { address: "https://wallet.test/#tip=@carol" } });
  try {
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the tip link's check takes no bundle");
    assert.match(app.host.textContent, /Their wallet · address assigned when you tip/);
    assert.doesNotMatch(app.host.textContent, /No linked wallet/);
    await app.amountKey("4");
    assert.deepEqual(names.calls, [["resolve", "carol"]], "an amount takes none either");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 4, registered: true, address: null, view: SEND_VIEW, account: { user_id: "9", key: "c".repeat(64) }, profile: { state: "registered", handle: "carol", name: "Carol", picture: null } } }]), "the tip names the account shown, by its registered name");
  } finally { await app.close(); }
});

// A tip link, or a tip's Check again, opens Send with the handle (`start`).
// The displayed route is ready for the slide once an amount is entered.
test("Send: @handle with no wallet says where the tip waits, and pays escrow", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, start: { address: "@dave", amount: 3 } });
  try {
    assert.equal(handleField(app).value, "dave");
    assert.deepEqual(names.calls, [["resolve", "dave"]], "the handle is checked as Send opens");
    assert.doesNotMatch(app.host.textContent, /They can claim the tip by signing in with X/);
    assert.match(app.host.textContent, /No linked wallet · held by the tip service/, "the row says who holds the tip before confirmation");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "3", "the amount it was opened with");
    assert.equal(app.sent.length, 0, "nothing is tipped when the link opens");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "dave", amount: 3, registered: false, address: null, view: SEND_VIEW } }]));
  } finally { await app.close(); }
});

test("Send: a tip link opens Tip on X with its handle checked", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  // The account's preview answers lowercased: it says nothing of the case.
  names.profile = async (handle) => ({ state: "found", handle, name: "Dave", picture: null });
  const app = await harness({ names, start: { address: "https://wallet.test/#tip=@Dave" } });
  try {
    assert.ok(app.button(tipSlide));
    assert.equal(handleField(app).value, "Dave", "shown as the link writes it, looked up lowercased");
    assert.deepEqual(names.calls, [["resolve", "dave"]]);
    assert.equal(app.button(tipSlide).disabled, true, "the link has no amount");
    assert.equal(app.sent.length, 0, "the link shows the handle, and tips nothing by itself");
  } finally { await app.close(); }
});

test("Send: a tip link pasted into Send to shows its handle as the link writes it", async () => {
  const names = tipNames({ mixedexample: { registered: false, handle: "mixedexample", address: null } });
  names.profile = async (handle) => ({ state: "found", handle, name: "Mixed", picture: null });
  const app = await harness({ names });
  try {
    await app.type("https://wallet.test/#tip=@MixedExample");
    assert.equal(handleField(app)?.value, "MixedExample");
    assert.deepEqual(names.calls, [["resolve", "mixedexample"]]);
  } finally { await app.close(); }
});

// Several payments go on one sigil; a tip is a payment of its own.
test("Send: a handle pasted among payees is refused, and they stay", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, parseRequest: async value => { if (value.startsWith("@")) throw new Error("Not a payment request"); return invoice(value); } });
  try {
    await app.many("Addresses");
    await app.manyPaste("alice, bob @dave");
    assert.deepEqual(app.chips(), ["alice…alice", "bob…bob"]);
    assert.match(app.host.textContent, /@dave: A tip is made on its own/);
    assert.deepEqual(names.calls, [], "the handle is not asked about");
    assert.equal(handleField(app), null);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

// A linked wallet with none of its addresses left for this one: the
// wallet resolves the handle to escrow (`exhausted`), and the row says so.
test("Send: a linked handle with no address free says the tip service holds it, and pays escrow", async () => {
  const names = tipNames({ carol: { registered: false, exhausted: true, handle: "carol", address: null } });
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /No address free · held by the tip service until they claim it/);
    assert.doesNotMatch(app.host.textContent, /No linked wallet/, "the handle has a wallet");
    assert.doesNotMatch(app.host.textContent, /no unique address/);
    await app.amountKey("2");
    assert.equal(app.button(tipSlide).disabled, false, "the escrow route can be paid");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 2, registered: false, address: null, view: SEND_VIEW } }]), "paid into escrow");
  } finally { await app.close(); }
});

test("Send: a handle whose wallet changed is paid anew only once the user asks", async () => {
  const names = tipNames({ carol: Object.assign(new Error("changed"), { namesCode: "key_changed" }) });
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /@carol's wallet changed since you last tipped them/);
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the kept address is not replaced by itself");
    assert.equal(app.sent.length, 0);
    await app.click("Check @carol's new wallet");
    assert.match(app.host.textContent, /Choose an amount/, "nothing to pay before an amount");
    assert.deepEqual(names.calls, [["resolve", "carol"]], "and nothing forgotten");
    await app.amountKey("3");
    await app.click("Check @carol's new wallet");
    assert.deepEqual(names.calls, [["resolve", "carol"], ["forget", "carol"], ["resolve", "carol"]]);
    assert.ok(names.views.every((view) => view === SEND_VIEW), "the forget and the read again are of the wallet that read the handle");
    assert.match(app.host.textContent, /Their wallet/);
    assert.equal(app.sent.length, 0, "checking the new wallet does not pay it");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 3, registered: true, address: "b".repeat(64), view: SEND_VIEW } }]), "the confirmed new wallet is paid");
  } finally { await app.close(); }
});

test("Send: without a names service @handle is no payee, as before", async () => {
  const app = await harness();
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /Not a payment request/);
  } finally { await app.close(); }
});

// X profiles in Tip on X (web/README.md, Tips to X handles): the tip
// service's preview of the handle's X account, looked up once beside the
// handle's route.
const profileOf = (profiles, calls) => async (handle) => {
  calls.push(["profile", handle]);
  return profiles[handle] ?? { state: "unavailable", handle };
};

test("Send: an escrowed tip's handle shows its X profile, which goes with the tip to be kept once paid", async () => {
  const calls = [];
  const names = { ...tipNames({ carol: { registered: false, handle: "carol", address: null } }, calls),
    profile: profileOf({ carol: { state: "found", handle: "CaRol", name: "Carol (the real one)", picture: "https://names.test/profile/carol/picture" } }, calls) };
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.deepEqual(calls, [["profile", "carol"], ["resolve", "carol"]], "one lookup beside the route");
    assert.match(app.host.textContent, /Carol \(the real one\)/);
    assert.match(app.host.textContent, /No linked wallet/);
    const picture = app.host.querySelector("img");
    assert.equal(picture?.getAttribute("src"), "https://names.test/profile/carol/picture");
    await app.click("5");
    await app.click(tipSlide);
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.handle, "carol", "the handle stays the identity");
    assert.equal(app.sent[0].tip.profile.name, "Carol (the real one)", "kept by the wallet once the tip is paid");
    assert.equal(app.sent[0].tip.view, SEND_VIEW, "for the wallet the tip was read for");
  } finally { await app.close(); }
});

test("Send: a registered handle shows the account its address pays, not whoever holds the handle on X now", async () => {
  const calls = [];
  const names = { ...tipNames({ carol: { registered: true, handle: "carol", name: "Carol (registered)", address: "a".repeat(64) } }, calls),
    profile: profileOf({ carol: { state: "found", handle: "CaRol", name: "New owner of @carol", picture: "https://names.test/profile/carol/picture" } }, calls) };
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /Carol \(registered\)/);
    assert.doesNotMatch(app.host.textContent, /New owner of @carol/);
    assert.ok(!app.host.querySelector("img"), "no picture of the handle's current holder");
    assert.match(app.host.textContent, /Their wallet/);
    await app.click("5");
    await app.click(tipSlide);
    assert.equal(app.sent[0].tip.profile.name, "Carol (registered)");
    assert.equal(app.sent[0].tip.profile.picture, null);
  } finally { await app.close(); }
});

test("Send: a picture that does not load leaves a neutral avatar", async () => {
  const calls = [];
  const names = { ...tipNames({ carol: { registered: false, handle: "carol", address: null } }, calls),
    profile: profileOf({ carol: { state: "found", handle: "carol", name: "Carol", picture: "https://names.test/profile/carol/picture" } }, calls) };
  const app = await harness({ names });
  try {
    await app.type("@carol");
    const picture = app.host.querySelector("img");
    assert.ok(picture);
    await app.settle(() => picture.dispatchEvent(new window.Event("error")));
    assert.ok(!app.host.querySelector("img"), "never a broken image");
    assert.ok(app.host.querySelector("[data-avatar=neutral]"));
  } finally { await app.close(); }
});

test("Send: a handle X has no account for is shown and not offered to send", async () => {
  const calls = [];
  const names = { ...tipNames({ ghost: { registered: false, handle: "ghost", address: null } }, calls),
    profile: profileOf({ ghost: { state: "missing", handle: "ghost" } }, calls) };
  const app = await harness({ names });
  try {
    await app.type("@ghost");
    assert.match(app.host.textContent, /No X account called @ghost/);
    assert.doesNotMatch(app.host.textContent, /They can claim the tip by signing in with X/);
    assert.doesNotMatch(app.host.textContent, /No linked wallet/);
    await app.click("5");
    assert.equal(app.button(tipSlide).disabled, true, "nothing to tip");
    await pressTipEnter(app);
    assert.equal(app.sent.length, 0, "Enter tips nothing either");
  } finally { await app.close(); }
});

for (const how of ["unavailable", "failing", "absent"]) {
  test(`Send: a handle that could not be checked on X (${how}) is shown bare and can be tipped`, async () => {
    const calls = [];
    const names = { ...tipNames({ dave: { registered: false, handle: "dave", address: null } }, calls) };
    if (how === "unavailable") names.profile = profileOf({}, calls);
    if (how === "failing") names.profile = async () => { throw new Error("offline"); };
    const app = await harness({ names });
    try {
      await app.type("@dave");
      assert.doesNotMatch(app.host.textContent, /Couldn’t look up this X profile/);
      assert.match(app.host.textContent, /No linked wallet · held by the tip service/, "where the tip goes still shows");
      assert.ok(!app.host.querySelector("img"));
      assert.ok(app.host.querySelector("[data-avatar=neutral]"));
      await app.click("3");
      await app.click(tipSlide);
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].tip.profile, undefined, "nothing to keep for an unchecked handle");
    } finally { await app.close(); }
  });
}

test("Send: Tip on X suggests only handles tipped before, and checks one only when asked", async () => {
  const calls = [];
  const names = { ...tipNames({ carmen: { registered: false, handle: "carmen", address: null }, carl: { registered: false, handle: "carl", address: null } }, calls),
    profile: profileOf({ carmen: { state: "found", handle: "Carmen", name: "Carmen M", picture: null } }, calls) };
  const profiles = { carmen: { handle: "Carmen", name: "Carmen M", picture: false, at: 2 } };
  const app = await harness({ names, props: { tipped: ["carmen", "bob", "cara", "carlos"], profiles } });
  try {
    await openTipForEditing(app, calls);
    await app.amountKey("5");
    assert.ok(handleField(app));
    assert.deepEqual(["Tip Carmen M, @Carmen", "Tip @bob", "Tip @cara"].map((label) => Boolean(app.button(label))), [true, true, true], "the empty field suggests handles tipped before, with their saved names");
    assert.ok(!app.button("Tip @carlos"), "at most three");
    await typeHandle(app, "@CA");
    assert.ok(app.button("Tip Carmen M, @Carmen"), "a tipped handle starting with it");
    assert.ok(!app.button("Tip @bob"), "not one that does not start with it");
    assert.deepEqual(calls, [], "nothing is asked of any server while typing");
    await app.click("Check handle");
    // Not a tipped handle and no answer for it: its reason shows in the row.
    assert.deepEqual(calls, [["profile", "ca"], ["resolve", "ca"]]);
    assert.ok(handleField(app));
    assert.equal(app.sent.length, 0, "a handle that could not be read is not tipped");
    await typeHandle(app, "car");
    await app.click("Tip Carmen M, @Carmen");
    assert.equal(handleField(app).value, "Carmen", "the editable field shows the profile’s handle spelling");
    assert.match(app.host.textContent, /No linked wallet/);
    assert.equal(app.sent.length, 0, "a suggestion is shown, not tipped");
    assert.equal(app.button(tipSlide).disabled, false, "in X's case once found");
    await typeHandle(app, "carl");
    assert.doesNotMatch(app.host.textContent, /No linked wallet/, "an edited handle's route is not shown");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

// A handle pasted whole is read whole: `@` and 15 characters fit the
// field, and one too long is refused, never cut down to another's handle.
test("Send: Tip on X refuses a handle too long rather than tip a shorter one", async () => {
  const calls = [];
  const app = await harness({ names: tipNames({}, calls) });
  try {
    await openTipForEditing(app, calls);
    await app.amountKey("5");
    const field = handleField(app);
    assert.ok(field.maxLength === -1 || field.maxLength >= 16, "the field does not cut a pasted @handle short");
    await typeHandle(app, "@abcdefghijklmno");
    assert.equal(app.button("Check handle").disabled, false, "the 15-character handle pasted with its @");
    assert.equal(app.button(tipSlide).disabled, true, "the route has not been checked");
    await typeHandle(app, "abcdefghijklmnop");
    assert.equal(app.button(tipSlide).disabled, true, "not the first 15 of a longer one");
    assert.ok(!app.button("Check handle") || app.button("Check handle").disabled);
    assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/);
    assert.deepEqual(calls, []);
  } finally { await app.close(); }
});

// The field shows what was typed or pasted, as it was, and is read once:
// a second `@` or a space inside is no handle, never one with them taken
// off.
test("Send: Tip on X refuses a malformed handle as typed", async () => {
  const calls = [];
  const app = await harness({ names: tipNames({ max: { registered: false, handle: "max", address: null } }, calls), props: { tipped: ["max"] } });
  try {
    await openTipForEditing(app, calls);
    await app.amountKey("5");
    const field = handleField(app);
    for (const value of ["@@max", "@ max", "ma x"]) {
      await typeHandle(app, value);
      assert.equal(field.value, value, "shown as typed");
      assert.equal(app.button(tipSlide).disabled, true, value);
      assert.ok(!app.button("Check handle") || app.button("Check handle").disabled, value);
      assert.ok(!app.button("Tip @max"), value);
      assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/, value);
    }
    await typeHandle(app, " @Max ");
    assert.equal(app.button("Check handle").disabled, false, "one @ and the space around it are fine");
    assert.equal(app.button(tipSlide).disabled, true, "the route has not been checked");
    assert.deepEqual(calls, []);
  } finally { await app.close(); }
});

test("Send: without a names service an @handle cannot open Tip on X", async () => {
  const app = await harness();
  try {
    await app.search("@carol");
    assert.equal(app.typedRow(), undefined);
    await app.enter();
    assert.equal(handleField(app), null);
    assert.ok(!app.button(tipSlide));
  } finally { await app.close(); }
});

test("Send: Onboard only funds gifts with a names service, and an @handle opens a separate tip", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.click("Onboard someone new");
    assert.equal(handleField(app), null);
    assert.ok(!app.button("Tip on X"));
    assert.ok(!app.button("Gift link"));
    assert.equal(app.button("Slide to fund gift").disabled, true);
    await app.amountKey("4");
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [4]);
    assert.match(app.host.textContent, /Gift QR for 4/);
    await app.click("Close gift");

    await app.search("@carol");
    assert.match(app.typedRow().textContent, /Tip on X/);
    await app.enter();
    assert.equal(handleField(app).value, "carol");
    assert.match(app.host.textContent, /Their wallet/);
    assert.ok(!app.button("Slide to fund gift"));
    assert.equal(app.sent.length, 0);
    await app.amountKey("5");
    await app.click(tipSlide);
    assert.equal(app.sent[0].tip.handle, "carol");
    assert.equal(app.sent[0].tip.amount, 5);
    assert.deepEqual(app.gifts, [4]);
  } finally { await app.close(); }
});

test("Send: Tip on X offers no list of its own", async () => {
  const names = tipNames({ carol: { registered: false, handle: "carol" } });
  const app = await harness({ names, props: { onTipList: () => {} } });
  try {
    await app.search("@carol");
    await app.enter();
    assert.ok(app.button(tipSlide));
    assert.ok(!app.button("Paste a list"));
  } finally { await app.close(); }
});

test("Send: closing a tip returns to Send to and Onboard starts at zero", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.search("@carol");
    await app.enter();
    await app.amountKey("6");
    const slide = app.button(tipSlide);
    assert.ok(!slide.disabled);
    await app.click("Close tip");
    assert.ok(app.button("Onboard someone new"));
    assert.ok(app.button("Scan"));
    assert.equal(handleField(app), null);
    assert.equal(app.button(tipSlide), undefined);
    await app.settle(() => slide.release());
    await app.click("Onboard someone new");
    assert.equal(handleField(app), null);
    assert.equal(app.headerText(), "Amount to send in ₿: 0 · of ₿ 100 available");
    assert.equal(app.button("Slide to fund gift").disabled, true);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Enter on an edited tip handle checks the route for a separate slide", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await openTipForEditing(app, names.calls);
    await app.amountKey("5");
    await typeHandle(app, "@Carol");
    assert.deepEqual(names.calls, [], "nothing is asked while typing");
    assert.equal(app.button(tipSlide).disabled, true);
    await pressTipEnter(app);
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the first submit reads the route");
    assert.match(app.host.textContent, /Their wallet/);
    assert.equal(app.button(tipSlide).disabled, false);
    assert.equal(app.sent.length, 0);
    await pressTipEnter(app);
    assert.deepEqual(names.calls, [["resolve", "carol"]], "Enter on an already shown route does not read again");
    assert.equal(app.sent.length, 0, "Enter cannot complete the slide");
    await app.click(tipSlide);
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 5, registered: true, address: "a".repeat(64), view: SEND_VIEW } }]));
  } finally { await app.close(); }
});

test("Send: Check handle can show a route at zero without enabling a tip", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await openTipForEditing(app, names.calls);
    await app.amountKey("5");
    await app.click("Delete");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "0");
    await typeHandle(app, "carol");
    assert.equal(app.button(tipSlide).disabled, true);
    await app.click(tipSlide);
    assert.deepEqual(names.calls, [], "the disabled slide reads nothing");
    await app.click("Check handle");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.match(app.host.textContent, /Their wallet/);
    assert.equal(app.button(tipSlide).disabled, true);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a handle entered that X has no account for is shown and not tipped", async () => {
  const calls = [];
  const names = { ...tipNames({ ghost: { registered: false, handle: "ghost", address: null } }, calls),
    profile: profileOf({ ghost: { state: "missing", handle: "ghost" } }, calls) };
  const app = await harness({ names });
  try {
    await openTipForEditing(app, calls);
    await app.amountKey("5");
    await typeHandle(app, "ghost");
    await app.click("Check handle");
    assert.deepEqual(calls, [["profile", "ghost"], ["resolve", "ghost"]]);
    assert.match(app.host.textContent, /No X account called @ghost/);
    assert.equal(app.sent.length, 0);
    assert.equal(app.button(tipSlide).disabled, true, "nothing to tip");
  } finally { await app.close(); }
});

test("Send: a suggestion shows its handle's route for the tip slide", async () => {
  const names = tipNames({ carol: { registered: false, handle: "carol", address: null } });
  const app = await harness({ names, props: { tipped: ["carol"] } });
  try {
    await openTipForEditing(app, names.calls);
    await app.amountKey("4");
    await app.click("Tip @carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.match(app.host.textContent, /No linked wallet · held by the tip service/);
    assert.equal(app.sent.length, 0, "a suggestion only shows");
    await app.amountKey("2");
    await app.click(tipSlide);
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the route shown is tipped, not read again");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 42, registered: false, address: null, view: SEND_VIEW } }]));
  } finally { await app.close(); }
});

// While the read runs the keypad is locked, and a read cancelled before it
// lands tips nothing.
for (const how of ["edited", "closed"]) {
  test(`Send: a tip whose read is cancelled (${how}) sends nothing`, async () => {
    const reading = deferred();
    const calls = [];
    const names = { resolve: async (handle) => {
      calls.push(["resolve", handle]);
      if (handle === EDITED_TIP_START) return { registered: false, handle };
      return reading.promise;
    } };
    const closeRef = { current: null };
    const app = await harness({ names, props: { closeRef } });
    const shown = () => app.host.querySelector('output[aria-label="Amount"]')?.value;
    try {
      await openTipForEditing(app, calls);
      await app.amountKey("5");
      await typeHandle(app, "carol");
      await app.click("Check handle");
      assert.match(app.host.textContent, /Checking @carol…/);
      assert.equal(app.button(tipSlide).disabled, true, "no slide while the check runs");
      await app.amountKey("7");
      assert.equal(shown(), "5", "the keypad is locked while the handle is read");
      if (how === "edited") await typeHandle(app, "caro");
      if (how === "closed") {
        await app.settle(() => closeRef.current());
        assert.ok(app.button("Onboard someone new"), "back to Send to");
      } else {
        await app.amountKey("7");
        assert.equal(shown(), "57", "the keypad is given back at once");
      }
      await app.settle(() => reading.resolve({ registered: true, handle: "carol", address: "a".repeat(64) }));
      assert.deepEqual(calls, [["resolve", "carol"]]);
      assert.equal(app.sent.length, 0, "a cancelled read never tips");
      assert.doesNotMatch(app.host.textContent, /Their wallet/);
    } finally { await app.close(); }
  });
}

test("Send: a tip refused because its route changed requires a new slide", async () => {
  const calls = [];
  let linked = false;
  const names = { calls, resolve: async (handle) => {
    calls.push(["resolve", handle]);
    return linked ? { registered: true, handle, address: "e".repeat(64) } : { registered: false, handle, address: null };
  } };
  let refuse = true;
  const onSend = () => {
    if (!refuse) return { accepted: true };
    refuse = false;
    linked = true;
    return { accepted: false, routeChanged: true, reason: "@erin's tip route changed. Nothing was sent. Check where it goes now, then tip again." };
  };
  const app = await harness({ names, onSend });
  try {
    await app.search("@erin");
    await app.enter();
    await app.amountKey("4");
    const original = app.button(tipSlide);
    await app.click(tipSlide);
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.registered, false, "the route read first");
    assert.deepEqual(calls, [["resolve", "erin"], ["resolve", "erin"]], "read again once refused");
    assert.match(app.host.textContent, /@erin's tip route changed/);
    assert.match(app.host.textContent, /Their wallet · /, "the new route shows");
    assert.equal(app.sent.length, 1, "and is not tipped by itself");
    await app.settle(() => original.release());
    assert.equal(app.sent.length, 1, "stale release cannot use the new route");
    await app.click(tipSlide);
    assert.equal(app.sent.length, 2);
    assert.equal(JSON.stringify(app.sent[1]), JSON.stringify({ tip: { handle: "erin", amount: 4, registered: true, address: "e".repeat(64), view: SEND_VIEW } }));
  } finally { await app.close(); }
});

test("Send: completing the slide immediately hands off the confirmed intent once", async () => {
  const app = await harness();
  try {
    await app.pay("Alice");
    await app.amountKey("5");
    const slide = app.button("Slide to send");
    await app.settle(() => {
      slide.release();
      slide.release();
    });
    assert.equal(app.sent.length, 1);
    assert.ok(!app.button("Cancel sending"));
    const [payment] = app.sent;
    assert.ok(Object.isFrozen(payment.reviewed));
    assert.deepEqual({
      to: payment.reviewed.to,
      amount: payment.reviewed.amount,
      disclosure: { ...payment.reviewed.disclosure },
      view: payment.reviewed.view,
    }, { to: "alice", amount: 5, disclosure: { tell: null, attach: false }, view: SEND_VIEW });
    await app.finishNavigation();
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});

// The browser's back (screen-history.js): each of Send's steps is an entry
// in the browser's history, and back does what the frame's × does there.
test("Send: the browser's back steps back as the frame's × does, a step at a time", async () => {
  const closeRef = { current: null };
  const app = await harness({ browser: true, props: { closeRef } });
  const onSendTo = () => !!app.button("Onboard someone new") && !app.host.querySelector("textarea");
  try {
    await app.travel();
    assert.deepEqual([app.history().depth, app.history().steps], [0, 0], "Send to is the step the frame's × leaves Send from");
    // Send to multiple recipients, then its review.
    await app.payMany("alice", "original");
    await app.travel();
    assert.deepEqual([app.history().depth, app.history().steps], [2, 2], "the review is two steps from Send to");
    assert.equal(app.history().state.glassScreen.depth, 2, "marked in the entry's state");
    assert.equal(app.history().length, 3);
    await app.browserBack();
    assert.ok(app.continueButton(), "back on the page of several recipients");
    assert.equal(app.chips().length, 2, "with the payees chosen");
    assert.equal(app.history().depth, 1);
    await app.browserBack();
    assert.ok(onSendTo(), "then on Send to");
    assert.equal(app.history().depth, 0);
    // The review of one payment.
    await app.pay("Alice"); await app.amountKey("3");
    await app.travel();
    assert.equal(app.history().depth, 1);
    await app.browserBack();
    assert.ok(onSendTo(), "the review goes back to Send to");
    assert.equal(app.draft.current, null, "with nothing kept, as its × does");
    // The scanner, and Enter payment request from it.
    await app.click("Scan");
    await app.travel();
    assert.equal(app.history().depth, 1);
    await app.browserBack();
    assert.ok(onSendTo(), "the scanner goes back to Send to");
    await app.click("Scan"); await app.click("Enter payment request");
    await app.travel();
    assert.equal(app.history().depth, 1, "the request editor is a step of its own");
    await app.browserBack();
    assert.ok(onSendTo(), "it closes back to Send to");
    // Onboard someone new.
    await app.click("Onboard someone new");
    await app.travel();
    assert.equal(app.history().depth, 1);
    await app.browserBack();
    assert.ok(onSendTo());
    assert.equal(app.history().depth, 0);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: the browser's back from a list's review returns to its recipients, removing none", async () => {
  // Without the frame, Send's own × steps back, and a payee's remove × is no step.
  const app = await harness({ browser: true });
  try {
    await app.payMany("alice", "original");
    await app.travel();
    assert.equal(app.history().depth, 2);
    await app.browserBack();
    assert.deepEqual(app.chips().length, 2, "both payees are back as chips");
    await app.browserBack();
    assert.ok(app.button("Onboard someone new"));
    assert.equal(app.history().depth, 0);
  } finally { await app.close(); }
});

test("Send: forward after back opens no review again", async () => {
  const closeRef = { current: null };
  const app = await harness({ browser: true, props: { closeRef } });
  try {
    await app.pay("Alice"); await app.amountKey("3");
    await app.travel();
    await app.browserBack();
    assert.ok(app.button("Onboard someone new"));
    await app.browserForward();
    assert.ok(app.button("Onboard someone new"), "still on Send to");
    assert.ok(!app.button("Slide to send"), "the review stays closed");
    assert.equal(app.history().depth, 0, "the history is back where Send is");
    assert.equal(app.draft.current, null);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});
