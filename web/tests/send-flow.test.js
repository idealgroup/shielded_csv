import { typeAmount } from "./pad-amount.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { webcrypto } from "node:crypto";
import { createRequire } from "node:module";
import { frameToggles, shellActions } from "./shell-actions.js";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { makeView, walletChanged } from "../client/src/wallet-view.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
// Exercise Send's actual state machine, replacing camera/QR/token views
// whose device and network behavior is outside these transition tests.
const source = readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8");
const code = transformSync(`${source}\nif (!testCamera) Scanner = TestScanner; GiftQr = TestGiftQr; UnlockWithdrawals = TestUnlock; export { SendFlow };`, {
  loader: "jsx", format: "cjs", jsxFactory: "h",
}).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
// A motion element keeps its own props (a fullscreen page's role, label and
// tap), less the animation's.
const motionElement = tag => ({ children, initial, animate, exit, transition, custom, layout, variants, onUpdate, onAnimationComplete, ...props }) => React.createElement(tag, props, children);
const motionTags = new Map();
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, motionElement(tag));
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
// What only the payees' extended view holds: the rows, their bins and
// switches, + and Gift's bin.
const EXTENDED = /^(?:(?:Change|Remove) the payment to |Payment to |Add another payee$|Close gift$|Tell .* it was me$|Attach my contact card$)/;
const PAY = /^Pay (.*)$/;

async function harness({ props = {}, book = defaultBook, requested = [], shareCard = false, readShareCard = async () => shareCard, faucet = null, start = {}, compact = false, draft = { current: null }, isGiftSecret = () => false, clipboard = async () => { throw new Error("Clipboard unavailable"); }, withdrawals = {}, lightning = {}, names = null, onSend = () => ({ accepted: true }), parseRequest = async value => {
  if (value === "alice" || value === "original") return invoice(value);
  throw new Error("Not a payment request");
}, recipient = decide(book, requested, parseRequest), onGift = async () => "https://wallet.test/#gift=test", getUserMedia, stored = new Map() } = {}) {
  // `stored`: this browser's storage, shared with an earlier harness.
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const sent = [], gifts = [], shares = [], navigationTimers = new Map(), quoteTimers = new Map();
  let scanner, done = 0;
  // What the next Paste reads in place of `clipboard`: a request a test
  // pastes itself (`type`).
  let pasting = null;
  // Each render's onUnlocked, so a check can answer after Back.
  const checks = [];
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
    navigator: { userAgent: "Test", clipboard: { readText: () => (pasting !== null ? Promise.resolve(pasting) : clipboard()) }, mediaDevices: { getUserMedia } }, localStorage: storage, AbortController, URL, URLSearchParams,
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
    ResizeObserver: class { observe() {} disconnect() {} },
    TestScanner: props => { scanner = props; return React.createElement("section", { "data-scanning": true }, props.close, "Scanning"); },
    TestGiftQr: ({ link, amount, onClose }) => React.createElement("section", { "data-gift-qr": link }, link && `Gift QR for ${amount}`, React.createElement("button", { onClick: onClose }, "Close gift")),
    TestUnlock: ({ onUnlocked }) => { checks.push(onUnlocked); return React.createElement("section", null, "Unlock form", React.createElement("button", { onClick: onUnlocked }, "Post checked")); },
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name === "./contact-book.js") return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name === "./given-gifts.js") return { createGivenGiftStore: () => ({ list: () => [] }) };
      if (name === "./captcha.js") return { GATED: true };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled, type, ...props }) => React.createElement("button", { type: type ?? "button", onClick, disabled, "aria-label": props["aria-label"], "aria-current": props["aria-current"], "aria-pressed": props["aria-pressed"] }, children) };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef }) => React.createElement("input", { "aria-label": label, value, ref: inputRef, onChange: event => onChange(event.target.value) }) };
      // An option of a segmented control is a button "<label>: <option>".
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, onValueChange }) => React.createElement(React.Fragment, null, ...options.map(option => React.createElement("button", { key: option.value, type: "button", "aria-label": `${label}: ${option.label}`, onClick: () => onValueChange(option.value) }))) };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel, disabled, message }) => {
        // As the real control does, keep the last handler it was rendered
        // with: `release` is a drag let go, which the motion library still
        // reports to a control that has been unmounted.
        const latest = React.useRef(onConfirm);
        latest.current = onConfirm;
        // A message over the label (`data-slide-message`), announced as
        // the real control does: an error as an alert.
        return React.createElement("div", { "data-slide": "" },
          React.createElement("button", { ref: node => { if (node) node.release = () => latest.current(); }, onClick: onConfirm, disabled, "data-confirmed-label": confirmedLabel }, label),
          message && React.createElement("span", { role: message.error ? "alert" : "status", "data-slide-message": "" }, message.text));
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), EmptyState: wrapper, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./theme.js") return { readTheme: () => "system", saveTheme: () => {}, watchSystemTheme: () => () => {} };
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("main"); document.body.append(host);
  const header = document.createElement("header"), pane = document.createElement("div"), foot = document.createElement("footer");
  host.append(header, pane, foot);
  const root = createRoot(pane);
  let topVisible;
  // Send with the frame's contacts and settings toggles, which it drives.
  function Frame(props) {
    const [toggles, setToggles] = React.useState(null);
    return React.createElement(React.Fragment, null, frameToggles(React, toggles, "Send settings"), React.createElement(context.module.exports.SendFlow, { ...props, onToggles: setToggles }));
  }
  await act(async () => {
    // Shown for the wallet the tests send from, as the App shows Send.
    root.render(React.createElement(context.module.exports.WalletViewContext.Provider, { value: SEND_VIEW }, React.createElement(Frame, {
      start: { address: "", amount: 0, ...start }, draft, balance: 100, price: 0, header, foot, compact, onFoot() {}, onTop: visible => { topVisible = visible; },
      book, nameAtMailbox, faucet, acceptCards: { on: true, toggle() {} }, actions: { shareCard: readShareCard, setShareCard: async on => { shares.push(on); }, recipient },
      onSend: (payment, onRejected) => { sent.push(payment); return onSend(payment, onRejected); }, onGift: (...args) => { gifts.push(args[0]); return onGift(...args); },
      onGiftLink() {}, onDone: () => { done++; }, ...props,
    })));
    await tick();
  });
  return {
    host, sent, gifts, shares, wallet, draft, done: () => done, topVisible: () => topVisible,
    async postChecked() { assert.ok(checks.length, "unlock step shown"); await this.settle(() => checks.at(-1)()); },
    checkAnswers() { assert.ok(checks.length, "unlock step shown"); checks.at(-1)(); },
    lastCheck() { assert.ok(checks.length, "unlock step shown"); return checks.at(-1); },
    // Scan's page is over the whole screen, outside Send's pane.
    buttons(label) { return [...document.body.querySelectorAll("button")].filter(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    // A kept payment's row ("Payment to …") puts it on the pad: "Change the
    // payment to …" stands for it. Its bin is "Remove the payment to …".
    // Contact, on the landing, lists the contacts, a tap ("Pay …") picking
    // one at once; so does + at the foot of the payments ("Add another
    // payee"). Back under the list is "Close contact picker".
    //
    // The pad shows its payments as one box (`paymentsBox`), their Total, a
    // tap on it opening the extended view: the rows, their bins and switches
    // and +, with Close extended view under them in place of the keys and
    // the slide. A button of the extended view's (`EXTENDED`) looked for on
    // the pad, or any button looked for in the extended view, is looked for
    // in the other view, which then stays on show if it is there.
    button(label) {
      if (label === "Close contact picker") label = "Back to the payment";
      const change = typeof label === "string" && label.match(/^Change the payment to (.*)$/);
      const find = () => this.buttons(label)[0] ?? (change ? this.buttons(`Payment to ${change[1]}`)[0] : undefined);
      return find() ?? (this.expanded() || EXTENDED.test(label) ? this.inOtherView(find) : undefined);
    },
    // The pad's payments box, and whether the payees' extended view is on show.
    paymentsBox() { return host.querySelector("[data-payments-box]")?.closest("button") ?? undefined; },
    expanded() { return !!host.querySelector("[data-payees]"); },
    inOtherView(find) {
      const other = () => (this.expanded() ? this.buttons("Close extended view")[0] : this.paymentsBox());
      if (!other()) return undefined;
      act(() => other().click());
      const found = find();
      if (!found) act(() => other().click());
      return found;
    },
    async showAll() { assert.ok(this.paymentsBox(), "payments box"); await this.click(this.paymentsBox()); },
    async pay(name) { await this.click(`Pay ${name}`); },
    // What Send says: in the slide's label, or the first row of the box a
    // choice goes with (the contacts, a used address's warning).
    message() { return host.querySelector('[role="alert"]')?.textContent; },
    // The landing's latest sends, whose box shows there in place of a pad.
    landing() { return host.querySelector("[data-latest]"); },
    // The message in the slide's label, if one shows.
    slideMessage() { return host.querySelector("[data-slide-message]")?.textContent; },
    // Whether a request or destination field is open.
    field() { return host.querySelector("textarea, input"); },
    // The payees' rows, each with its amount at its end.
    // They are in the extended view, which is opened for them.
    rows() {
      const rows = () => { const found = [...host.querySelectorAll('button[aria-label^="Payment to "]')]; return found.length ? found : undefined; };
      return rows() ?? this.inOtherView(rows) ?? [];
    },
    // The amount on the pad, in ₿, as its figure reads to a screen reader.
    shownAmount() { return host.querySelector(".sr-only")?.textContent.replace(/^₿ /, ""); },
    // The keys are on the pad, out of the extended view.
    async amountKey(key) {
      if (this.expanded()) await this.click("Close extended view");
      return typeAmount(host, key);
    },
    async click(label) {
      // The contacts are a tap away on the landing.
      if (typeof label === "string" && PAY.test(label) && !this.button(label) && this.button("Contact")) await this.click("Contact");
      const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async scan(value) { assert.ok(scanner, "scanner mounted"); await act(async () => { scanner.onResult(value); await tick(); }); },
    // Scan's page, over the whole screen, and a tap on it, which closes it.
    scanPage() { return document.body.querySelector('[role="dialog"][aria-label="Scan a payment request"]'); },
    async closeScanner() { const page = this.scanPage(); assert.ok(page, "scanner open"); await act(async () => { page.click(); await tick(); }); },
    // A withdrawal's address or invoice field.
    async fill(value) {
      const input = host.querySelector("input, textarea"); assert.ok(input, "destination field available");
      const field = input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement : window.HTMLInputElement;
      await act(async () => {
        Object.getOwnPropertyDescriptor(field.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // Paste: what the clipboard holds is read at once, in no field.
    async pasteFromClipboard() {
      if (start.withdraw) return this.type(await clipboard());
      await this.click("Paste");
    },
    // A withdrawal's destination is typed in its field; a payee is pasted.
    async type(value) {
      if (start.withdraw) {
        await this.click("Enter address or invoice"); await this.fill(value); await this.click("Done");
        return;
      }
      pasting = value;
      try { await this.click("Paste"); } finally { pasting = null; }
    },
    // Whether a typed amount's routing fee quote is still waited out.
    quoteWaiting() { return quoteTimers.size; },
    async settleQuote() { await this.settle(() => { for (const [timer, finish] of quoteTimers) { quoteTimers.delete(timer); finish(); } }); },
    async finishNavigation() { await this.settle(() => { for (const [timer, finish] of navigationTimers) { navigationTimers.delete(timer); finish(); } }); },
    async close() { await act(async () => { root.unmount(); await tick(); }); host.remove(); },
  };
}

test("Send: pasted ordinary requests are a row each, the last on the pad, with fixed and open amounts", async () => {
  const app = await harness({
    clipboard: async () => "  https://wallet.test/#pay=alice-fixed  \r\n\r\n web+scsv:bob\r\n cara ",
    parseRequest: async value => {
      if (value === "alice-fixed") return { ...invoice("alice"), amount: 7, memo: "Lunch" };
      return invoice(value);
    },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.rows().filter(row => /₿ 0$/.test(row.textContent)).length, 2, "two rows have no amount yet");
    assert.equal(app.button("Payment to cara…cara").getAttribute("aria-current"), "true", "the last is on the pad");
    assert.equal(app.button("Enter an amount for bob…bob, cara…cara").disabled, true, "no slide while a payment is at ₿ 0");
    await app.click("Change the payment to Alice");
    assert.doesNotMatch(app.host.textContent, /Lunch|courier\.test/, "a row shows neither the request's message nor its courier");
    await app.amountKey("9");
    assert.equal(app.button("Enter an amount for bob…bob, cara…cara").disabled, true, "every payment at ₿ 0 is named");
    await app.click("Change the payment to bob…bob");
    await app.click("Change the payment to cara…cara");
    await app.amountKey("3");
    await app.click("Change the payment to bob…bob");
    await app.amountKey("2");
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
    assert.equal(app.rows().length, 3);
    await app.click(app.rows()[0]);
    assert.equal(app.button("Delete"), undefined, "a request that names its amount takes no keys");
    await app.click(app.rows()[1]); await app.amountKey("21");
    await app.click(app.rows()[2]); await app.amountKey("16");
    assert.match(app.host.textContent, /₿ 56 left after/);
    await app.amountKey("9");
    assert.match(app.rows()[2].textContent, /₿ 16$/, "the other receivers count toward the balance limit");
    assert.match(app.host.textContent, /Total3 payments-₿ 44/, "the Total at the foot of the payments");
    await app.click("Slide to send 3 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, p => p.amount), [7, 21, 16]);
  } finally { await app.close(); }
});

test("Send: a payee may wait at ₿ 0 while another is added or put on the pad; the slide names each one still at ₿ 0", async () => {
  const app = await harness({ clipboard: async () => "bob", parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice");
    await app.click("Add another payee");
    assert.ok(app.button("Close contact picker"), "+ takes a payee at ₿ 0");
    await app.click("Paste");
    assert.equal(app.button("Payment to bob…bob").getAttribute("aria-current"), "true");
    const slide = app.button("Enter an amount for Alice, bob…bob");
    assert.ok(slide, "the slide names both payees at ₿ 0");
    assert.equal(slide.disabled, true);
    await app.click("Change the payment to Alice");
    assert.equal(app.button("Payment to Alice").getAttribute("aria-current"), "true", "another row comes onto the pad with this one at ₿ 0");
    await app.amountKey("4");
    assert.equal(app.button("Enter an amount for bob…bob").disabled, true);
    await app.click("Change the payment to bob…bob");
    await app.amountKey("2");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["alice", 4], ["bob", 2]]);
  } finally { await app.close(); }
});

test("Send: the pad's payments box reads their Total and opens them over the whole card, + only there, a row's tap putting it on the pad and only Close extended view giving the pad back", async () => {
  const app = await harness({ clipboard: async () => "alice\nbob", parseRequest: async value => invoice(value) });
  const has = label => !!app.host.querySelector(`button[aria-label="${label}"]`);
  try {
    await app.pasteFromClipboard();
    assert.ok(has("Delete"), "the pad");
    await app.amountKey("3");
    assert.equal(app.paymentsBox().textContent, "2 payments · ₿ 3", "the box reads how many and their sum");
    assert.ok(!app.host.querySelector('button[aria-label^="Payment to "]'), "no rows on the pad");
    assert.ok(!has("Add another payee"), "nor +");
    await app.showAll();
    assert.ok(!app.paymentsBox(), "expanded, no box");
    assert.equal(app.rows().length, 2, "the payees listed");
    assert.match(app.host.querySelector("[data-payees]").textContent, /Total2 payments-₿ 3/, "the Total row at their foot");
    assert.ok(has("Add another payee"), "+ beside it");
    assert.ok(!has("Delete"), "no keypad");
    assert.ok(!app.host.querySelector("[data-slide]"), "no slide");
    await app.click("Close extended view");
    assert.ok(has("Delete"), "Close extended view gives the pad back");
    assert.ok(!app.host.querySelector("[data-payees]"));
    await app.showAll();
    await app.click("Change the payment to Alice");
    assert.equal(app.button("Payment to Alice").getAttribute("aria-current"), "true", "the row tapped is on the pad");
    assert.ok(app.expanded(), "and the payees stay expanded");
    assert.ok(!has("Delete"), "with no keypad");
    await app.click("Close extended view");
    assert.ok(has("Delete"), "the pad, Alice on it");
    assert.match(app.host.querySelector("header").textContent, /^To Alice/);
    await app.click("Add another payee");
    assert.ok(app.button("Close contact picker"), "+ in the extended view adds a payee");
    await app.click("Close contact picker");
    assert.ok(has("Delete") && !app.expanded(), "Back gives the pad, folded");
  } finally { await app.close(); }
});

test("Send: the pad has whom it pays, the amount and what is left in the top section, the payments box and the slide under it", async () => {
  const app = await harness({ clipboard: async () => "bob", parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice");
    await app.amountKey("2");
    const top = app.host.querySelector("header section");
    assert.equal(top.children[0].textContent, "To Alice", "whom it pays, over the amount");
    assert.equal(top.children[1].querySelector(".sr-only").textContent, "₿ 2", "the amount, centred");
    assert.equal(top.children[2].textContent, "₿ 98 left after", "under it what is left");
    assert.equal(app.paymentsBox().textContent, "1 payment · ₿ 2", "one payee's Total");
    assert.ok(app.host.querySelector("[data-slide]"), "the slide under the keys");
    await app.click("Add another payee");
    await app.type("bob"); await app.amountKey("3");
    assert.equal(app.host.querySelector("header section").children[0].textContent, "To bob…bob", "the payee on the pad");
    assert.equal(app.paymentsBox().textContent, "2 payments · ₿ 5", "several payees' Total");
    assert.match(app.host.querySelector("header").textContent, /₿ 95 left after/);
  } finally { await app.close(); }
});

test("Send: with a price the ₿/$ toggle is beside the payments box", async () => {
  const app = await harness({ props: { price: 100_000 } });
  try {
    await app.pay("Alice");
    assert.ok(app.paymentsBox().parentElement.querySelector('button[aria-label="Currency: $"]'), "in the box's row");
  } finally { await app.close(); }
});

test("Send: a request that fixes its amount has no keys, its amount at the top and the payments box over the slide", async () => {
  const app = await harness({ clipboard: async () => "fixed", parseRequest: async value => ({ ...invoice(value), amount: 7 }) });
  try {
    await app.pasteFromClipboard();
    assert.ok(!app.host.querySelector('button[aria-label="Delete"]'), "no keys");
    assert.equal(app.shownAmount(), "7");
    assert.equal(app.paymentsBox().textContent, "1 payment · ₿ 7");
    assert.ok(app.button("Slide to send"), "the slide under the box");
    assert.match(app.host.querySelector("header").textContent, /₿ 93 left after/);
  } finally { await app.close(); }
  const over = await harness({ clipboard: async () => "fixed", parseRequest: async value => ({ ...invoice(value), amount: 700 }) });
  try {
    await over.pasteFromClipboard();
    assert.match(over.host.querySelector("header").textContent, /Not enough balance/, "an amount past the balance is said, not a negative balance");
    assert.doesNotMatch(over.host.querySelector("header").textContent, /left after/);
  } finally { await over.close(); }
});

test("Send: a contact's address under another mailbox is not named as the contact", async () => {
  const app = await harness({
    clipboard: async () => "forged\nbob",
    parseRequest: async value => value === "forged" ? { ...invoice("alice"), mailbox: "mailbox-of-stranger" } : invoice(value),
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.button("Change the payment to Alice"), undefined, "the forged mailbox is not Alice's");
    assert.ok(app.button("Change the payment to alice…alice"));
  } finally { await app.close(); }
});

test("Send: a pasted list's errors from + name its original entries in the contacts' first row, and leave existing payments intact", async () => {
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
    await app.pay("Alice");
    await app.amountKey("5");
    await app.click("Add another payee");
    await app.pasteFromClipboard();
    assert.equal(app.message(), [
      "Entry 1: Duplicate recipient",
      "Entry 3: Use a Glass payment request",
      "Entry 4: Duplicate recipient",
      "Entry 5: Use a Glass payment request",
    ].join(" · "));
    assert.ok(!app.field(), "Paste opens no field");
    assert.ok(app.button("Close contact picker"), "Alice stays kept on the pad");
    assert.ok(!app.button("Payment to bob…bob"), "nothing of the list is added");
    assert.equal(app.sent.length, 0);

    await app.type("bob\ncara");
    assert.equal(app.message(), undefined, "a list that reads retires the errors");
    await app.click("Remove the payment to cara…cara");
    await app.amountKey("2");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [
      ["alice", 5], ["bob", 2],
    ]);
  } finally { await app.close(); }
});

test("Send: a late pasted list cannot replace recipient selection after leaving it", async () => {
  const parsing = deferred();
  const app = await harness({ clipboard: async () => "alice\nbob", parseRequest: () => parsing.promise });
  try {
    await app.pasteFromClipboard();
    assert.match(app.host.textContent, /Reading request/, "the landing says the list is being read");
    await app.click("Scan");
    await app.settle(() => parsing.resolve(invoice("alice")));
    assert.ok(app.scanPage(), "still scanning");
    assert.equal(app.host.querySelector("textarea"), null);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a list still being read when Back returns to the pad does not land", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "bob\ncara",
    parseRequest: async value => value === "alice" ? invoice("alice") : parsing.promise,
  });
  try {
    await app.pay("Alice");
    await app.amountKey("5");
    await app.click("Add another payee");
    await app.pasteFromClipboard();
    await app.click("Close contact picker");
    await app.settle(() => parsing.resolve(invoice("bob")));
    assert.ok(app.button("Payment to Alice"), "back on the pad with Alice");
    assert.equal(app.button("Payment to bob…bob"), undefined, "the abandoned list adds nothing");
  } finally { await app.close(); }
});

test("Send: a pasted list corrected to one other destination is read on its own", async () => {
  const app = await harness({
    clipboard: async () => "bc1-target\nthanks",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.message(), "Entry 1: Use a Glass payment request · Entry 2: Use a Glass payment request");
    assert.ok(!app.field(), "Paste opens no field");
    await app.type("bc1-target");
    assert.ok(!app.field());
    assert.doesNotMatch(app.host.textContent, /Entry 1/);
    assert.equal(app.button("Paste"), undefined, "the withdrawal is on the pad");
  } finally { await app.close(); }
});

test("Send: a pasted list separates requests with commas", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "nope") throw new Error("Not a payment request");
    return invoice(value);
  } });
  try {
    await app.type("alice, bob,nope , bob");
    assert.equal(app.message(), "Entry 3: Use a Glass payment request · Entry 4: Duplicate recipient");
    assert.ok(!app.field(), "Paste opens no field");
    assert.equal(app.rows().length, 0);
    await app.type("alice, bob\ncara");
    assert.equal(app.rows().length, 3);
  } finally { await app.close(); }
});

