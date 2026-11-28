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
import { makeView } from "../client/src/wallet-view.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
// Exercise Send's actual state machine, replacing camera/QR/token views
// whose device and network behavior is outside these transition tests.
const source = readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8");
const code = transformSync(`${source}\nScanner = TestScanner; GiftQr = TestGiftQr; UnlockWithdrawals = TestUnlock; export { SendFlow };`, {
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

const lightningBridge = { ...bridge, lightning: { network: "signet", fees_paid_by: "bridge" } };
const lightningInvoice = value => ({ invoice: value.toLowerCase(), expires_at: Math.floor(Date.now() / 1000) + 3_600 });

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
const PAY = /^Pay (.*)$/;

async function harness({ book = defaultBook, requested = [], shareCard = false, readShareCard = async () => shareCard, faucet = null, start = {}, draft = { current: null }, isGiftSecret = () => false, clipboard = async () => { throw new Error("Clipboard unavailable"); }, withdrawals = {}, onSend = () => ({ accepted: true }), parseRequest = async value => {
  if (value === "alice" || value === "original") return invoice(value);
  throw new Error("Not a payment request");
}, recipient = decide(book, requested, parseRequest) } = {}) {
  const stored = new Map();
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const sent = [], gifts = [], shares = [], navigationTimers = new Map();
  let scanner, done = 0;
  // Each render's onUnlocked, so a check can answer after Back.
  const checks = [];
  const wallet = {
    subscribeEvents: () => () => {},
    metadata: { owns: () => false }, hasStoredWallet: () => true, hasTakenWallet: () => true, settleUnusedHint: async () => false, unlockStored: async () => true,
    pendingGifts: () => [], isGiftSecret,
    parseRequest,
    withdrawals: { available: false, bridge: "https://bridge.test", isAddress: async () => false, addressUsed: async () => false, status: async () => bridge, used: async () => false, ...withdrawals },
  };
  // The bridge's status comes with the view of the wallet that read it, as
  // client-wallet.js gives it, unless a test says otherwise.
  const status = wallet.withdrawals.status;
  wallet.withdrawals.status = async (...args) => ({ view: SEND_VIEW, owner: SEND_VIEW.identity, ...(await status(...args)) });
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { userAgent: "Test", clipboard: { readText: clipboard } }, localStorage: storage, AbortController, URL, URLSearchParams,
    matchMedia: () => ({ matches: false }),
    addEventListener() {}, removeEventListener() {},
    setTimeout(fn, delay, ...args) {
      if (delay === 450) { const timer = {}; navigationTimers.set(timer, () => fn(...args)); return timer; }
      return setTimeout(fn, delay, ...args);
    },
    clearTimeout(timer) { if (!navigationTimers.delete(timer)) clearTimeout(timer); },
    setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    ResizeObserver: class { observe() {} disconnect() {} },
    TestScanner: props => { scanner = props; return React.createElement("section", { "data-scanning": true }, "Scanning", React.createElement("button", { onClick: props.onBack }, "Scanner back")); },
    TestGiftQr: ({ onBack }) => React.createElement("button", { onClick: onBack }, "Gift back"),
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
      if (name.includes("segmented-control")) return { SegmentedControl: () => null };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel, disabled }) => {
        // As the real control does, keep the last handler it was rendered
        // with: `release` is a drag let go, which the motion library still
        // reports to a control that has been unmounted.
        const latest = React.useRef(onConfirm);
        latest.current = onConfirm;
        return React.createElement("button", { ref: node => { if (node) node.release = () => latest.current(); }, onClick: onConfirm, disabled, "data-confirmed-label": confirmedLabel }, label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return { ...shellActions(React), formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("main"); document.body.append(host);
  const header = document.createElement("header"), pane = document.createElement("div"), foot = document.createElement("footer");
  host.append(header, pane, foot);
  const root = createRoot(pane);
  await act(async () => {
    // Shown for the wallet the tests send from, as the App shows Send.
    root.render(React.createElement(context.module.exports.WalletViewContext.Provider, { value: SEND_VIEW }, React.createElement(context.module.exports.SendFlow, {
      start: { address: "", amount: 0, ...start }, draft, balance: 100, price: 0, header, foot, onFoot() {},
      book, nameAtMailbox, faucet, actions: { shareCard: readShareCard, setShareCard: async on => { shares.push(on); }, recipient },
      onSend: (payment, onRejected) => { sent.push(payment); return onSend(payment, onRejected); }, onGift: amount => { gifts.push(amount); return Promise.resolve("https://wallet.test/#gift=test"); },
      onGiftLink() {}, onDone: () => { done++; },
    })));
    await tick();
  });
  return {
    host, sent, gifts, shares, wallet, draft, done: () => done,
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
    async pay(name) { await this.click(`Pay ${name}`); },
    async click(label) {
      if (typeof label === "string" && PAYEE_ACTION.test(label) && !this.buttons(label)[0]) await this.click(`Payment to ${label.match(PAYEE_ACTION)[1]}`);
      if (typeof label === "string" && PAY.test(label) && this.button(label)?.hasAttribute("aria-expanded")) await this.click(this.button(label));
      const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async scan(value) { assert.ok(scanner, "scanner mounted"); await act(async () => { scanner.onResult(value); await tick(); }); },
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
    // The Paste tile reads the clipboard into the field and takes it.
    async pasteFromClipboard() { await this.click("Paste"); await this.settle(() => {}); },
    async type(value) { await this.click("Paste"); await this.fill(value); await this.click("Done"); },
    async finishNavigation() { await this.settle(() => { for (const [timer, finish] of navigationTimers) { navigationTimers.delete(timer); finish(); } }); },
    async close() { await act(async () => { root.unmount(); await tick(); }); host.remove(); },
  };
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
    assert.equal(app.host.textContent.match(/Enter amount/g)?.length, 2);
    await app.click("Change the payment to Alice");
    await app.click("9");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Choose an amount for each payment/);
    await app.click("Change the payment to bob…bob");
    await app.click("Change the payment to cara…cara");
    await app.click("3");
    await app.click("Change the payment to bob…bob");
    await app.click("2");
    await app.click("Slide to send 3 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [
      ["alice-fixed", 7], ["bob", 2], ["cara", 3],
    ]);
  } finally { await app.close(); }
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

test("Send: list errors identify original lines and leave existing payments intact", async () => {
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
    await app.click("5");
    await app.click("Add another payment");
    await app.pasteFromClipboard();
    assert.deepEqual(app.entered(), ["alice-wrapped", "bob", "https://wallet.test/?pay-link#secret", "scsv:BOB", "not-a-request"]);
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 1: Duplicate recipient",
      "Entry 3: Use a Glass payment request",
      "Entry 4: Duplicate recipient",
      "Entry 5: Use a Glass payment request",
    ]);
    assert.ok(app.button("Back"), "Alice stays kept on the pad");
    assert.equal(app.button("Slide to send 3 payments"), undefined);
    assert.equal(app.sent.length, 0);

    await app.fill("alice-wrapped");
    await app.click("Done");
    assert.match(app.host.textContent, /Entry 1: Duplicate recipient/);

    await app.fill("bob\ncara");
    await app.click("Done");
    await app.click("Remove the payment to cara…cara");
    await app.click("2");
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
    await app.click("Contact list");
    await app.click("Scan");
    await app.settle(() => parsing.resolve(invoice("alice")));
    assert.ok(app.button("Scanner back"));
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
    await app.click("5");
    await app.click("Add another payment");
    await app.pasteFromClipboard();
    await app.click("Back");
    await app.settle(() => parsing.resolve(invoice("bob")));
    assert.ok(app.button("Payment to Alice"), "back on the pad with Alice");
    assert.equal(app.button("Payment to bob…bob"), undefined, "the abandoned list adds nothing");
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
    assert.equal(app.host.querySelector("textarea"), null);
    assert.doesNotMatch(app.host.textContent, /Entry 1/);
    assert.equal(app.button("Paste"), undefined, "the withdrawal is on the pad");
  } finally { await app.close(); }
});