test("Send: a comma pasted after a single request is no part of it", async () => {
  const app = await harness();
  try {
    await app.type("alice,");
    assert.equal(app.rows().length, 1);
    assert.ok(app.button("Payment to Alice"));
  } finally { await app.close(); }
});

test("Send: a Bitcoin URI keeps a comma in its label", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,Bob",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.host.querySelector("textarea"), null);
    assert.ok(app.button("Payment to Bitcoin · bc1-target…bc1-target"), "the address is the payee, its label no other");
  } finally { await app.close(); }
});

test("Send: a Bitcoin address already withdrawn to is warned of, and used only when asked for", async () => {
  let copied = "bc1-used";
  const options = {
    clipboard: async () => copied,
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
    assert.equal(app.button("Slide to withdraw"), undefined, "no amount is entered before the choice");
    await app.click("Use a new address");
    assert.doesNotMatch(app.host.textContent, /You already withdrew/);
    assert.equal(app.button("Use anyway"), undefined);
    // The picker stays, to paste or scan the new one.
    copied = "bc1-fresh";
    await app.click("Paste"); await app.amountKey("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0]?.withdraw?.to, "bc1-fresh");
    assert.equal(app.sent[0].withdraw.reuse, undefined);
  } finally { await app.close(); }
  // Use anyway: on to the amount, and the withdrawal says so.
  copied = "bc1-used";
  app = await harness(options);
  try {
    await app.pasteFromClipboard();
    await app.click("Use anyway");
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
    assert.equal(app.message(), "Entry 1: Use a Glass payment request");
    assert.ok(!app.field(), "Paste opens no field");
    assert.equal(app.button("Slide to withdraw"), undefined);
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
      // Two entries: the URI, and what followed its comma.
      assert.match(app.message(), /^Entry 1: Use a Glass payment request( · Entry 2: [^·]*)?$/);
      assert.ok(!app.field(), "Paste opens no field");
      assert.equal(app.button("Slide to withdraw"), undefined);
    } finally { await app.close(); }
  });
}

test("Send: a mistyped request after a Bitcoin URI is named in the slide", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,scsv:bad-request",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.message(), "Entry 1: Use a Glass payment request · Entry 2: Use a Glass payment request");
    assert.ok(!app.field(), "Paste opens no field");
    assert.equal(app.button("Slide to withdraw"), undefined);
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
    assert.match(app.message(), /^Entry 1: Use a Glass payment request( · Entry 2: [^·]*)?$/);
    assert.ok(!app.field(), "Paste opens no field");
    assert.ok(!app.button("Gift link"), "no gift is taken from it");
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
});

test("Send: an invoice the parser refuses after a Bitcoin URI is named in the slide", async () => {
  const expired = `lnbc10u1p${"q".repeat(120)}`;
  const app = await harness({
    clipboard: async () => `bitcoin:bc1-target?label=Alice,${expired}`,
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { available: true, invoice: async () => { throw new Error("invoice expired"); } },
  });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.message(), "Entry 1: Use a Glass payment request · Entry 2: Use a Glass payment request");
    assert.ok(!app.field(), "Paste opens no field");
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
});

test("Send: a recipient added again after a pasted list is refused at the slide", async () => {
  const app = await harness({
    clipboard: async () => "alice\nbob",
    parseRequest: async value => invoice(value),
  });
  try {
    await app.pasteFromClipboard();
    await app.amountKey("2");
    await app.click("Change the payment to Alice");
    await app.amountKey("1");
    await app.click("Add another payee");
    await app.pay("Alice");
    await app.amountKey("3");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Two payments have the same recipient/);
    // The first Alice, by its row's bin.
    await app.showAll();
    await app.click(app.buttons("Remove the payment to Alice")[0]);
    await app.click("Close extended view");
    assert.doesNotMatch(app.host.textContent, /Two payments have the same recipient/, "removing a duplicate retires the refusal");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["bob", 2], ["alice", 3]]);
  } finally { await app.close(); }
});

test("Send: a pasted list none of whose entries read, then one of them alone, is said in the landing's box", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.message(), "Entry 1: Use a Glass payment request · Entry 2: Use a Glass payment request");
    await app.type("not-a-request");
    assert.equal(app.message(), "Not a payment request");
    assert.ok(!app.field(), "Paste opens no field");
    assert.ok(app.button("Paste"), "the landing stays, to paste again");
  } finally { await app.close(); }
});

test("Send: a slide begun before a row was removed cannot send what is left", async () => {
  const app = await harness({
    clipboard: async () => "alice\nbob",
    parseRequest: async value => value === "alice" ? { ...invoice("alice"), amount: 7 } : invoice(value),
  });
  try {
    await app.pasteFromClipboard();
    await app.amountKey("3");
    await app.click("Change the payment to Alice");
    const held = app.button("Slide to send 2 payments");
    await app.click("Remove the payment to bob…bob");
    await app.settle(() => { held.release(); });
    assert.equal(app.sent.length, 0, "the old slide confirmed a batch that no longer exists");
    await app.click("Slide to send");
    assert.deepEqual([app.sent[0].address, app.sent[0].amount], ["alice", 7]);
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
  test(`Send: choosing Onboard discards a late ${isBitcoin ? "Bitcoin" : "ordinary request"} address check`, async () => {
    const addressCheck = deferred();
    const app = await harness({ clipboard: async () => "alice", withdrawals: { available: true, isAddress: () => addressCheck.promise } });
    try {
      await app.pasteFromClipboard();
      await app.click("Onboard"); await app.amountKey("5");
      await app.settle(() => addressCheck.resolve(isBitcoin));
      assert.ok(app.button("Slide to fund gift"), "an earlier request must not replace Gift confirmation");
      assert.deepEqual(app.gifts, []);
      await app.click("Slide to fund gift");
      assert.deepEqual(app.gifts, [5]);
      assert.equal(app.sent.length, 0);
    } finally { await app.close(); }
  });
}

test("Send: opens on Contact, Scan, Paste and Onboard over the latest sends, with no pad, and Paste takes what the clipboard holds onto the pad", async () => {
  let reads = 0;
  const app = await harness({ clipboard: async () => { reads++; return "alice"; } });
  try {
    for (const label of ["Contact", "Scan", "Paste", "Onboard"]) assert.ok(app.button(label), label);
    assert.ok(!app.button("Delete"), "no number pad");
    assert.ok(!app.host.querySelector("[data-slide]"), "no slide with no payee");
    assert.ok(!app.host.querySelector("[data-payees]"), "no payments box yet");
    assert.ok(app.host.querySelector("[data-latest]"), "the latest sends in their place");
    await app.click("Paste");
    assert.equal(reads, 1, "Paste reads the clipboard");
    assert.ok(app.button("Delete"), "the pad, once a payee is in");
    await app.amountKey("5");
    await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 5);
  } finally { await app.close(); }
});

for (const [kind, clipboard, said] of [
  ["an empty", async () => "  \n", "Nothing to paste: copy a payment request first"],
  ["an unreadable", async () => { throw new Error("Clipboard unavailable"); }, "Could not read the clipboard"],
]) {
  test(`Send: Paste from ${kind} clipboard says so in the latest sends' first row (from +, the contacts') and opens no field`, async () => {
    const app = await harness({ clipboard });
    try {
      await app.click("Paste");
      assert.equal(app.message(), said);
      assert.ok(app.host.querySelector("[data-latest]").contains(app.host.querySelector('[role="alert"]')), "in the latest sends' box");
      assert.ok(!app.field(), "Paste opens no field");
      assert.ok(app.button("Contact"), "the landing stays");
      // From + as well, with the payment on the pad kept.
      await app.pay("Alice");
      await app.amountKey("5");
      await app.click("Add another payee");
      await app.click("Paste");
      assert.equal(app.message(), said);
      assert.ok(!app.field(), "Paste opens no field");
      assert.ok(app.button("Close contact picker"), "the contacts stay, Alice kept");
    } finally { await app.close(); }
  });
}

test("Send: the contacts to pay, from Contact and from +, name no courier", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob", card_courier: null };
  const app = await harness({ book: { contacts: [alice, bob], introductions: [] }, parseRequest: async value => invoice(value) });
  try {
    await app.click("Contact");
    const list = () => app.button("Pay Alice").closest("ul");
    assert.ok(app.button("Pay Bob"), "a contact with no courier is listed too");
    assert.doesNotMatch(list().textContent, /courier|Pays directly|no requests/i, "no courier's host, nor that there is none");
    assert.ok(!app.button("Pay Alice").getAttribute("aria-description"), "nor read out");
    await app.pay("Alice");
    await app.click("Add another payee");
    assert.doesNotMatch(list().textContent, /courier|Pays directly|no requests/i, "nor on +");
  } finally { await app.close(); }
});

// The landing's latest sends, as the App gives them, newest first: two
// payments to contacts and a gift still to be claimed.
const LATEST = [
  { id: "3", created: new Date(Date.now() - 60_000).toISOString(), amount: 4, name: "Alice", card: "alice" },
  { id: "gift-g1", created: new Date(Date.now() - 3_600_000).toISOString(), amount: 6, name: "Gift link", gift: { id: "g1", secret: "ab".repeat(16) } },
  { id: "1", created: new Date(Date.now() - 86_400_000).toISOString(), amount: 2, name: "Bob", card: "bob" },
];

test("Send: the landing lists the latest sends as given, newest first, each with whom, when and how much", async () => {
  const app = await harness({ props: { recent: LATEST } });
  try {
    const box = app.landing();
    const rows = [...box.querySelectorAll("li button")];
    assert.deepEqual(rows.map((row) => row.getAttribute("aria-label")), ["Pay Alice ₿ 4 again", "Show the gift of ₿ 6", "Pay Bob ₿ 2 again"]);
    assert.match(rows[0].textContent, /^Alice1 min ago-₿ 4/, "a payment: its name, when, and its amount");
    assert.match(rows[0].querySelector(".text-red-600").textContent, /^-₿ 4$/, "in red");
    assert.match(rows[1].textContent, /^Gift link1 hr ago₿ 6/, "a gift: its amount with no sign");
    assert.ok(!rows[1].querySelector(".text-red-600"), "nor red");
    assert.ok(app.button("Onboard").compareDocumentPosition(box) & window.Node.DOCUMENT_POSITION_FOLLOWING, "under the four buttons");
    assert.equal(app.button("Recently Sent").disabled, false);
  } finally { await app.close(); }
});

test("Send: with no sends yet the box says what the four buttons do, with no heading to open", async () => {
  const app = await harness();
  try {
    assert.equal(app.landing().textContent, "Select a contact, scan a QR code, paste a payment request or create a cash link that anyone can redeem using the onboard button.");
    assert.ok(!app.button("Recently Sent"), "no heading");
    assert.ok(!app.landing().querySelector("ul"), "no rows");
  } finally { await app.close(); }
});

test("Send: a latest payment's tap opens Send again for it, and a gift's opens its code over the landing", async () => {
  const again = [];
  const app = await harness({ props: { recent: LATEST, onPayAgain: (row) => again.push(row) } });
  try {
    await app.click("Pay Bob ₿ 2 again");
    assert.deepEqual(again, [LATEST[2]], "the App opens Send for that contact and amount");
    await app.click("Show the gift of ₿ 6");
    const code = document.body.querySelector("[data-gift-qr]");
    assert.equal(code.getAttribute("data-gift-qr"), `https://wallet.test/#gift=${"ab".repeat(16)}`);
    assert.match(code.textContent, /Gift QR for 6/);
    assert.ok(app.landing(), "over the landing");
    await app.click("Close gift");
    assert.ok(!document.body.querySelector("[data-gift-qr]"), "closed, the landing");
  } finally { await app.close(); }
});

test("Send: the latest sends open over the whole card, as Request's open requests do, with Back under them", async () => {
  const app = await harness({ props: { recent: LATEST } });
  try {
    await app.click("Recently Sent");
    assert.ok(!app.landing(), "the landing makes way");
    for (const label of ["Onboard", "Paste", "Scan", "Contact"]) assert.ok(!app.button(label), `no ${label}`);
    assert.ok(!app.button("Send settings"), "nor the gear");
    assert.equal(app.host.querySelectorAll("li button").length, 3, "every one of them");
    await app.click("Show the gift of ₿ 6");
    assert.ok(document.body.querySelector("[data-gift-qr]"), "a gift's code opens from there too");
    await app.click("Close gift");
    await app.click("Close extended view");
    assert.ok(app.landing(), "Back to the landing");
  } finally { await app.close(); }
});

test("Send: the landing's buttons are Onboard and Paste, then Scan and Contact", async () => {
  const app = await harness();
  try {
    const order = ["Onboard", "Paste", "Scan", "Contact"].map(label => app.button(label));
    for (const [i, button] of order.entries()) assert.ok(button, ["Onboard", "Paste", "Scan", "Contact"][i]);
    for (let i = 1; i < order.length; i++) {
      assert.ok(order[i - 1].compareDocumentPosition(order[i]) & window.Node.DOCUMENT_POSITION_FOLLOWING, `${order[i - 1].textContent} before ${order[i].textContent}`);
    }
  } finally { await app.close(); }
});

test("Send: Onboard, a cash link anyone can redeem, opens the gift pad", async () => {
  const app = await harness();
  try {
    const onboard = app.button("Onboard");
    assert.equal(onboard.getAttribute("aria-label"), "Onboard: a cash link anyone can redeem");
    await app.click(onboard);
    assert.equal(app.host.querySelector("header section").children[0].textContent, "Gift link", "a gift link the payee");
    await app.amountKey("1");
    assert.equal(app.paymentsBox().textContent, "Gift link · ₿ 1", "its box reads it and its amount");
    assert.ok(app.button("Slide to fund gift"), "funded by its slide");
    await app.showAll();
    assert.match(app.host.querySelector("[data-payees]").textContent, /^Gift link/, "the box opens on its row");
    assert.ok(app.host.querySelector('button[aria-label="Close gift"]'), "with its bin");
    assert.ok(!app.host.querySelector('button[aria-label="Add another payee"]'), "and no +: a gift stays alone");
    await app.click("Close extended view");
    assert.ok(app.button("Slide to fund gift"), "back on the gift's pad");
  } finally { await app.close(); }
});

test("Send: a currency toggle is kept in this browser, and the next pad opens in the currency last chosen", async () => {
  const stored = new Map();
  const props = { price: 100_000, balance: 10_000 };
  let app = await harness({ stored, props });
  try {
    await app.pay("Alice");
    assert.equal(app.shownAmount(), "0", "₿ with nothing chosen yet");
    assert.ok(!stored.has("glass_currency"), "nothing kept until a toggle");
    await app.click("Currency: $");
    assert.equal(stored.get("glass_currency"), JSON.stringify("usd"));
  } finally { await app.close(); }
  app = await harness({ stored, props });
  try {
    await app.pay("Alice");
    assert.equal(app.shownAmount(), "$0.00", "a new pad opens in dollars");
    await app.click("Currency: ₿");
    assert.equal(stored.get("glass_currency"), JSON.stringify("btc"));
  } finally { await app.close(); }
  app = await harness({ stored, props });
  try {
    await app.click("Onboard");
    assert.equal(app.shownAmount(), "0", "and in ₿ again, a gift's pad too");
  } finally { await app.close(); }
});

test("Send: an amount under a cent switched to dollars is 0, and one switched back and forth stays as typed", async () => {
  const app = await harness({ props: { price: 100_000, balance: 10_000 } });
  try {
    await app.pay("Alice");
    await app.amountKey("1");
    await app.click("Currency: $");
    assert.equal(app.shownAmount(), "$0.00");
    assert.match(app.host.textContent, /₿ 0/, "the amount in ₿ under it is 0, not 1");
    assert.doesNotMatch(app.host.textContent, /₿ 1(?!\d)/);
    await app.click("Currency: ₿");
    assert.equal(app.shownAmount(), "0");
    for (const key of "1234") await app.amountKey(key);
    assert.equal(app.shownAmount(), "1234");
    await app.click("Currency: $");
    assert.equal(app.shownAmount(), "$1.23");
    await app.click("Currency: ₿");
    assert.equal(app.shownAmount(), "1234", "₿ 1 234 through dollars is ₿ 1 234");
  } finally { await app.close(); }
});