test("Send: a typed list separates requests with commas, and Enter does not submit", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "nope") throw new Error("Not a payment request");
    return invoice(value);
  } });
  try {
    await app.click("Paste");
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
    await app.click("Paste");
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
    await app.click("Paste");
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
    assert.equal(app.host.querySelector("textarea"), null);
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
    assert.equal(app.button("Slide to withdraw"), undefined, "no amount is entered before the choice");
    await app.click("Use a new address");
    assert.doesNotMatch(app.host.textContent, /You already withdrew/);
    assert.equal(app.button("Use anyway"), undefined);
    // The field it was pasted into stays open for the new one.
    await app.fill("bc1-fresh"); await app.click("Done"); await app.click("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent[0]?.withdraw?.to, "bc1-fresh");
    assert.equal(app.sent[0].withdraw.reuse, undefined);
  } finally { await app.close(); }
  // Use anyway: on to the amount, and the withdrawal says so.
  app = await harness(options);
  try {
    await app.pasteFromClipboard();
    await app.click("Use anyway");
    assert.doesNotMatch(app.host.textContent, /You already withdrew/);
    await app.click("5");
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
      parseRequest: async value => { if (["ab".repeat(32), "tscsv1request"].includes(value)) return invoice(value); throw new Error("Not a payment request"); },
    });
    try {
      await app.pasteFromClipboard();
      assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
      assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", next]);
      assert.equal(app.button("Slide to withdraw"), undefined);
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
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", "#gift=00112233445566778899aabbccddeeff"]);
    assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
});

test("Send: an invoice the parser refuses after a Bitcoin URI stays in view", async () => {
  const expired = `lnbc10u1p${"q".repeat(120)}`;
  const app = await harness({
    clipboard: async () => `bitcoin:bc1-target?label=Alice,${expired}`,
    withdrawals: { available: true, isAddress: async value => value === "bc1-target", invoice: async () => { throw new Error("invoice expired"); } },
  });
  try {
    await app.pasteFromClipboard();
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", expired]);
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
    await app.click("1");
    await app.click("Change the payment to bob…bob");
    await app.click("2");
    await app.click("Add another payment");
    await app.pay("Alice");
    await app.click("3");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Two payments have the same recipient/);
    await app.click("Remove the payment to Alice");
    assert.doesNotMatch(app.host.textContent, /Two payments have the same recipient/, "removing a duplicate retires the refusal");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["bob", 2], ["alice", 3]]);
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
    await app.pay("Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.pasteFromClipboard();
    await app.fill("not-a-request");
    await app.click("Done");
    await app.fill("still-not");
    await app.click("Done");
    assert.equal(app.host.querySelector("textarea")?.value, "still-not");
    await app.fill("alice");
    await app.click("Done");
    assert.match(app.host.textContent, /Entry 1: Duplicate recipient/);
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
  test(`Send: choosing Gift discards a late ${isBitcoin ? "Bitcoin" : "ordinary request"} address check`, async () => {
    const addressCheck = deferred();
    const app = await harness({ clipboard: async () => "alice", withdrawals: { available: true, isAddress: () => addressCheck.promise } });
    try {
      await app.pasteFromClipboard();
      await app.click("Gift"); await app.click("5");
      await app.settle(() => addressCheck.resolve(isBitcoin));
      assert.ok(app.button("Slide to send a gift"), "an earlier request must not replace the gift pad");
      await app.click("Slide to send a gift");
      assert.deepEqual(app.gifts, [5]);
      assert.equal(app.sent.length, 0);
    } finally { await app.close(); }
  });
}