test("Send: Contact, Scan and Onboard open the pad at ₿ 0, the amount typed there", async () => {
  for (const method of ["Contact", "Scan", "Onboard"]) {
    const app = await harness();
    try {
      await app.click(method);
      if (method === "Contact") await app.pay("Alice");
      if (method === "Scan") await app.scan("alice");
      assert.equal(app.shownAmount(), "0");
      await app.amountKey("7");
      assert.equal(app.sent.length, 0);
      if (method === "Onboard") {
        assert.deepEqual(app.gifts, []);
        await app.click("Slide to fund gift");
        assert.deepEqual(app.gifts, [7]);
        assert.ok(app.button("Close gift"), "its code");
        assert.equal(app.button("7"), undefined, "over the landing, which has no keypad");
      } else {
        await app.click("Slide to send");
        assert.equal(app.sent[0].amount, 7);
      }
    } finally { await app.close(); }
  }
});

test("Send: scanning a fixed request replaces the starter amount before confirmation", async () => {
  const app = await harness({ parseRequest: async text => ({ ...invoice(text), amount: 4 }) });
  try {
    await app.amountKey("7"); await app.click("Scan"); await app.scan("fixed");
    assert.equal(app.button("9"), undefined);
    assert.equal(app.sent.length, 0);
    await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 4);
  } finally { await app.close(); }
});

test("Send: Back from choosing the next payee returns to the pad with the last payee kept", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.type("bob"); await app.amountKey("3");
    await app.click("Add another payee");
    assert.equal(app.button("Payment to Alice"), undefined, "choosing: the picker takes the card");
    await app.click("Close contact picker");
    assert.ok(app.button("Payment to Alice") && app.button("Payment to bob…bob"), "both kept payees are back");
    assert.equal(app.button("Payment to bob…bob").getAttribute("aria-current"), "true", "the last one kept is on the pad");
    await app.click("Slide to send 2 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, p.amount])), '[["alice",2],["bob",3]]', "the unfinished choice is dropped");
  } finally { await app.close(); }
});

for (const kind of ["withdrawal"]) {
  test(`Send: an unchecked restored ${kind} cannot join a kept payment after failure`, async () => {
    const status = deferred();
    const draft = { current: null };
    const options = { draft, withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: () => status.promise } };
    const first = await harness(options);
    try {
      await first.pay("Alice"); await first.amountKey("2"); await first.click("Add another payee");
      await first.type("bc1-target");
      await first.amountKey("3");
    } finally { await first.close(); }
    const app = await harness(options);
    try {
      await app.settle(() => status.reject(new Error("Bridge unavailable")));
      await app.click("Close contact picker");
      const confirm = app.button("Slide to send") ?? app.button("Slide to send 2 payments");
      assert.ok(confirm, "kept payment can still be confirmed");
      await app.click(confirm);
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].batch, undefined, "a special payment that never passed validation must not be included in a batch");
      assert.equal(app.sent[0].address, "alice");
      assert.equal(app.sent[0].amount, 2);
    } finally { await app.close(); }
  });
}

test("Send: a restored withdrawal keeps its address and amount when the bridge cannot be reached", async () => {
  const draft = { current: null };
  let reachable = true;
  const options = { draft, withdrawals: { available: true, isAddress: async value => value === "bc1-target", status: async () => {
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
      else await app.pay("Alice");
      await app.amountKey(kind === "batch" ? "2" : "5");
      if (kind === "batch") {
        await app.click("Add another payee"); await app.type("original"); await app.amountKey("3");
      }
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
    assert.deepEqual({ to: first.to, amount: first.amount, disclosure: { ...first.disclosure }, view: first.view }, { to: "alice", amount: 5, disclosure: { tell: 1, attach: false }, view: SEND_VIEW });
    // Refused unmade: the same review slid again is the same intent.
    await app.click("Slide to send");
    assert.equal(app.sent[1].reviewed, first, "the same object, under the same id");
    // Another amount, or another disclosure, is another review.
    await app.amountKey("Delete"); await app.amountKey("6"); await app.click("Slide to send");
    assert.notEqual(app.sent[2].reviewed.id, first.id);
    assert.equal(app.sent[2].reviewed.amount, 6);
    await app.click("Tell Alice it was me"); await app.click("Slide to send");
    assert.equal(app.sent[3].reviewed.disclosure.tell, null, "Tell off: anonymous");
    assert.notEqual(app.sent[3].reviewed.id, app.sent[2].reviewed.id);
  } finally { await app.close(); }
});

test("Send: after a refused disclosure every payee of a batch is decided again before any slide", async () => {
  const answers = [];
  const recipient = (text) => new Promise((resolve) => answers.push({ text, resolve }));
  let rejectSlide;
  const app = await harness({ parseRequest: async (value) => invoice(value), recipient, onSend: (_payment, onRejected) => { rejectSlide = onRejected; return { accepted: true }; } });
  const answerAll = () => app.settle(() => { for (const a of answers.splice(0)) a.resolve({ payee: null, attribution: null, attachable: false, view: SEND_VIEW }); });
  try {
    await app.type("first"); await answerAll(); await app.amountKey("2");
    await app.click("Add another payee");
    await app.type("second"); await answerAll(); await app.amountKey("3");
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

// A payee shown with no one to tell, whom the wallet attributes to a
// contact when it decides again after a refusal, was never shown a Tell:
// it goes anonymously until its pad is opened again.
test("Send: a kept payee whose decision changed since its pad showed it is told nobody until reopened", async () => {
  const strangers = { payee: null, attribution: null, attachable: false, view: SEND_VIEW };
  const toAlice = { payee: { contact: 1, name: "Alice" }, attribution: { contact: 1, name: "Alice" }, attachable: false, view: SEND_VIEW };
  let shop = strangers;
  let rejectSlide;
  const app = await harness({
    parseRequest: async (value) => invoice(value),
    recipient: async (text) => (text === "shop" ? shop : strangers),
    onSend: (_payment, onRejected) => { rejectSlide = onRejected; return { accepted: true }; },
  });
  // Each payee's frozen disclosure, and whether it is told as App reads it.
  const frozen = (n) => JSON.stringify(app.sent[n].batch.map((p) => [p.address, p.reviewed.disclosure, !!p.recipient?.attribution && (p.tell ?? true)]));
  try {
    await app.type("shop"); await app.amountKey("2");
    assert.equal(app.button("Tell Alice it was me"), undefined, "shown with no one to tell");
    await app.click("Add another payee");
    await app.type("other"); await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(0), '[["shop",{"tell":null,"attach":false},false],["other",{"tell":null,"attach":false},false]]');
    shop = toAlice;
    await app.settle(() => rejectSlide({ reason: "Who is told or whether your card goes has changed; nothing was sent", disclosureChanged: true }));
    assert.ok(app.button("Payment to Alice"), "decided again: the shop's request is now Alice's");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(1), '[["shop",{"tell":null,"attach":false},false],["other",{"tell":null,"attach":false},false]]', "never shown a Tell: anonymous");
    await app.settle(() => rejectSlide({ reason: "Could not send payment" }));
    // Opened again, its pad shows the Tell, on by default, and the
    // payment follows it.
    await app.click("Change the payment to Alice");
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "true");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(2), '[["shop",{"tell":1,"attach":false},true],["other",{"tell":null,"attach":false},false]]');
    await app.settle(() => rejectSlide({ reason: "Could not send payment" }));
    await app.click("Tell Alice it was me");
    await app.click("Slide to send 2 payments");
    assert.equal(frozen(3), '[["shop",{"tell":null,"attach":false},false],["other",{"tell":null,"attach":false},false]]', "turned off: anonymous");
  } finally { await app.close(); }
});

for (const delayed of [false, true]) {
  for (const selected of [0, 1, 2, "all removed"]) {
    test(`Send: a ${delayed ? "background" : "synchronous"} queued-row refusal reconciles ${selected === "all removed" ? "an emptied draft" : `selection ${selected}`} immediately`, async () => {
      const reason = "A queued payment was removed. Nothing was sent.";
      const list = ["alice", "original", "third"].map((address, i) => ({
        id: i + 1, address, amount: i + 2, recipient: invoice(address), queued: `q-${i}`, kept: true, intent: {},
      }));
      const removedQueued = selected === "all removed" ? ["q-0", "q-1", "q-2"] : ["q-0"];
      let reject, attempts = 0;
      const app = await harness({ draft: { current: { list, at: selected === "all removed" ? 1 : selected } }, parseRequest: async value => invoice(value), onSend: (_payment, onRejected) => {
        if (++attempts > 1) return { accepted: true };
        reject = onRejected;
        return delayed ? { accepted: true } : { accepted: false, reason, removedQueued };
      } });
      try {
        await app.click("Slide to send 3 payments");
        if (delayed) await app.settle(() => reject({ reason, removedQueued }));
        assert.equal(Boolean(app.button("Change the payment to Alice")), false, "the removed payee leaves the active draft");
        assert.match(app.host.textContent, /A queued payment was removed\. Nothing was sent\./);
        await app.finishNavigation();
        assert.equal(app.done(), 0, "a refused batch stays available to correct");
        if (selected === "all removed") {
          assert.ok(app.landing(), "Send asks who to pay again");
          assert.equal(Boolean(app.button("Slide to send")), false);
          assert.equal(app.draft.current, null);
        } else {
          const expected = selected === 2 ? "third…third" : "original…original";
          assert.ok(app.button(`Change the payment to ${expected}`).getAttribute("aria-current") === "true", "the selected survivor stays selected, or the next survivor replaces a removed selection");
          // The survivor on the pad is read again; its slide waits for the wallet's decision.
          await app.settle(() => {});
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

test("Send: a QR with only whitespace leaves a message and a working scan retry", async () => {
  const app = await harness();
  try {
    await app.click("Scan"); await app.scan("  \n\t ");
    assert.ok(!app.scanPage(), "the stopped scanner closes");
    assert.ok(app.button("Contact"), "back on the landing");
    assert.match(app.host.querySelector('[role="alert"]').textContent, /request|address/i, "the reason");
    assert.ok(app.landing().contains(app.host.querySelector('[role="alert"]')), "in the latest sends' first row");
    await app.click("Scan"); await app.scan("alice");
    assert.ok(app.button("Payment to Alice"), "the scanner can read a subsequent valid request");
  } finally { await app.close(); }
});

test("Send: retrying or reopening Scan after a denial makes a fresh camera request", async () => {
  let requests = 0;
  const app = await harness({ getUserMedia: async () => {
    requests++;
    throw Object.assign(new Error("Blocked"), { name: "NotAllowedError" });
  } });
  try {
    await app.click("Scan");
    const scanner = app.scanPage().querySelector('[aria-label="QR scanner"]');
    const alert = app.scanPage().querySelector('[role="alert"]');
    assert.equal(alert.textContent, "Camera permission denied. If Try again skips the prompt, allow camera access in this site’s browser settings.");
    assert.ok(scanner.contains(alert));
    assert.ok(app.button("Try again").compareDocumentPosition(alert) & window.Node.DOCUMENT_POSITION_FOLLOWING);
    assert.equal(requests, 1, "a denial ends the first attempt");
    await app.click("Try again");
    assert.equal(requests, 2);
    assert.ok(app.scanPage(), "Try again keeps the scanner open");
    await app.closeScanner();
    assert.ok(!app.scanPage(), "a tap on the page closes it");
    assert.ok(!document.body.querySelector('[aria-label="QR scanner"]'));
    await app.click("Scan");
    assert.equal(requests, 3);
  } finally { await app.close(); }
});

test("Send: Onboard opens the pad with a gift link as its payee, alone, and opens the QR over the landing only when funding succeeds", async () => {
  const funding = deferred();
  const app = await harness({ onGift: () => funding.promise });
  try {
    await app.click("Onboard");
    assert.ok(app.button("Close gift"), "the gift link is the payee");
    const row = app.host.querySelector("[data-payees]");
    assert.match(row.textContent, /^Gift link-₿ 0/, "in the extended view's box, with its amount");
    assert.ok(row.contains(app.button("Close gift")), "its bin in its row");
    assert.ok(app.button("Delete"), "the keypad on the pad");
    assert.ok(!app.landing(), "in the landing's place");
    assert.ok(!app.button("Add another payee"), "a gift is made alone");
    for (const label of ["Contact", "Scan", "Paste", "Onboard"]) assert.ok(!app.button(label), `the gift takes ${label}'s place`);
    assert.equal(app.button("Slide to fund gift").disabled, true, "nothing to fund at ₿ 0");
    await app.amountKey("5");
    const canceled = app.button("Slide to fund gift");
    assert.equal(canceled.disabled, false);
    assert.ok(!app.button("Send settings"), "no gear while a gift is the payee");
    await app.click("Close gift");
    assert.ok(app.button("Onboard"), "the landing's buttons again");
    await app.settle(() => canceled.release());
    assert.deepEqual(app.gifts, [], "a slide begun before Close funds nothing");
    await app.click("Onboard");
    assert.equal(app.shownAmount(), "0", "closing it cleared its amount");
    await app.amountKey("5");
    const slide = app.button("Slide to fund gift");
    await app.settle(() => {
      slide.click();
      slide.click();
    });
    assert.deepEqual(app.gifts, [5]);
    assert.equal(app.button("Close gift").disabled, true);
    assert.doesNotMatch(document.body.textContent, /Gift QR/);
    await app.settle(() => funding.resolve("https://wallet.test/#gift=test"));
    assert.match(document.body.textContent, /Gift QR for 5/);
    assert.ok(!app.host.textContent.includes("Gift QR"), "over the whole screen, not in Send's pane");
    assert.ok(app.landing(), "over the landing");
    await app.click("Close gift");
    assert.doesNotMatch(document.body.textContent, /Gift QR/, "closed, the landing");
    await app.pay("Alice");
    assert.equal(app.button("Enter an amount for Alice").disabled, true, "the gift amount belongs only to that gift");
    await app.amountKey("3"); await app.click("Slide to send");
    assert.equal(app.sent[0].amount, 3);
  } finally { await app.close(); }
});

test("Send: a gift follows the amount typed, a slide begun on the old amount funds nothing, and funding errors stay on Send", async () => {
  const funding = deferred();
  const app = await harness({ onGift: () => funding.promise });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    const edited = app.button("Slide to fund gift");
    await app.amountKey("2");
    await app.settle(() => edited.release());
    assert.deepEqual(app.gifts, []);
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [52]);
    await app.settle(() => funding.reject(new Error("Publisher unavailable")));
    assert.match(app.landing().textContent, /Check Activity before trying again/);
    assert.doesNotMatch(document.body.textContent, /Gift QR/);
    assert.ok(app.landing(), "the failed gift is no longer the payee");
    await app.click("Onboard");
    assert.equal(app.button("Slide to fund gift").disabled, true, "a failed attempt does not keep a possibly committed amount ready to send again");
    assert.deepEqual(app.gifts, [52]);
  } finally { await app.close(); }
});

test("Send: Scan opens over the whole screen, and closes back to where it was opened", async () => {
  const app = await harness();
  try {
    await app.click("Scan");
    assert.match(app.scanPage().textContent, /Scan a payment request.*Hold its QR code inside the square/);
    assert.ok(!app.host.contains(app.scanPage()), "over the whole screen, not in Send's pane");
    await app.closeScanner();
    assert.ok(app.button("Contact"), "back on the landing");
    await app.pay("Alice");
    await app.click("Add another payee");
    await app.click("Scan");
    await app.scan("invalid-request");
    assert.ok(!app.scanPage());
    assert.ok(app.button("Close contact picker"), "a scan from + that does not read returns to the contacts");
    const alert = app.host.querySelector('[role="alert"]');
    assert.equal(alert.textContent, "Not a payment request");
    assert.ok(alert.closest("[data-card]"), "as the first row of their box");
    await app.click("Scan");
    await app.closeScanner();
    assert.ok(app.button("Close contact picker"), "closing it returns there too");
    await app.click("Close contact picker");
    assert.equal(app.button("Payment to Alice").getAttribute("aria-current"), "true", "and Back to the pad");
  } finally { await app.close(); }
});

test("Send: a paste's message on the landing is the latest sends' first row, the four buttons keeping their place", async () => {
  const app = await harness({ clipboard: async () => "", props: { recent: LATEST } });
  try {
    const tiles = app.button("Onboard").closest(".grid");
    const landing = tiles.parentElement;
    const children = landing.children.length;
    assert.ok(landing.firstElementChild === tiles, "the buttons first");
    await app.click("Paste");
    const alert = app.host.querySelector('[role="alert"]');
    assert.equal(alert.textContent, "Nothing to paste: copy a payment request first");
    assert.ok(app.landing().contains(alert), "in the latest sends' box");
    assert.ok(alert.compareDocumentPosition(app.button("Recently Sent")) & window.Node.DOCUMENT_POSITION_FOLLOWING, "its first row, over its heading");
    assert.equal(app.host.querySelectorAll('[role="alert"]').length, 1, "and nowhere else");
    assert.ok(landing.firstElementChild === tiles, "no message box over the buttons");
    assert.equal(landing.children.length, children, "nothing added beside the box");
    await app.click("Dismiss");
    assert.ok(!app.host.querySelector('[role="alert"]'), "Dismiss takes it away");
  } finally { await app.close(); }
});

test("Send: the slide's message is gone after its moment, and a newer one replaces an older one", async (t) => {
  const nothing = "Nothing to paste: copy a payment request first";
  const reasons = ["Not a payment request", nothing, nothing];
  const app = await harness({ onSend: (payment, onRejected) => { onRejected({ reason: reasons.shift() }); return { accepted: true }; } });
  await app.pay("Alice"); await app.amountKey("2");
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const wait = async ms => act(async () => { t.mock.timers.tick(ms); await tick(); });
  // A second, and 40 ms a character to read it (`sayFor`).
  const moment = text => Math.min(3000, 1000 + 40 * text.length);
  try {
    await app.click("Slide to send");
    assert.equal(app.slideMessage(), "Not a payment request");
    await wait(1000);
    await app.click("Slide to send");
    assert.equal(app.slideMessage(), nothing, "the newer message in the older one's place");
    assert.equal(app.host.querySelectorAll("[data-slide-message]").length, 1);
    // A second and the time to read it, from when it came: the older
    // one's moment is no longer counted.
    await wait(moment("Not a payment request") - 1000);
    assert.equal(app.slideMessage(), nothing, "the older one's end does not take it away");
    await wait(moment(nothing) - (moment("Not a payment request") - 1000) - 1);
    assert.ok(app.slideMessage(), "still said");
    await wait(1);
    assert.ok(!app.slideMessage(), "gone");
    assert.ok(!app.host.querySelector('[role="alert"]'));
    assert.ok(app.button("Slide to send"), "the slide's own label again");
    await app.click("Slide to send");
    assert.equal(app.slideMessage(), nothing, "the same message, asked again, is said again");
  } finally { await app.close(); }
});

test("Send: a refusal on the pad is said in the slide, not in a box", async () => {
  const app = await harness({ onSend: (payment, onRejected) => { onRejected({ reason: "The courier is busy" }); return { accepted: true }; } });
  try {
    await app.pay("Alice"); await app.amountKey("2");
    await app.click("Slide to send");
    assert.equal(app.slideMessage(), "The courier is busy");
    assert.ok(!app.host.querySelector('[role="alert"]:not([data-slide-message])'), "no box's row says it");
    assert.ok(!app.button("Queue it"), "nothing to queue");
  } finally { await app.close(); }
});

test("Send: a paste clears an earlier request error", async () => {
  const app = await harness({ clipboard: async () => "alice" });
  try {
    await app.click("Scan"); await app.scan("invalid-request");
    assert.match(app.host.textContent, /Not a payment request/);
    await app.click("Paste");
    assert.doesNotMatch(app.host.textContent, /Not a payment request/, "the paste is a new attempt without the previous error");
    assert.ok(app.button("Payment to Alice"));
  } finally { await app.close(); }
});

test("Send: a pasted request that does not read is said in the landing's slide, with no field opened", async () => {
  const app = await harness({ clipboard: async () => "invalid-request" });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.host.querySelector("textarea"), null, "Paste opens no field");
    assert.match(app.host.textContent, /Not a payment request/);
    assert.ok(app.button("Paste"), "the landing stays, to paste or scan again");
  } finally { await app.close(); }
});

test("Send: a withdrawal accepts a destination pasted into its field", async () => {
  let reads = 0;
  const app = await harness({
    start: { withdraw: true },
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
  const app = await harness({ start: { unlock: true, withdraw: true }, withdrawals: { available: true, status: () => status.promise } });
  try {
    assert.equal(Boolean(app.button("Scan")), false);
    assert.equal(Boolean(app.button("Paste")), false);
    assert.match(app.host.textContent, /checking|loading/i);
    assert.ok(app.button("Back"));
    await app.settle(() => status.reject(new Error("Bridge offline")));
    assert.match(app.host.textContent, /Bridge offline/);
    assert.ok(app.button("Retry"));
    app.wallet.withdrawals.status = async () => ({ ...bridge, view: SEND_VIEW, owner: SEND_VIEW.identity, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" });
    await app.click("Retry");
    assert.match(app.host.textContent, /Unlock form/);
    assert.equal(Boolean(app.button("Scan")), false);
    await app.click("Back");
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});

const gated = { ...bridge, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" };
const gatedWithdrawal = (options = {}) => harness({
  start: { withdraw: true, address: "bc1-target", amount: 5 },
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
    await app.click("Back");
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
    await app.click("Back");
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
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, quote: async () => 3 },
  });
  try {
    await app.click("Slide to pay");
    assert.doesNotMatch(app.host.textContent, /Unlock form/);
    assert.equal(app.sent.length, 1);
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "lntbs1amountless", amount: 2, feeCap: 3, budget: 5, view: { ...SEND_VIEW } } });
    assert.equal(app.sent[0].withdraw, undefined, "no withdrawal, so no token");
  } finally { await app.close(); }
});

test("Send: a Bitcoin withdrawal's review shows the bridge's network fee and what the address receives", async () => {
  const types = [];
  const app = await harness({
    start: { withdraw: true, address: "bc1-target" },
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
      start: { withdraw: true, address: "bc1-target" },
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
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS" },
    withdrawals: {
      available: true, isAddress: async value => value === "bc1-target",
      addressType: async value => { types.push(value); return "p2tr"; },
      status: async () => ({ ...bridge, fees: { p2tr: 4 } }),
    },
    lightning: { available: true },
  });
  try {
    await app.amountKey("5");
    assert.ok(app.button("Slide to pay"));
    assert.doesNotMatch(app.host.textContent, /Network fee about|receives about/);
    assert.deepEqual(types, [], "no address type is asked for a Lightning payment");
  } finally { await app.close(); }
});

test("Send: a Lightning invoice that expires on the pad returns to the first step", async () => {
  const invoice = lightningInvoice("lntbs1amountless");
  const app = await harness({
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    lightning: { available: true, invoice: async () => invoice },
  });
  try {
    invoice.expires_at = Math.floor(Date.now() / 1000) - 1;
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /expired\. Paste a new one/);
    assert.ok(app.button("Enter address or invoice"), "a new invoice can be entered from here");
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
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS" },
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
    await app.click("Slide to pay");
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
const slide = app => app.button("Slide to pay");

test("Send: a typed Lightning amount is quoted once, for the amount it settles on", async () => {
  const log = quoteLog();
  const app = await harness({ start: { withdraw: true, address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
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
    start: { withdraw: true, address: "lntbs210n1fixed" },
    lightning: { available: true, quote: fixed.quote, invoice: async value => ({ ...lightningInvoice(value), amount_msat: 21_000 }) },
  });
  try {
    assert.deepEqual(fixed.asked.map(q => q.sats), [21], "an invoice naming its amount");
    assert.equal(invoiced.quoteWaiting(), 0);
  } finally { await invoiced.close(); }

  const reopened = quoteLog(async () => 3);
  const restored = await harness({ start: { withdraw: true, address: "lntbs1amountless", amount: 5 }, lightning: { available: true, quote: reopened.quote } });
  try {
    assert.deepEqual(reopened.asked.map(q => q.sats), [5], "a review reopened with its amount");
    assert.equal(restored.quoteWaiting(), 0);
  } finally { await restored.close(); }

  const retried = quoteLog(async (sats, n) => { if (n === 1) throw new Error("Lightning payout service is busy"); return 2; });
  const app = await harness({ start: { withdraw: true, address: "lntbs1amountless" }, lightning: { available: true, quote: retried.quote } });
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
  const app = await harness({ start: { withdraw: true, address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
  await app.click("4");
  assert.equal(app.quoteWaiting(), 1);
  await app.close();
  assert.equal(app.quoteWaiting(), 0, "the wait is cancelled");
  assert.deepEqual(log.asked, []);
});

test("Send: a routing fee quote for an earlier amount is never shown", async () => {
  const answers = [deferred(), deferred()];
  const log = quoteLog((sats, n) => answers[n - 1].promise);
  const app = await harness({ start: { withdraw: true, address: "lntbs1amountless" }, lightning: { available: true, quote: log.quote } });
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
    await app.click("Slide to pay");
    assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "lntbs1amountless", amount: 26, feeCap: 4, budget: 30, view: { ...SEND_VIEW } } });
  } finally { await app.close(); }
});

for (const failure of ["unreachable", "sub-satoshi amount", "expired"]) {
  test(`Send: ${failure} Lightning invoice cannot start a payment`, async () => {
    const app = await harness({
      start: { withdraw: true, address: "lntbs1amountless" },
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
        await app.click("1"); await app.settleQuote(); await app.click("Slide to pay");
      }
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to pay")), false, "a refused invoice returns to recipient selection");
      assert.match(app.host.textContent, failure === "unreachable" ? /Lightning cannot be reached/ : failure === "sub-satoshi amount" ? /invoice for whole sats/ : /invoice has expired/);
      assert.ok(app.button("Scan"), "a replacement invoice can be selected");
    } finally { await app.close(); }
  });
}

test("Send: choosing Onboard discards a late Lightning invoice read", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "lntbs1amountless",
    lightning: { available: true, invoice: () => parsing.promise },
  });
  try {
    await app.pasteFromClipboard();
    await app.click("Onboard"); await app.amountKey("5");
    await app.settle(() => parsing.resolve(lightningInvoice("lntbs1amountless")));
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(Boolean(app.button("Slide to pay")), false);
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [5]);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Lightning preview checks the Lightning payout service's network before confirmation", async () => {
  const networks = [];
  const app = await harness({
    start: { withdraw: true, address: "lnbc1amountless" },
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
    assert.equal(Boolean(app.button("Slide to pay")), false);
    assert.equal(app.sent.length, 0);
    assert.ok(app.button("Scan"), "a same-network replacement can be selected");
  } finally { await app.close(); }
});

test("Send: the Lightning payout service's limits refuse an amount before confirmation", async () => {
  const app = await harness({
    start: { withdraw: true, address: "lntbs1amountless" },
    lightning: { available: true, terms: async () => ({ ...payoutTerms, min_sats: 10, max_sats: 50 }) },
  });
  try {
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Pay at least ₿ 10 over Lightning/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Pay at most ₿ 50 over Lightning at a time/);
  } finally { await app.close(); }
});

test("Send: no slide is taken while the Lightning payout service's terms are read", async () => {
  const terms = deferred();
  const app = await harness({
    start: { withdraw: true, address: "lntbs1amountless" },
    lightning: { available: true, terms: () => terms.promise },
  });
  try {
    await app.click("5");
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Checking Lightning/);
    await app.settle(() => terms.resolve(payoutTerms));
    await app.click("Slide to pay");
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
      start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
      lightning: { available: true, address: async () => payRequest(), terms: () => terms.promise },
    });
    try {
      await app.settle(() => terms.reject(failure === "wallet changed" ? walletChanged() : new Error("The Lightning payout service did not answer")));
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to pay")), false);
      assert.match(app.host.textContent, failure === "wallet changed" ? /Wallet changed; retry with the current wallet/ : /Lightning payout service did not answer/);
      assert.ok(app.button("Scan"), "another destination can be chosen");
    } finally { await app.close(); }
  });
}