test("Send: Paste opens the focused request field without waiting for clipboard access", async () => {
  let reads = 0;
  const app = await harness({ clipboard: () => { reads++; return new Promise(() => {}); } });
  try {
    assert.equal(app.button("Enter request"), undefined);
    await app.click("Paste");
    const field = app.host.querySelector("textarea");
    assert.ok(field);
    assert.equal(document.activeElement, field);
    assert.equal(field.value, "");
    assert.equal(reads, 1, "the clipboard is asked for, and the field does not wait on it");
    await app.fill("alice");
    await app.click("Done");
    assert.ok(app.button("Slide to send"));
  } finally { await app.close(); }
});

test("Send: Paste takes what the clipboard holds as Done would, unless the field was typed in or closed meanwhile", async () => {
  const taken = await harness({ clipboard: async () => "alice" });
  try {
    await taken.pasteFromClipboard();
    assert.ok(taken.button("Slide to send"), "the clipboard's request is on the pad");
  } finally { await taken.close(); }
  for (const typed of ["bo", "bob,"]) {
    const clipboard = deferred();
    const app = await harness({ clipboard: () => clipboard.promise });
    try {
      await app.click("Paste");
      await app.fill(typed);
      await app.settle(() => clipboard.resolve("alice"));
      assert.equal(app.button("Slide to send"), undefined, "what was typed is not replaced and nothing is submitted");
      assert.deepEqual(app.entered(), typed === "bo" ? ["bo"] : ["bob", ""], typed === "bo" ? "a draft counts" : "an entry finished counts");
    } finally { await app.close(); }
  }
  const clipboard = deferred();
  const closed = await harness({ clipboard: () => clipboard.promise });
  try {
    await closed.click("Paste");
    await closed.click("Contact list");
    assert.equal(closed.host.querySelector("textarea"), null);
    await closed.settle(() => clipboard.resolve("alice"));
    assert.equal(closed.button("Slide to send"), undefined, "a field closed takes nothing");
    assert.equal(closed.host.querySelector("textarea"), null);
    assert.ok(closed.button("Alice"), "the contacts stay");
  } finally { await closed.close(); }
});

test("Send: Back from choosing the next payee returns to the pad with the last payee kept", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.click("2");
    await app.click("Add another payment");
    await app.type("bob"); await app.click("3");
    await app.click("Add another payee");
    assert.equal(app.button("Payment to Alice"), undefined, "choosing: the payees kept are not listed");
    await app.click("Back");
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
      await first.pay("Alice"); await first.click("2"); await first.click("Add another payment");
      await first.type("bc1-target");
      await first.click("3");
    } finally { await first.close(); }
    const app = await harness(options);
    try {
      await app.settle(() => status.reject(new Error("Bridge unavailable")));
      await app.click("Back");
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
    await first.type("bc1-target"); await first.click("5");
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
    await app.pay("Alice"); await app.click("5"); await app.click("Slide to send");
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
      await app.click(kind === "batch" ? "2" : "5");
      if (kind === "batch") {
        await app.click("Add another payment"); await app.type("original"); await app.click("3");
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
    await app.pay("Alice"); await app.click("5"); await app.click("Slide to send");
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
    await app.pay("Alice"); await app.click("5"); await app.click("Slide to send");
    const [first] = app.sent.map((p) => p.reviewed);
    assert.ok(Object.isFrozen(first) && Object.isFrozen(first.disclosure));
    assert.deepEqual({ to: first.to, amount: first.amount, disclosure: { ...first.disclosure }, view: first.view }, { to: "alice", amount: 5, disclosure: { tell: 1, attach: false }, view: SEND_VIEW });
    // Refused unmade: the same review slid again is the same intent.
    await app.click("Slide to send");
    assert.equal(app.sent[1].reviewed, first, "the same object, under the same id");
    // Another amount, or another disclosure, is another review.
    await app.click("Delete"); await app.click("6"); await app.click("Slide to send");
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
    await app.type("first"); await answerAll(); await app.click("2");
    await app.click("Add another payment");
    await app.type("second"); await answerAll(); await app.click("3");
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
    await app.type("shop"); await app.click("2");
    assert.equal(app.button("Tell Alice it was me"), undefined, "shown with no one to tell");
    await app.click("Add another payment");
    await app.type("other"); await app.click("3");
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
          assert.ok(app.button("Scan"));
          assert.ok(app.button("Paste"));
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
      await app.pay("Alice"); await app.click("5"); await app.click("Slide to send");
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
    await app.click("Delete"); await app.click("3"); await app.click("Slide to send");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].address, "alice");
    assert.equal(app.sent[0].queued, undefined, "paying the replacement cannot complete the old queued intent");
  } finally { await app.close(); }
});

test("Send: a QR with only whitespace leaves a message and a working scan retry", async () => {
  const app = await harness();
  try {
    await app.click("Scan"); await app.scan("  \n\t ");
    assert.ok(app.button("Scan"), "the stopped scanner returns to recipient selection");
    assert.match(app.host.textContent, /request|address/i);
    await app.click("Scan"); await app.scan("alice");
    assert.ok(app.button("Slide to send"), "the scanner can read a subsequent valid request");
  } finally { await app.close(); }
});