test("Send: Lightning needs no bridge, and Bitcoin withdrawals need no payout service", async () => {
  const lightningOnly = await harness({ start: { withdraw: true, address: "lntbs1amountless" }, lightning: { available: true } });
  try {
    assert.ok(lightningOnly.button("Slide to pay"));
  } finally { await lightningOnly.close(); }
  const bitcoinOnly = await harness({
    start: { withdraw: true, address: "lntbs1amountless" },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    lightning: { invoice: async () => assert.fail("no invoice is read without a Lightning payout service") },
  });
  try {
    assert.equal(Boolean(bitcoinOnly.button("Slide to pay")), false);
    assert.match(bitcoinOnly.host.textContent, /Enter a Bitcoin address/);
  } finally { await bitcoinOnly.close(); }
});

test("Send: paying a contact tells them who paid unless the payer turns it off", async () => {
  for (const tell of [true, false]) {
    const app = await harness();
    try {
      await app.pay("Alice"); await app.amountKey("5");
      assert.ok(app.button("Tell Alice it was me"), "a contact's card offers the switch");
      assert.ok(app.button("Change the payment to Alice"));
      if (!tell) await app.click("Tell Alice it was me");
      await app.click("Slide to send");
      assert.equal(app.sent[0].address, "alice");
      assert.equal(app.sent[0].tell, tell, tell ? "told by default" : "anonymous once turned off");
    } finally { await app.close(); }
  }
});

test("Send: a request a contact sent offers the opt-in, and one nobody vouches for does not", async () => {
  const app = await harness({ requested: [{ request: "alice-request", from: 1, fromName: "Alice", address: "a1" }], parseRequest: async value => invoice(value) });
  try {
    await app.type("alice-request"); await app.amountKey("5");
    assert.ok(app.button("Tell Alice it was me"));
    assert.ok(app.button("Change the payment to Alice"));
    await app.click("Slide to send");
    assert.equal(app.sent[0].tell, true, "told by default");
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
    assert.equal(app.button("Tell Carol it was me"), undefined);
    assert.ok(app.button("Change the payment to Alice"));
    await app.click("Slide to send");
    assert.equal(app.sent[0].tell, true);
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
    assert.equal(app.button("Change the payment to Carol"), undefined, "not the contact that passed it on");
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
    assert.ok(app.button("Change the payment to Alice"));
    assert.ok(app.button("Change the payment to bob…bob"));
    await app.click("Change the payment to Alice");
    assert.equal(app.button("Tell Alice it was me"), undefined, "a pasted payment is told nobody, as before");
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
  // The clipboard gives the list once: the Paste that opens the field to
  // type the shop's request in reads nothing.
  const lists = ["alice\nbob"];
  const { late, aliceAnswer, shopAnswer, options } = replaced({ clipboard: async () => lists.shift() ?? "" });
  const app = await harness(options);
  try {
    await app.pasteFromClipboard();
    // Alice's pasted payment is on the pad, the wallet not yet answered.
    await app.click("Remove the payment to alice…alice");
    await app.amountKey("5");
    await app.click("Add another payee");
    await app.type("shop");
    await app.settle(() => late.alice.resolve(aliceAnswer));
    await app.settle(() => late.shop.resolve(shopAnswer));
    // Asserted as booleans: a failing comparison would print the element.
    assert.equal(app.button("Change the payment to Alice"), undefined, "Alice's answer is for her request alone");
    assert.equal(app.button("Tell Alice it was me"), undefined);
    assert.ok(app.button("Change the payment to Shop"), "the shop's answer names its payment");
    assert.ok(app.button("Tell Shop it was me"));
  } finally { await app.close(); }
});

test("Send: an answer for a request replaced since names no pasted payment", async () => {
  const lists = ["alice\nbob", "shop\ncara"];
  const { late, aliceAnswer, shopAnswer, options } = replaced({ clipboard: async () => lists.shift() });
  const app = await harness(options);
  try {
    await app.pasteFromClipboard();
    await app.amountKey("5");
    await app.click("Remove the payment to alice…alice");
    // The shop's pasted payment comes onto the pad in its place.
    await app.amountKey("5");
    await app.click("Add another payee");
    await app.pasteFromClipboard();
    await app.settle(() => late.alice.resolve(aliceAnswer));
    await app.settle(() => late.shop.resolve(shopAnswer));
    await app.click("Change the payment to cara…cara");
    assert.equal(app.button("Change the payment to Alice"), undefined, "Alice's answer is for her request alone");
    assert.ok(app.button("Change the payment to Shop"), "the shop's answer names its payment");
  } finally { await app.close(); }
});

test("Send: the gear shows on the landing alone, its settings hold the attach-by-default switch, and Close goes back to the landing", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.click("Contact");
    assert.equal(app.button("Attach my card by default"), undefined, "the contacts card does not have it");
    assert.ok(!app.button("Send settings"), "no gear in the contacts");
    await app.click("Back to the payment");
    await app.click("Send settings");
    assert.ok(!app.button("Send settings"), "nor while the settings show");
    assert.ok(app.button("Close settings"), "Close under the box");
    assert.ok(!app.button("Contact"), "the settings take the landing's place");
    await app.click("Attach my card by default");
    assert.equal(JSON.stringify(app.shares), "[true]");
    await app.click("Attach my card by default");
    assert.equal(JSON.stringify(app.shares), "[true,false]");
    await app.click("Close settings");
    assert.ok(app.button("Contact") && app.button("Send settings"), "the landing again, with its gear");
    await app.pay("Alice");
    assert.ok(!app.button("Send settings"), "no gear once a payee is in");
  } finally { await app.close(); }
  const stranger = await harness({ parseRequest: async value => invoice(value) });
  try {
    await stranger.type("someone-else"); await stranger.amountKey("5");
    assert.equal(stranger.button("Attach my card by default"), undefined, "not on the pad");
  } finally { await stranger.close(); }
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

test("Send: Settings opened directly read the setting first, so the first tap turns it the other way", async () => {
  const app = await harness({ shareCard: true, parseRequest: async value => invoice(value) });
  try {
    await app.click("Send settings");
    assert.equal(app.button("Attach my card by default").getAttribute("aria-pressed"), "true");
    await app.click("Attach my card by default");
    assert.equal(JSON.stringify(app.shares), "[false]");
  } finally { await app.close(); }
});

test("Send: a contact whose acceptance is not confirmed yet is neither told nor offered a card", async () => {
  const app = await harness({ shareCard: true, book: { contacts: [{ ...alice, unconfirmed: true }], introductions: [] } });
  try {
    await app.pay("Alice"); await app.amountKey("5");
    assert.equal(app.button("Tell Alice it was me"), undefined);
    assert.equal(app.button("Attach my contact card"), undefined, "the wallet attaches no card to an accepted contact");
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
    await gift.click("Onboard"); await gift.amountKey("5");
    assert.equal(gift.button("Attach my contact card"), undefined);
  } finally { await gift.close(); }
  const withdrawal = await harness({
    shareCard: true, start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS" },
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

test("Send: a later pad's default applies only to that payee", async () => {
  let setting = false;
  const app = await harness({ readShareCard: async () => setting, parseRequest: async value => invoice(value) });
  try {
    await app.type("first"); await app.amountKey("2");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "false");
    await app.click("Add another payee");
    setting = true;
    await app.type("second"); await app.amountKey("3");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, p => p.attach), [false, true]);
  } finally { await app.close(); }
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

test("Send: the attach switch belongs to its own payment among several", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.type("first"); await app.click("Attach my contact card"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.type("second"); await app.amountKey("3");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "false", "the next payee starts from the setting");
    await app.click("Add another payee");
    await app.pay("Alice"); await app.amountKey("1");
    await app.click("Payment to first…first"); await app.click("Change the payment to first…first");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "brought back as it was set");
    await app.click("Slide to send 3 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, p.attach])), '[["first",true],["second",false],["alice",false]]');
  } finally { await app.close(); }
});

// A pasted list of fixed amounts can be slid for from its first pad, so
// an entry whose pad was never opened has had no switch shown: it carries
// the least disclosure, whatever the sharing setting or Tell's default.
test("Send: a pasted payment whose pad was never opened goes anonymously with no card", async () => {
  const parseRequest = async value => {
    const fixed = value.match(/^(.*)-fixed$/);
    if (fixed) return { ...invoice(fixed[1]), amount: 4 };
    return invoice(value);
  };
  // What each payment tells the wallet: Tell as App's onSend reads it (a
  // payee the wallet attributes it to, the switch on unless turned off),
  // and Attach as passed.
  const disclosed = app => JSON.stringify(app.sent[0].batch.map(p => [p.address, !!p.recipient?.attribution && (p.tell ?? true), p.attach]));
  // The intent each payment is made as, frozen by the slide.
  const frozen = app => JSON.stringify(app.sent[0].batch.map(p => p.reviewed.disclosure));
  for (const open of [false, true]) {
    // Alice is a contact, so her pad (the last pasted, on the pad) offers
    // no Attach; Bob is not one.
    const app = await harness({ shareCard: true, parseRequest, clipboard: async () => "bob-fixed\nalice-fixed" });
    try {
      await app.pasteFromClipboard();
      assert.equal(app.button("Attach my contact card"), undefined, "Alice's pad shows no Attach");
      if (open) {
        await app.click("Change the payment to bob…bob");
        assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "Bob's pad shows the setting");
      }
      await app.click("Slide to send 2 payments");
      assert.equal(disclosed(app), open
        ? '[["bob-fixed",false,true],["alice-fixed",false,false]]'
        : '[["bob-fixed",false,false],["alice-fixed",false,false]]', open ? "opened, Bob gets what his pad showed" : "Bob's pad was never opened");
      assert.equal(frozen(app), open
        ? '[{"tell":null,"attach":true},{"tell":null,"attach":false}]'
        : '[{"tell":null,"attach":false},{"tell":null,"attach":false}]');
    } finally { await app.close(); }
  }
  // Bob's pad shown and Alice's never: Alice, a contact whose typed request
  // would offer Tell on by default, is told nothing.
  const app = await harness({ shareCard: true, parseRequest, clipboard: async () => "alice-fixed\nbob-fixed" });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true");
    await app.click("Slide to send 2 payments");
    assert.equal(disclosed(app), '[["alice-fixed",false,false],["bob-fixed",false,true]]');
    assert.equal(frozen(app), '[{"tell":null,"attach":false},{"tell":null,"attach":true}]');
    assert.equal(app.sent[0].batch[0].tell, false, "an unopened entry sends Tell off explicitly");
  } finally { await app.close(); }
});

test("Send: + adds another payee, a payee's row puts it on the pad, and its bin removes it", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    assert.equal(app.buttons("Pay Alice").length, 0, "the contacts are behind Contact");
    await app.click("Contact");
    await app.click("Pay Alice"); await app.amountKey("2");
    assert.equal(app.button("Payment to Alice").getAttribute("aria-current"), "true", "the payee is on the pad");
    assert.ok(app.button("Remove the payment to Alice"), "a row's bin is always there");
    assert.match(app.host.textContent, /Total1 payment-₿ 2/, "a single payee has the Total row: 1 payment");
    assert.match(app.host.textContent, /₿ 98 left after/);
    await app.click("Add another payee");
    assert.ok(app.button("Close contact picker"), "choosing the next payee");
    assert.equal(app.button("Onboard"), undefined, "a gift is made on its own, not among payments kept");
    assert.ok(app.button("Scan") && app.button("Paste"), "Scan and Paste under the contacts");
    assert.ok(app.buttons("Pay Alice")[0], "a contact paid already can be paid again");
    assert.equal(app.button("Payment to Alice"), undefined, "the list takes the payments' place while choosing the next");
    assert.equal(app.button("Delete"), undefined, "and the pad's");
    await app.type("bob"); await app.amountKey("3");
    assert.equal(app.button("Payment to bob…bob").getAttribute("aria-current"), "true", "the new payee is on the pad");
    assert.match(app.host.textContent, /Total2 payments-₿ 5/);
    await app.click("Payment to Alice");
    assert.equal(app.button("Payment to Alice").getAttribute("aria-current"), "true", "a tap puts a payee on the pad");
    await app.click("Remove the payment to Alice");
    assert.equal(app.button("Payment to Alice"), undefined);
    assert.equal(app.button("Payment to bob…bob").getAttribute("aria-current"), "true", "the next comes onto the pad");
    await app.click("Remove the payment to bob…bob");
    assert.equal(app.button("Payment to bob…bob"), undefined, "every payment is dropped");
    assert.ok(app.button("Contact"), "back on the landing");
    assert.ok(!app.button("Delete"), "with no pad");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Add lists every contact, the same one again included, and a second payment to it is its own row", async () => {
  const app = await harness();
  try {
    await app.pay("Alice"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.pay("Alice"); await app.amountKey("3");
    assert.equal(app.rows().length, 2);
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["alice", 2], ["alice", 3]]);
  } finally { await app.close(); }
});