for (const made of [false, true]) {
  test(`Send: ${made ? "making" : "leaving"} a gift does not prefill the next recipient's amount`, async () => {
    const app = await harness();
    try {
      await app.click("Gift"); await app.click("5");
      if (made) { await app.click("Slide to send a gift"); await app.click("Gift back"); }
      else await app.click("Back");
      await app.pay("Alice"); await app.click("Slide to send");
      assert.equal(app.sent.length, 0, "the gift amount belongs only to that gift");
      await app.click("3"); await app.click("Slide to send");
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].amount, 3);
    } finally { await app.close(); }
  });
}

test("Send: opening manual entry clears an earlier request error", async () => {
  const app = await harness();
  try {
    await app.click("Scan"); await app.scan("invalid-request");
    assert.match(app.host.textContent, /Not a payment request/);
    await app.click("Paste");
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

test("Send: a withdrawal's Paste opens the focused field and takes what the clipboard holds", async () => {
  let reads = 0;
  const app = await harness({
    start: { withdraw: true },
    clipboard: async () => { reads++; return "bc1-target"; },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.click("Paste");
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
    await app.click("1");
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
    await app.click("1");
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

test("Send: a Lightning invoice that expires during the post check returns to the first step", async () => {
  const invoice = lightningInvoice("lntbs1amountless");
  const app = await gatedWithdrawal({
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS", amount: 5 },
    withdrawals: { available: true, invoice: async () => invoice, status: async () => ({ ...lightningBridge, gate: gated.gate, post_code: "CODE" }) },
  });
  try {
    await app.click("Slide to withdraw");
    assert.match(app.host.textContent, /Unlock form/);
    invoice.expires_at = Math.floor(Date.now() / 1000) - 1;
    await app.click("Post checked");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /expired\. Paste a new one/);
    assert.ok(app.button("Paste"), "a new invoice can be pasted from here");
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

test("Send: amountless Lightning withdrawal uses the chosen amount and existing confirmation handoff", async () => {
  const app = await harness({
    start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS" },
    withdrawals: { available: true, invoice: async value => lightningInvoice(value), status: async () => lightningBridge },
  });
  try {
    assert.match(app.host.textContent, /Lightning ·/);
    assert.match(app.host.textContent, /Choose how much to receive/);
    assert.match(app.host.textContent, /routing fee covered/);
    assert.match(app.host.textContent, /expires before payout/);
    const digit = new window.KeyboardEvent("keydown", { key: "4", bubbles: true, cancelable: true });
    await app.settle(() => document.body.dispatchEvent(digit));
    assert.equal(digit.defaultPrevented, true, "Lightning keeps physical keyboard amount entry");
    await app.click("5");
    assert.ok(!app.button("Add another payment"), "a withdrawal is made on its own, with no + key");
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].withdraw.to, "lntbs1amountless");
    assert.equal(app.sent[0].withdraw.amount, 45);
    assert.equal(app.sent[0].withdraw.owner, "wallet-a");
    assert.equal(app.draft.current, null, "the accepted withdrawal retires its draft");
    await app.finishNavigation();
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});

for (const failure of ["unsupported", "sub-satoshi amount", "expired"]) {
  test(`Send: ${failure} Lightning invoice cannot start a withdrawal`, async () => {
    const app = await harness({
      start: { withdraw: true, address: "lntbs1amountless" },
      withdrawals: {
        available: true,
        invoice: async value => {
          if (failure === "sub-satoshi amount") return { ...lightningInvoice(value), amount_msat: 1_500 };
          return { ...lightningInvoice(value), ...(failure === "expired" ? { expires_at: 1 } : {}) };
        },
        status: async () => failure === "unsupported" ? bridge : lightningBridge,
      },
    });
    try {
      if (failure === "expired") {
        await app.click("1"); await app.click("Slide to withdraw");
      }
      assert.equal(app.sent.length, 0);
      assert.equal(Boolean(app.button("Slide to withdraw")), false, "a refused invoice returns to recipient selection");
      assert.match(app.host.textContent, failure === "unsupported" ? /does not support Lightning/ : failure === "sub-satoshi amount" ? /invoice for whole sats/ : /invoice has expired/);
      assert.ok(app.button("Scan"), "a replacement invoice can be selected");
    } finally { await app.close(); }
  });
}

test("Send: choosing Gift discards a late Lightning invoice read", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "lntbs1amountless",
    withdrawals: { available: true, invoice: () => parsing.promise, status: async () => lightningBridge },
  });
  try {
    await app.pasteFromClipboard();
    await app.click("Gift"); await app.click("5");
    await app.settle(() => parsing.resolve(lightningInvoice("lntbs1amountless")));
    assert.ok(app.button("Slide to send a gift"));
    assert.equal(Boolean(app.button("Slide to withdraw")), false);
    await app.click("Slide to send a gift");
    assert.deepEqual(app.gifts, [5]);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: Lightning preview checks the bridge network before confirmation", async () => {
  const networks = [];
  const app = await harness({
    start: { withdraw: true, address: "lnbc1amountless" },
    withdrawals: {
      available: true,
      invoice: async (value, expectedNetwork) => {
        networks.push(expectedNetwork);
        if (expectedNetwork === "signet") throw new Error("A Lightning invoice of another network");
        return lightningInvoice(value);
      },
      status: async () => lightningBridge,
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

test("Send: paying a contact tells them who paid unless the payer turns it off", async () => {
  for (const tell of [true, false]) {
    const app = await harness();
    try {
      await app.pay("Alice"); await app.click("5");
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
    await app.type("alice-request"); await app.click("5");
    assert.ok(app.button("Tell Alice it was me"));
    assert.ok(app.button("Change the payment to Alice"));
    await app.click("Slide to send");
    assert.equal(app.sent[0].tell, true, "told by default");
  } finally { await app.close(); }
  const stranger = await harness({ requested: [{ request: "alice-request", from: 1, fromName: "Alice", address: "a1" }], parseRequest: async value => invoice(value) });
  try {
    await stranger.type("someone-else"); await stranger.click("5");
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
    await app.type("shared-request"); await app.click("5");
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
    await nobody.type("shared-request"); await nobody.click("5");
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
    await app.type("alice-copy"); await app.click("5");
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
    await app.click("5");
    await app.click("Add another payment");
    await app.type("shop");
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
  const lists = ["alice\nbob", "shop\ncara"];
  const { late, aliceAnswer, shopAnswer, options } = replaced({ clipboard: async () => lists.shift() });
  const app = await harness(options);
  try {
    await app.pasteFromClipboard();
    await app.click("5");
    await app.click("Remove the payment to alice…alice");
    // The shop's pasted payment comes onto the pad in its place.
    await app.click("5");
    await app.click("Add another payment");
    await app.pasteFromClipboard();
    await app.settle(() => late.alice.resolve(aliceAnswer));
    await app.settle(() => late.shop.resolve(shopAnswer));
    await app.click("Change the payment to cara…cara");
    assert.ok(!app.button("Change the payment to Alice"), "Alice's answer is for her request alone");
    assert.ok(app.button("Change the payment to Shop"), "the shop's answer names its payment");
  } finally { await app.close(); }
});

test("Send: Settings, in the foot of the contacts, hold the attach-by-default switch, a wallet setting", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    assert.equal(app.button("Attach my card by default"), undefined, "the contacts card does not have it");
    await app.click("Send settings");
    assert.ok(app.button("Close settings"));
    assert.equal(app.button("Pay Alice"), undefined, "the settings take the contacts card's place");
    await app.click("Attach my card by default");
    assert.equal(JSON.stringify(app.shares), "[true]");
    await app.click("Attach my card by default");
    assert.equal(JSON.stringify(app.shares), "[true,false]");
    await app.click("Close settings");
    assert.ok(app.button("Pay Alice"));
  } finally { await app.close(); }
  const stranger = await harness({ parseRequest: async value => invoice(value) });
  try {
    await stranger.type("someone-else"); await stranger.click("5");
    assert.equal(stranger.button("Attach my card by default"), undefined, "not on the pad");
  } finally { await stranger.close(); }
});

test("Send: a payee that is no accepted contact gets the attach switch, starting as the setting says", async () => {
  for (const shareCard of [false, true]) {
    for (const flip of [false, true]) {
      const app = await harness({ shareCard, parseRequest: async value => invoice(value) });
      try {
        await app.type("someone-else"); await app.click("5");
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
    await pending.pay("Alice"); await pending.click("5");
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
    await app.pay("Alice"); await app.click("5");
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
      await app.type("someone-else"); await app.click("5");
      assert.equal(Boolean(app.button("Attach my contact card")), Boolean(mailbox), mailbox ? "known: others get the switch" : "unknown: any payee could be the faucet");
      await app.click("Slide to send");
      assert.equal(app.sent[0].attach, Boolean(mailbox));
    } finally { await app.close(); }
  }
});

test("Send: an accepted contact, a gift, a withdrawal and the faucet get no attach switch", async () => {
  const contact = await harness({ shareCard: true });
  try {
    await contact.pay("Alice"); await contact.click("5");
    assert.ok(contact.button("Tell Alice it was me"));
    assert.equal(contact.button("Attach my contact card"), undefined);
    await contact.click("Slide to send");
    assert.equal(contact.sent[0].attach, false);
  } finally { await contact.close(); }
  const gift = await harness({ shareCard: true });
  try {
    await gift.click("Gift"); await gift.click("5");
    assert.equal(gift.button("Attach my contact card"), undefined);
  } finally { await gift.close(); }
  const withdrawal = await harness({
    shareCard: true, start: { withdraw: true, address: "lightning:LNTBS1AMOUNTLESS" },
    withdrawals: { available: true, invoice: async value => lightningInvoice(value), status: async () => lightningBridge },
  });
  try {
    assert.match(withdrawal.host.textContent, /Lightning ·/);
    assert.equal(withdrawal.button("Attach my contact card"), undefined);
  } finally { await withdrawal.close(); }
  const faucet = await harness({ shareCard: true, faucet: { request: "faucet-request" }, parseRequest: async value => invoice(value) });
  try {
    await faucet.type("faucet-request"); await faucet.click("5");
    assert.equal(faucet.button("Attach my contact card"), undefined);
    await faucet.click("Slide to send");
    assert.equal(faucet.sent[0].attach, false, "the faucet is sent no card whatever the setting");
  } finally { await faucet.close(); }
});

test("Send: a later pad's default applies only to that payee", async () => {
  let setting = false;
  const app = await harness({ readShareCard: async () => setting, parseRequest: async value => invoice(value) });
  try {
    await app.type("first"); await app.click("2");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "false");
    await app.click("Add another payment");
    setting = true;
    await app.type("second"); await app.click("3");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, p => p.attach), [false, true]);
  } finally { await app.close(); }
});

test("Send: a held slide expires when Attach changes, even if it changes back", async () => {
  const reading = deferred();
  const app = await harness({ readShareCard: () => reading.promise, parseRequest: async value => invoice(value) });
  try {
    await app.type("first"); await app.click("2");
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
    await app.type("first"); await app.click("Attach my contact card"); await app.click("2");
    await app.click("Add another payment");
    await app.type("second"); await app.click("3");
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "false", "the next payee starts from the setting");
    await app.click("Add another payment");
    await app.pay("Alice"); await app.click("1");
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
    // Alice is a contact, so her pad offers no Attach; Bob is not one.
    const app = await harness({ shareCard: true, parseRequest, clipboard: async () => "alice-fixed\nbob-fixed" });
    try {
      await app.pasteFromClipboard();
      assert.equal(app.button("Attach my contact card"), undefined, "Alice's pad shows no Attach");
      if (open) {
        await app.click("Change the payment to bob…bob");
        assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "Bob's pad shows the setting");
      }
      await app.click("Slide to send 2 payments");
      assert.equal(disclosed(app), open
        ? '[["alice-fixed",false,false],["bob-fixed",false,true]]'
        : '[["alice-fixed",false,false],["bob-fixed",false,false]]', open ? "opened, Bob gets what his pad showed" : "Bob's pad was never opened");
      assert.equal(frozen(app), open
        ? '[{"tell":null,"attach":false},{"tell":null,"attach":true}]'
        : '[{"tell":null,"attach":false},{"tell":null,"attach":false}]');
    } finally { await app.close(); }
  }
  // Bob's pad shown first and Alice's never: Alice, a contact whose typed
  // request would offer Tell on by default, is told nothing.
  const app = await harness({ shareCard: true, parseRequest, clipboard: async () => "bob-fixed\nalice-fixed" });
  try {
    await app.pasteFromClipboard();
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true");
    await app.click("Slide to send 2 payments");
    assert.equal(disclosed(app), '[["bob-fixed",false,true],["alice-fixed",false,false]]');
    assert.equal(frozen(app), '[{"tell":null,"attach":true},{"tell":null,"attach":false}]');
    assert.equal(app.sent[0].batch[1].tell, false, "an unopened entry sends Tell off explicitly");
  } finally { await app.close(); }
});

test("Send: + under the payees adds another, a payee's row opens Edit and Remove, and Cancel starts over", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    assert.equal(app.buttons("Pay Alice").length, 0, "the first payee: a contact's row opens its actions");
    await app.click("Alice");
    assert.ok(app.buttons("Send to Alice")[0] && app.buttons("Request from Alice")[0] && app.buttons("Edit Alice")[0]);
    await app.click("Send to Alice"); await app.click("2");
    await app.click("Add another payee");
    assert.ok(app.button("Back"), "choosing the next payee");
    assert.ok(app.buttons("Pay Alice")[0], "another payee: a tap picks the contact at once");
    assert.equal(app.buttons("Send to Alice").length, 0);
    assert.equal(app.button("Payment to Alice"), undefined, "the payees kept wait on the pad, unseen");
    await app.type("bob"); await app.click("3");
    assert.equal(app.buttons("Remove the payment to Alice").length, 0, "no × on a row: its actions open with it");
    await app.click("Payment to Alice");
    assert.ok(app.buttons("Change the payment to Alice")[0] && app.buttons("Remove the payment to Alice")[0]);
    await app.click("Remove the payment to Alice");
    assert.equal(app.button("Payment to Alice"), undefined);
    await app.click("Cancel the payment");
    assert.equal(app.button("Payment to bob…bob"), undefined, "every payment kept is dropped");
    assert.ok(app.button("Pay Alice"), "back to choosing a payee");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: the switch belongs to its own payment among several", async () => {
  const app = await harness({ parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.click("2");
    await app.click("Add another payment");
    await app.type("original"); await app.click("3");
    await app.click("Slide to send 2 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, !!p.tell])), '[["alice",true],["original",false]]');
  } finally { await app.close(); }
});

test("Send: a payee brought back onto the pad keeps its own switch", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob" };
  const app = await harness({ book: { contacts: [alice, bob], introductions: [] }, parseRequest: async value => invoice(value) });
  try {
    await app.pay("Alice"); await app.click("Tell Alice it was me"); await app.click("2");
    await app.click("Add another payment");
    await app.pay("Bob"); await app.click("3");
    await app.click("Payment to Alice"); await app.click("Change the payment to Alice");
    await app.click("Slide to send 2 payments");
    assert.equal(JSON.stringify(app.sent[0].batch.map(p => [p.address, !!p.tell])), '[["alice",false],["bob",true]]');
  } finally { await app.close(); }
});

test("Send: a contact that has not accepted yet is paid like any other", async () => {
  const pending = { ...alice, pending: true };
  const app = await harness({ book: { contacts: [pending], introductions: [] } });
  try {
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
    await app.click("5");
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

test("Send: Add contact and My card open from the first step", async () => {
  const app = await harness();
  try {
    assert.ok(app.button("My card"), "in the contacts card's bottom row");
    assert.ok(!app.host.querySelector("footer").textContent.includes("My card"), "no longer in the foot");
    await app.click("Add contact");
    assert.ok(app.host.querySelector('input[aria-label="Their contact card"]'));
    assert.ok(app.host.querySelector('input[aria-label="Name"]'));
  } finally { await app.close(); }
});

test("Send: a Lightning invoice naming its amount fixes the pad to it", async () => {
  const app = await harness({
    start: { withdraw: true, address: "lntbs210n1fixed" },
    withdrawals: { available: true, invoice: async value => ({ ...lightningInvoice(value), amount_msat: 21_000 }), status: async () => lightningBridge },
  });
  try {
    await app.click("5");
    await app.click("Slide to withdraw");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].withdraw.to, "lntbs210n1fixed");
    assert.equal(app.sent[0].withdraw.amount, 21, "the invoice's own amount, not the keypad's");
  } finally { await app.close(); }
});

// The bridge relaying a Lightning address's LNURL-pay service, as for
// refund@lnurl.mutinynet.com.
const METADATA = JSON.stringify([["text/identifier", "refund@lnurl.mutinynet.com"], ["text/plain", "Sats for refund"]]);
const payRequest = (overrides = {}) => ({ address: "refund@lnurl.mutinynet.com", min_msat: 1_000, max_msat: 11_000_000_000, metadata: METADATA, ...overrides });
const jsonResponse = (body, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => body, text: async () => typeof body === "string" ? body : JSON.stringify(body) });
async function withFetch(fetch, fn) {
  const original = globalThis.fetch;
  globalThis.fetch = fetch;
  try { return await fn(); } finally { globalThis.fetch = original; }
}

for (const prefix of ["", "lightning:", "LIGHTNING:"]) {
  test(`Send: a Lightning address${prefix ? ` with ${prefix}` : ""} is resolved by the bridge and withdrawn to by name at the chosen amount`, async () => {
    const asked = [];
    await withFetch(async url => { asked.push(url); return jsonResponse(payRequest()); }, async () => {
      const app = await harness({
        start: { withdraw: true, address: `${prefix}Refund@lnurl.mutinynet.com` },
        withdrawals: { available: true, invoice: async () => assert.fail("no invoice before confirmation"), status: async () => lightningBridge },
      });
      try {
        assert.deepEqual(asked, ["https://bridge.test/lightning/address/refund%40lnurl.mutinynet.com"]);
        assert.match(app.host.textContent, /Lightning · refund@lnurl\.mutinynet\.com/);
        assert.match(app.host.textContent, /₿ 1 to ₿ 100 · routing fee covered/, "the service's limits within the bridge's");
        assert.equal(app.host.querySelector('[aria-label="Payment description"]')?.textContent, "“Sats for refund”", "the description in full, not in the truncated row");
        assert.doesNotMatch(app.host.textContent, /expires before payout/, "no invoice is chosen by the user");
        await app.click("4"); await app.click("5");
        await app.click("Slide to withdraw");
        assert.equal(app.sent.length, 1);
        assert.equal(app.sent[0].withdraw.to, "refund@lnurl.mutinynet.com", "the invoice is fetched at confirmation");
        assert.equal(app.sent[0].withdraw.amount, 45);
        assert.equal(app.sent[0].withdraw.metadata, METADATA, "the details shown go with it, for its invoice to match");
        assert.equal(asked.length, 1, "the pad asks once");
      } finally { await app.close(); }
    });
  });
}

test("Send: a Lightning address's own limits refuse an amount before confirmation", async () => {
  await withFetch(async () => jsonResponse(payRequest({ min_msat: 10_000, max_msat: 50_000 })), async () => {
    const app = await harness({
      start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
      withdrawals: { available: true, status: async () => lightningBridge },
    });
    try {
      assert.match(app.host.textContent, /₿ 10 to ₿ 50/);
      await app.click("5");
      await app.click("Slide to withdraw");
      assert.equal(app.sent.length, 0);
      assert.match(app.host.textContent, /takes at least ₿ 10/);
      await app.click("5");
      await app.click("Slide to withdraw");
      assert.equal(app.sent.length, 0);
      assert.match(app.host.textContent, /takes at most ₿ 50/);
    } finally { await app.close(); }
  });
});

for (const failure of ["unreachable", "malformed", "refused", "no Lightning at the bridge"]) {
  test(`Send: a Lightning address the bridge finds ${failure} cannot start a withdrawal`, async () => {
    const fetch = async () => {
      if (failure === "unreachable") throw new TypeError("Failed to fetch");
      if (failure === "malformed") return jsonResponse(payRequest({ max_msat: 1 }));
      if (failure === "refused") return jsonResponse("refund@lnurl.mutinynet.com: Unknown user", 422);
      return jsonResponse(payRequest());
    };
    await withFetch(fetch, async () => {
      const app = await harness({
        start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
        withdrawals: { available: true, status: async () => failure === "no Lightning at the bridge" ? bridge : lightningBridge },
      });
      try {
        assert.equal(app.sent.length, 0);
        assert.equal(Boolean(app.button("Slide to withdraw")), false);
        assert.match(app.host.textContent, {
          unreachable: /The bridge cannot be reached/,
          malformed: /not a Lightning address this wallet can pay/,
          refused: /refund@lnurl\.mutinynet\.com: Unknown user/,
          "no Lightning at the bridge": /does not support Lightning/,
        }[failure]);
        assert.ok(app.button("Scan"), "another destination can be chosen");
      } finally { await app.close(); }
    });
  });
}

test("Send: an e-mail-like text is not a Lightning address where withdrawals are unavailable", async () => {
  await withFetch(async () => assert.fail("nothing is fetched"), async () => {
    const app = await harness({ start: { address: "refund@lnurl.mutinynet.com" } });
    try {
      assert.match(app.host.textContent, /Not a payment request/);
    } finally { await app.close(); }
  });
});

test("Send: a Lightning address whose details changed after the slide is read again before the next slide", async () => {
  const changed = JSON.stringify([["text/identifier", "refund@lnurl.mutinynet.com"], ["text/plain", "Second order"]]);
  const asked = [];
  const reread = deferred();
  let refuse;
  await withFetch(async url => { asked.push(url); return asked.length > 1 ? reread.promise : jsonResponse(payRequest()); }, async () => {
    const app = await harness({
      start: { withdraw: true, address: "refund@lnurl.mutinynet.com" },
      withdrawals: { available: true, status: async () => lightningBridge },
      onSend: (payment, onRejected) => { if (!refuse) refuse = onRejected; return { accepted: true }; },
    });
    try {
      await app.click("4"); await app.click("5");
      await app.click("Slide to withdraw");
      assert.equal(app.sent[0].withdraw.metadata, METADATA);
      await app.settle(() => refuse({ reason: "refund@lnurl.mutinynet.com changed its payment details since you confirmed. Nothing was sent; check them and slide again", payeeChanged: true }));
      assert.equal(asked.length, 2, "the address is read again at once");
      assert.match(app.host.textContent, /changed its payment details/);
      const held = app.button("Slide to send");
      assert.ok(held, "the pad's slide control, its payee being read");
      assert.equal(held.disabled, true, "no slide begins while the new details are read");
      await app.settle(() => reread.resolve(jsonResponse(payRequest({ metadata: changed }))));
      held.release();
      await app.settle(() => {});
      assert.equal(app.sent.length, 1, "a slide begun before the new details arrived confirms nothing");
      assert.equal(app.host.querySelector('[aria-label="Payment description"]')?.textContent, "“Second order”", "the pad shows the details as they are now");
      await app.click("Slide to withdraw");
      assert.equal(app.sent.length, 2);
      assert.equal(app.sent[1].withdraw.metadata, changed, "the next slide confirms the new details");
      assert.equal(app.sent[1].withdraw.amount, 45, "the amount stays");
    } finally { await app.close(); }
  });
});

const { createHash } = await import("node:crypto");
const { invoiceForLightningAddress, lightningAddress } = require("../client/src/withdraw.js");

test("Lightning address: only name@domain forms are recognised", () => {
  assert.equal(lightningAddress("lightning:Refund@LNURL.mutinynet.com "), "refund@lnurl.mutinynet.com");
  assert.equal(lightningAddress("a.b+c_d-e@example.co"), "a.b+c_d-e@example.co");
  for (const text of ["refund@", "@lnurl.mutinynet.com", "refund@localhost", "refund@127.0.0.1", "re fund@x.com", "refund@x.com/path", "lntbs1amountless", "https://x.com/a@b.com"]) {
    assert.equal(lightningAddress(text), null, text);
  }
});

test("Lightning address: the relayed invoice is checked here before withdrawing", async () => {
  const metadataHash = createHash("sha256").update(METADATA).digest("hex");
  const asked = [], options = [];
  const relay = (body = { invoice: "lntbs450n1fetched", metadata: METADATA }, status = 200) => async (url, init) => { asked.push(url); options.push(init); return jsonResponse(body, status); };
  const parse = (info = {}) => async pr => ({ invoice: pr.toLowerCase(), amount_msat: 45_000, description_hash: metadataHash, expires_at: 0, ...info });
  const ask = (fetch, info, metadata = METADATA) => invoiceForLightningAddress("Refund@lnurl.mutinynet.com", 45, { bridge: "https://bridge.test/", fetch, metadata, parse: parse(info) });

  assert.equal(await ask(relay()), "lntbs450n1fetched");
  assert.equal(asked[0], "https://bridge.test/lightning/address/refund%40lnurl.mutinynet.com/invoice/45");
  assert.equal(options[0].cache, "no-store", "a single-use invoice is never taken from a cache");
  // The details shown and confirmed must be the invoice's: a service that
  // changes them meanwhile is refused, its new hash notwithstanding.
  const changed = JSON.stringify([["text/identifier", "refund@lnurl.mutinynet.com"], ["text/plain", "Second order"]]);
  const changedHash = createHash("sha256").update(changed).digest("hex");
  await assert.rejects(ask(relay({ invoice: "lntbs450n1fetched", metadata: changed }), { description_hash: changedHash }),
    e => e.payeeChanged === true && /changed its payment details since you confirmed\. Nothing was sent/.test(e.message));
  await assert.rejects(ask(relay(), {}, null), /payment details were not confirmed/, "no invoice without confirmed details");
  // LUD-06 lets a service leave out the description hash.
  assert.equal(await ask(relay(), { description_hash: undefined }), "lntbs450n1fetched");
  await assert.rejects(ask(relay(), { amount_msat: 46_000 }), /invoice for another amount/);
  await assert.rejects(ask(relay(), { amount_msat: null }), /invoice for another amount/, "an amountless answer is not what was asked for");
  await assert.rejects(ask(relay(), { description_hash: "00".repeat(32) }), /invoice for another payee/);
  await assert.rejects(ask(relay("refund@lnurl.mutinynet.com: Amount too low", 422)), /refund@lnurl\.mutinynet\.com: Amount too low/);
  await assert.rejects(ask(relay({ metadata: METADATA })), /sent no invoice/);
  await assert.rejects(ask(async () => { throw new TypeError("Failed to fetch"); }), /The bridge cannot be reached/);
  await assert.rejects(invoiceForLightningAddress("refund@lnurl.mutinynet.com", 45, {
    bridge: "https://bridge.test", fetch: relay(), metadata: METADATA,
    parse: async () => { throw new Error("the Lightning invoice expires too soon"); },
  }), /expires too soon/, "the wallet's own invoice check still applies");
});