test("Send: the switch belongs to its own payment among several", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.type("original"); await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, !!p.tell])), '[["alice",true],["original",false]]');
  } finally { await app.close(); }
});

test("Send: a payee brought back onto the pad keeps its own switch", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob" };
  const app = await harness({ book: { contacts: [alice, bob], introductions: [] }, parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.click("Tell Alice it was me"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.pay("Bob"); await app.amountKey("3");
    await app.click("Payment to Alice"); await app.click("Change the payment to Alice");
    await app.click("Slide to send 2 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, !!p.tell])), '[["alice",false],["bob",true]]');
  } finally { await app.close(); }
});

test("Send: a contact that has not accepted yet is paid like any other", async () => {
  const pending = { ...alice, pending: true };
  const app = await harness({ book: { contacts: [pending], introductions: [] } });
  try {
    await app.click("Contact");
    assert.ok(app.button("Pay Alice"));
    assert.match(app.host.textContent, /Added/);
  } finally { await app.close(); }
});

test("Send: a scanned request link pays its request, and a bare address is no longer a payment", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "alice") return invoice(value);
    throw new Error("malformed payment request");
  } });
  try {
    await app.click("Scan");
    await app.scan("web+scsv:alice");
    await app.amountKey("5");
    assert.ok(app.button("Slide to send"), "a web+scsv link reads as its request");
    await app.click("Slide to send");
    assert.equal(app.sent[0].address, "alice");
  } finally { await app.close(); }
  const bare = await harness({ parseRequest: async () => { throw new Error("malformed payment request"); } });
  try {
    await bare.click("Scan");
    await bare.scan("ab".repeat(32));
    assert.match(bare.host.textContent, /Not a payment request/);
    assert.equal(bare.button("Slide to send"), undefined);
  } finally { await bare.close(); }
});

test("Send: Contact lists the contacts with no + and Back under them, which goes back to the landing", async () => {
  const app = await harness();
  try {
    await app.click("Contact");
    assert.ok(app.button("Pay Alice"));
    assert.ok(!app.button("Add contact"), "contacts are added in the contact book");
    assert.ok(!app.landing(), "the list takes the landing's place");
    for (const label of ["Scan", "Paste", "Onboard"]) assert.ok(!app.button(label), `no ${label} beside the contacts`);
    await app.click("Close contact picker");
    assert.ok(app.landing(), "back on the landing");
    await app.pay("Alice");
    assert.equal(app.shownAmount(), "0", "the pad, from ₿ 0");
    assert.equal(app.button("Enter an amount for Alice").disabled, true);
  } finally { await app.close(); }
});

test("Send: Back under the pad drops the payment and leaves no draft, and closes a gift the same way", async () => {
  const app = await harness();
  try {
    await app.pay("Alice");
    await app.amountKey("5");
    assert.ok(app.draft.current, "the payment is a draft while it shows");
    await app.click("Back to Send");
    assert.ok(app.landing(), "back on the landing");
    assert.equal(app.draft.current, null, "nothing kept for the next Send");
    await app.click("Onboard");
    await app.amountKey("3");
    await app.click("Back to Send");
    assert.ok(app.landing(), "Back closes the gift too");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: an empty contact book says so where the contacts would be", async () => {
  const app = await harness({ book: { contacts: [], introductions: [] } });
  try {
    await app.click("Contact");
    assert.match(app.host.textContent, /No contacts yet/);
    assert.ok(!app.button("Add contact"));
  } finally { await app.close(); }
});

test("Send: a Lightning invoice naming its amount fixes the pad to it", async () => {
  const app = await harness({
    start: { withdraw: true, address: "lntbs210n1fixed" },
    lightning: { available: true, quote: async () => 3, invoice: async value => ({ ...lightningInvoice(value), amount_msat: 21_000 }) },
  });
  try {
    assert.equal(Boolean(app.button("5")), false, "the fixed invoice hides the keypad");
    assert.deepEqual([...app.host.querySelectorAll("dd")].map(el => el.textContent.match(/[0-9]+/g)?.join("")), ["21", "3", "24"]);
    await app.click("Slide to pay");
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
      start: { withdraw: true, address: `${prefix}Refund@lnurl.mutinynet.com` },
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
      await app.click("Slide to pay");
      assert.equal(app.sent.length, 1);
      assert.deepEqual(JSON.parse(JSON.stringify(app.sent[0])), { lightning: { to: "refund@lnurl.mutinynet.com", amount: 45, feeCap: 0, view: { ...SEND_VIEW }, metadata: payRequest().metadata } }, "the Lightning payout service fetches the invoice, under the details shown");
      assert.equal(asked.length, 1, "the pad asks once");
    } finally { await app.close(); }
  });
}

test("Send: the Lightning address shown and paid is the one entered, whatever the lookup's answer names", async () => {
  const app = await harness({
    start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
    lightning: { available: true, address: async () => payRequest({ address: "mallory@example.com" }) },
  });
  try {
    assert.match(app.host.textContent, /Lightning · refund@lnurl\.mutinynet\.com/);
    assert.doesNotMatch(app.host.textContent, /mallory/);
    await app.click("4"); await app.click("5");
    await app.settleQuote();
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].lightning.to, "refund@lnurl.mutinynet.com");
  } finally { await app.close(); }
});

test("Send: a Lightning address's own limits refuse an amount before confirmation", async () => {
  const app = await harness({
    start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
    lightning: { available: true, address: async () => payRequest({ min_msat: 10_000, max_msat: 50_000 }) },
  });
  try {
    assert.match(app.host.textContent, /₿ 10 to ₿ 50/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /takes at least ₿ 10/);
    await app.click("5");
    await app.settleQuote();
    await app.click("Slide to pay");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /takes at most ₿ 50/);
  } finally { await app.close(); }
});

for (const failure of ["unreachable", "refused", "no payout service"]) {
  test(`Send: a Lightning address that is ${failure} cannot start a payment`, async () => {
    const app = await harness({
      start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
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
      assert.equal(Boolean(app.button("Slide to pay")), false);
      assert.match(app.host.textContent, {
        unreachable: /Could not reach refund@lnurl\.mutinynet\.com/,
        refused: /refund@lnurl\.mutinynet\.com: Unknown user/,
        "no payout service": /Lightning cannot be reached/,
      }[failure]);
      assert.ok(app.button("Scan"), "another destination can be chosen");
    } finally { await app.close(); }
  });
}

test("Send: an e-mail-like text is not a Lightning address where Lightning is unavailable", async () => {
  const app = await harness({ start: { address: "refund@lnurl.mutinynet.com" }, withdrawals: { available: true } });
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
    await app.click("Onboard"); await app.amountKey("5");
    await app.settle(() => reading.resolve(payRequest()));
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(Boolean(app.button("Slide to pay")), false);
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
const tipNames = (answers, calls = []) => ({
  calls,
  resolve: async (handle) => {
    calls.push(["resolve", handle]);
    const answer = answers[handle];
    if (answer instanceof Error) throw answer;
    return answer;
  },
  forget: async (handle) => { calls.push(["forget", handle]); delete answers[handle].namesCode; answers[handle] = { registered: true, handle, address: "b".repeat(64) }; return true; },
});

// Gift's row where there is a names service: its switch, and Tip on X's
// field, typed into as a person does.
const tipSwitch = (app) => ["Gift link", "Tip on X"].map((label) => app.button(label)?.getAttribute("aria-pressed") ?? null);
const handleField = (app) => app.host.querySelector("input[aria-label='X handle']");
const typeHandle = (app, value) => app.settle(() => {
  const field = handleField(app);
  Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(field, value);
  field.dispatchEvent(new window.Event("input", { bubbles: true }));
});

test("Send: @handle of a registered wallet pays its kept address as a tip", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.type("@Carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.deepEqual(tipSwitch(app), ["false", "true"], "the handle opens Gift's row on Tip on X");
    assert.equal(handleField(app).value, "carol");
    assert.match(app.host.textContent, new RegExp(`Their wallet · ${"a".repeat(10)}…${"a".repeat(10)}`));
    assert.doesNotMatch(app.host.textContent, /They can claim this by signing in with X/);
    assert.equal(app.sent.length, 0, "a handle read on Send is shown, not tipped");
    assert.equal(app.button("Enter an amount").disabled, true, "the slide waits for an amount");
    await app.amountKey("5");
    assert.match(app.host.textContent, /Their wallet/, "the keypad sets the amount and keeps the row");
    await app.click("Slide to tip @carol");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 5, registered: true, address: "a".repeat(64), view: SEND_VIEW } }]), "the tip names the wallet its route was read for");
    assert.ok(names.views.length && names.views.every((view) => view === SEND_VIEW), "the route is read in Send's wallet");
  } finally { await app.close(); }
});

// A tip link, or a tip's Check again, opens Send with the handle (`start`),
// shown, not tipped: the slide then tips the route shown.
test("Send: @handle with no wallet says where the tip waits, and pays escrow", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, start: { address: "@dave", amount: 3 } });
  try {
    assert.deepEqual(tipSwitch(app), ["false", "true"], "Send opens on the keypad with Gift's row on Tip on X");
    assert.equal(handleField(app).value, "dave");
    assert.deepEqual(names.calls, [["resolve", "dave"]], "the handle is checked as Send opens");
    assert.match(app.host.textContent, /They can claim this by signing in with X\. Until they do, you can take it back\./);
    assert.match(app.host.textContent, /No wallet yet · held by the tip service/, "the row says who holds the tip before the slide");
    assert.equal(app.shownAmount(), "3", "the amount it was opened with");
    assert.equal(app.sent.length, 0, "nothing is tipped until the slide");
    await app.click("Slide to tip @dave");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "dave", amount: 3, registered: false, address: null, view: SEND_VIEW } }]));
  } finally { await app.close(); }
});

test("Send: a tip link opens Tip on X with its handle checked", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, start: { address: "https://wallet.test/#tip=@Dave" } });
  try {
    assert.deepEqual(tipSwitch(app), ["false", "true"]);
    assert.equal(handleField(app).value, "dave");
    assert.deepEqual(names.calls, [["resolve", "dave"]]);
    assert.equal(app.button("Check").disabled, true, "the handle shown needs no second check");
    assert.equal(app.sent.length, 0, "the link shows the handle, and tips nothing by itself");
  } finally { await app.close(); }
});

// Several payments go on one sigil; a tip is a payment of its own.
test("Send: a handle entered while payments are kept is refused, and they stay", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, clipboard: async () => "alice\nbob", parseRequest: async value => invoice(value) });
  try {
    await app.pasteFromClipboard();
    await app.amountKey("1");
    await app.click("Change the payment to bob…bob");
    await app.amountKey("2");
    await app.click("Add another payee");
    await app.type("@dave");
    assert.match(app.host.textContent, /A tip is made on its own/);
    assert.deepEqual(names.calls, [], "the handle is not asked about");
    assert.equal(handleField(app), null);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: an exhausted tip pool offers a retry and leaves payment unavailable", async () => {
  const names = tipNames({ carol: Object.assign(new Error("the recipient has no unique tip address available"), { namesCode: "exhausted" }) });
  const app = await harness({ names });
  try {
    await app.amountKey("2");
    await app.type("@carol");
    assert.match(app.host.textContent, /@carol has no unique address available for your tip\. Nothing was sent\. Try again later\./);
    assert.equal(app.sent.length, 0);
    assert.equal(app.button("Check").disabled, false, "the handle can be tried again");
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
    await app.click("Pay @carol's new wallet");
    assert.deepEqual(names.calls, [["resolve", "carol"], ["forget", "carol"], ["resolve", "carol"]]);
    assert.ok(names.views.every((view) => view === SEND_VIEW), "the forget and the read again are of the wallet that read the handle");
    assert.match(app.host.textContent, /Their wallet/);
    assert.equal(app.sent.length, 0, "the new wallet is shown, for the slide to pay");
    await app.amountKey("3");
    await app.click("Slide to tip @carol");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 3, registered: true, address: "b".repeat(64), view: SEND_VIEW } }]), "the new wallet is paid once slid for");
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
    assert.match(app.host.textContent, /No wallet yet/);
    const picture = app.host.querySelector("img");
    assert.equal(picture?.getAttribute("src"), "https://names.test/profile/carol/picture");
    await app.click("5");
    await app.click("Slide to tip @CaRol");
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
    assert.equal(app.host.querySelector("img"), null, "no picture of the handle's current holder");
    assert.match(app.host.textContent, /Their wallet/);
    await app.click("5");
    await app.click("Slide to tip @carol");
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
    assert.equal(app.host.querySelector("img"), null, "never a broken image");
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
    assert.doesNotMatch(app.host.textContent, /They can claim this by signing in with X/);
    assert.doesNotMatch(app.host.textContent, /No wallet yet/);
    await app.click("5");
    assert.equal(app.button("No X account to tip").disabled, true, "nothing to tip");
    await app.settle(() => handleField(app).form.requestSubmit());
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
      assert.match(app.host.textContent, /Not checked against X\. Make sure the handle is right\./);
      assert.match(app.host.textContent, /No wallet yet · held by the tip service/, "where the tip goes still shows");
      assert.equal(app.host.querySelector("img"), null);
      assert.ok(app.host.querySelector("[data-avatar=neutral]"));
      await app.click("3");
      await app.click("Slide to tip @dave");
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
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    assert.ok(handleField(app));
    assert.deepEqual(["Tip Carmen M, @Carmen", "Tip @bob", "Tip @cara"].map((label) => Boolean(app.button(label))), [true, true, true], "the empty field suggests handles tipped before, with their saved names");
    assert.equal(app.button("Tip @carlos"), undefined, "at most three");
    await typeHandle(app, "@CA");
    assert.ok(app.button("Tip Carmen M, @Carmen"), "a tipped handle starting with it");
    assert.equal(app.button("Tip @bob"), undefined, "not one that does not start with it");
    assert.deepEqual(calls, [], "nothing is asked of any server while typing");
    await app.click("Check");
    // Not a tipped handle and no answer for it: its reason shows in the row.
    assert.deepEqual(calls, [["profile", "ca"], ["resolve", "ca"]]);
    assert.ok(handleField(app));
    assert.equal(app.sent.length, 0, "a handle that could not be read is not tipped");
    await typeHandle(app, "car");
    await app.click("Tip Carmen M, @Carmen");
    assert.equal(handleField(app).value, "carmen");
    assert.match(app.host.textContent, /No wallet yet/);
    assert.equal(app.sent.length, 0, "a suggestion is shown, not tipped");
    assert.equal(app.button("Slide to tip @Carmen").disabled, false, "in X's case once found");
    await typeHandle(app, "carl");
    assert.doesNotMatch(app.host.textContent, /No wallet yet/, "an edited handle's route is not shown");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

// A handle pasted whole is read whole: `@` and 15 characters fit the
// field, and one too long is refused, never cut down to another's handle.
test("Send: Tip on X refuses a handle too long rather than tip a shorter one", async () => {
  const calls = [];
  const app = await harness({ names: tipNames({}, calls) });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    const field = handleField(app);
    assert.ok(field.maxLength === -1 || field.maxLength >= 16, "the field does not cut a pasted @handle short");
    await typeHandle(app, "@abcdefghijklmno");
    assert.equal(app.button("Check").disabled, false, "the 15-character handle pasted with its @");
    await typeHandle(app, "abcdefghijklmnop");
    assert.equal(app.button("Check").disabled, true, "not the first 15 of a longer one");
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
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    const field = handleField(app);
    for (const value of ["@@max", "@ max", "ma x"]) {
      await typeHandle(app, value);
      assert.equal(field.value, value, "shown as typed");
      assert.equal(app.button("Check").disabled, true, value);
      assert.equal(app.button("Tip @max"), undefined, value);
      assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/, value);
    }
    await typeHandle(app, " @Max ");
    assert.equal(app.button("Check").disabled, false, "one @ and the space around it are fine");
    assert.deepEqual(calls, []);
  } finally { await app.close(); }
});

test("Send: without a names service there is no Tip on X", async () => {
  const app = await harness();
  try {
    assert.equal(app.button("Tip on X"), undefined);
    await app.click("Onboard");
    await app.amountKey("5");
    // Gift's row is the funding slide, with no switch.
    assert.equal(app.button("Gift link"), undefined);
    assert.equal(app.button("Tip on X"), undefined);
    assert.equal(handleField(app), null);
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(app.button("Close gift").closest('[aria-label="Gift type"], div:has(> [aria-label="Gift type"])'), null, "Gift's close stays on its To row");
    await app.click("Close gift");
    assert.ok(app.landing());
  } finally { await app.close(); }
});

// With a names service, Gift's row opens on Gift link, whose slide funds
// a gift as it does without one, and its switch turns it to Tip on X.
test("Send: Gift's switch turns its row between a gift link and Tip on X", async () => {
  const app = await harness({ names: tipNames({}) });
  try {
    assert.equal(app.button("Tip on X"), undefined, "no switch until Gift is tapped");
    await app.click("Onboard");
    await app.amountKey("4");
    assert.deepEqual(tipSwitch(app), ["true", "false"], "Gift link by default");
    assert.ok(app.button("Slide to fund gift"));
    assert.equal(handleField(app), null);
    await app.click("Tip on X");
    assert.deepEqual(tipSwitch(app), ["false", "true"]);
    assert.ok(handleField(app));
    assert.equal(app.button("Slide to fund gift"), undefined, "Tip on X has its own slide");
    assert.equal(app.button("Enter an X handle").disabled, true, "nothing typed");
    assert.equal(app.button("Check").disabled, true);
    assert.equal(app.shownAmount(), "4", "the amount and keypad stay");
    await app.amountKey("1");
    assert.equal(app.shownAmount(), "41", "the keypad still sets the amount on Tip on X");
    assert.ok(handleField(app));
    await app.click("Gift link");
    assert.deepEqual(tipSwitch(app), ["true", "false"]);
    assert.equal(handleField(app), null);
    await app.click("Slide to fund gift");
    assert.deepEqual(app.gifts, [41], "the gift is for the amount shown");
  } finally { await app.close(); }
});

test("Send: Tip on X offers Paste a list until a handle is checked", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const opened = [];
  const app = await harness({ names, props: { onTipBatch: () => opened.push("list"), tipped: ["carol"] } });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    assert.equal(app.button("Paste a list"), undefined, "not on Gift link");
    await app.click("Tip on X");
    await app.click("Paste a list");
    assert.deepEqual(opened, ["list"]);
    await app.click("Tip @carol");
    assert.equal(app.button("Paste a list"), undefined, "a checked handle's route takes its place");
    await typeHandle(app, "caro");
    assert.ok(app.button("Paste a list"), "back once the handle is edited");
  } finally { await app.close(); }
});

test("Send: closing Tip on X restores To, and Onboard opens on Gift link again", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names, props: { tipped: ["carol"] } });
  try {
    await app.click("Onboard");
    await app.amountKey("6");
    await app.click("Tip on X");
    await app.click("Tip @carol");
    assert.match(app.host.textContent, /Their wallet/);
    await app.click("Close gift");
    assert.ok(app.landing(), "the landing again");
    assert.equal(handleField(app), null);
    await app.click("Onboard");
    assert.deepEqual(tipSwitch(app), ["true", "false"]);
    await app.click("Tip on X");
    assert.equal(handleField(app).value, "", "the handle was cleared");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

// Tip on X is confirmed as a payment is: Check, or Enter in the handle's
// field, reads the handle and shows where the tip goes; only the slide
// tips it, for the amount shown then.
test("Send: Enter in Tip on X's field reads the handle once, and the slide tips its route", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    await typeHandle(app, "@Carol");
    assert.deepEqual(names.calls, [], "nothing is asked while typing");
    assert.equal(app.button("Check the handle first").disabled, true, "no slide before the handle shows");
    await app.settle(() => handleField(app).form.requestSubmit());
    assert.deepEqual(names.calls, [["resolve", "carol"]], "one read");
    assert.equal(app.sent.length, 0, "Enter only shows where the tip goes");
    assert.match(app.host.textContent, /Their wallet/);
    await app.click("Slide to tip @carol");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 5, registered: true, address: "a".repeat(64), view: SEND_VIEW } }]), "tipped to the route shown");
  } finally { await app.close(); }
});

test("Send: Tip on X's slide waits for an amount", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    await app.click("Delete");
    assert.equal(app.shownAmount(), "0");
    await typeHandle(app, "carol");
    await app.click("Check");
    assert.equal(app.button("Enter an amount").disabled, true);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a handle entered that X has no account for is shown and not tipped", async () => {
  const calls = [];
  const names = { ...tipNames({ ghost: { registered: false, handle: "ghost", address: null } }, calls),
    profile: profileOf({ ghost: { state: "missing", handle: "ghost" } }, calls) };
  const app = await harness({ names });
  try {
    await app.click("Onboard");
    await app.amountKey("5");
    await app.click("Tip on X");
    await typeHandle(app, "ghost");
    await app.click("Check");
    assert.deepEqual(calls, [["profile", "ghost"], ["resolve", "ghost"]]);
    assert.match(app.host.textContent, /No X account called @ghost/);
    assert.equal(app.sent.length, 0);
    assert.equal(app.button("No X account to tip").disabled, true, "nothing to tip");
  } finally { await app.close(); }
});

test("Send: a suggestion shows its handle's route, and the slide then tips it", async () => {
  const names = tipNames({ carol: { registered: false, handle: "carol", address: null } });
  const app = await harness({ names, props: { tipped: ["carol"] } });
  try {
    await app.click("Onboard");
    await app.amountKey("4");
    await app.click("Tip on X");
    await app.click("Tip @carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.match(app.host.textContent, /No wallet yet · held by the tip service/);
    assert.equal(app.sent.length, 0, "a suggestion only shows");
    await app.amountKey("2");
    await app.click("Slide to tip @carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the route shown is tipped, not read again");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 42, registered: false, address: null, view: SEND_VIEW } }]));
  } finally { await app.close(); }
});

// A read cancelled before it lands shows nothing, and so offers nothing to
// slide for.
for (const how of ["edited", "switched", "closed"]) {
  test(`Send: a tip whose read is cancelled (${how}) shows nothing and sends nothing`, async () => {
    const reading = deferred();
    const calls = [];
    const names = { resolve: async (handle) => { calls.push(["resolve", handle]); return reading.promise; } };
    const app = await harness({ names });
    try {
      await app.click("Onboard");
      await app.amountKey("5");
      await app.click("Tip on X");
      await typeHandle(app, "carol");
      await app.click("Check");
      assert.match(app.host.textContent, /Checking @carol…/);
      assert.equal(app.button("Check").disabled, true, "no second Check while it reads");
      if (how === "edited") await typeHandle(app, "caro");
      if (how === "switched") await app.click("Gift link");
      if (how === "closed") {
        await app.click("Close gift");
        assert.ok(app.landing(), "back on the landing");
      }
      await app.settle(() => reading.resolve({ registered: true, handle: "carol", address: "a".repeat(64) }));
      assert.deepEqual(calls, [["resolve", "carol"]]);
      assert.equal(app.sent.length, 0, "a cancelled read never tips");
      assert.doesNotMatch(app.host.textContent, /Their wallet/);
      assert.equal(app.button("Slide to tip @carol"), undefined);
    } finally { await app.close(); }
  });
}

test("Send: a tip refused because its route changed shows the new route and waits for the slide", async () => {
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
    await app.click("Onboard");
    await app.amountKey("4");
    await app.click("Tip on X");
    await typeHandle(app, "erin");
    await app.click("Check");
    await app.click("Slide to tip @erin");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.registered, false, "the route read first");
    assert.deepEqual(calls, [["resolve", "erin"], ["resolve", "erin"]], "read again once refused");
    assert.match(app.host.textContent, /@erin's tip route changed/);
    assert.match(app.host.textContent, /Their wallet · /, "the new route shows");
    assert.equal(app.sent.length, 1, "and is not tipped by itself");
    await app.click("Slide to tip @erin");
    assert.equal(app.sent.length, 2);
    assert.equal(JSON.stringify(app.sent[1]), JSON.stringify({ tip: { handle: "erin", amount: 4, registered: true, address: "e".repeat(64), view: SEND_VIEW } }));
  } finally { await app.close(); }
});

// Where there is a names service, Gift's close is on its To row, over the
// card, and its switch in the card's action row.
test("Send: with a names service Gift's close is on its To row and its switch under the pad", async () => {
  const app = await harness({ names: tipNames({}) });
  try {
    await app.click("Onboard");
    await app.amountKey("4");
    assert.ok(app.host.querySelector('[aria-label="Gift type"]'), "the switch is in the card");
    const close = app.button("Close gift");
    assert.ok(close.closest("[data-payees]"), "on the To row");
    await app.click("Tip on X");
    assert.equal(app.paymentsBox().textContent, "Tip on X · ₿ 4", "the box reads Tip on X");
    assert.equal(app.host.querySelector("header section").children[0].textContent, "Tip on X");
    assert.ok(app.button("Close gift").closest("[data-payees]"));
    await app.click("Close gift");
    assert.ok(app.landing());
    assert.equal(app.button("Tip on X"), undefined);
  } finally { await app.close(); }
});
