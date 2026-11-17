import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { webcrypto } from "node:crypto";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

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
const invoice = address => ({ address, courier: "https://courier.test" });
const bridge = { owner: "wallet-a", min_value: 1, max_value: 100 };

async function harness({ start = {}, draft = { current: null }, clipboard = async () => { throw new Error("Clipboard unavailable"); }, withdrawals = {}, onSend = () => {}, parseRequest = async value => {
  if (value === "alice" || value === "original") return invoice(value);
  throw new Error("Not a payment request");
} } = {}) {
  const stored = new Map();
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const sent = [], gifts = [], linkWatches = [], linkTimers = new Map(), navigationTimers = new Map();
  let scanner, done = 0;
  const wallet = {
    metadata: { owns: () => false }, hasStoredWallet: () => true, unlockStored: async () => true,
    pendingGifts: () => [], isGiftSecret: () => false,
    parseRequest,
    withdrawals: { available: false, isAddress: async () => false, status: async () => bridge, used: async () => false, ...withdrawals },
  };
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { userAgent: "Test", clipboard: { readText: clipboard } }, localStorage: storage, AbortController, URL, URLSearchParams,
    matchMedia: () => ({ matches: false }),
    addEventListener() {}, removeEventListener() {},
    setTimeout(fn, delay, ...args) {
      if (delay === 10 * 60 * 1000) { const timer = {}; linkTimers.set(timer, () => fn(...args)); return timer; }
      if (delay === 450) { const timer = {}; navigationTimers.set(timer, () => fn(...args)); return timer; }
      return setTimeout(fn, delay, ...args);
    },
    clearTimeout(timer) { if (!linkTimers.delete(timer) && !navigationTimers.delete(timer)) clearTimeout(timer); },
    setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    ResizeObserver: class { observe() {} disconnect() {} },
    TestScanner: props => { scanner = props; return React.createElement("section", { "data-scanning": true }, "Scanning", React.createElement("button", { onClick: props.onBack }, "Scanner back")); },
    TestGiftQr: ({ onBack }) => React.createElement("button", { onClick: onBack }, "Gift back"),
    TestUnlock: () => React.createElement("section", null, "Unlock form"),
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name === "./rendezvous.js") return { watch: (secret, direction, onMessage, signal) => { linkWatches.push({ secret, direction, onMessage, signal }); } };
      if (name === "./given-gifts.js") return { createGivenGiftStore: () => ({ list: () => [] }) };
      if (name === "./captcha.js") return { GATED: true };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled, type, ...props }) => React.createElement("button", { type: type ?? "button", onClick, disabled, "aria-label": props["aria-label"] }, children) };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange }) => React.createElement("input", { "aria-label": label, value, onChange: event => onChange(event.target.value) }) };
      if (name.includes("modal")) return { Modal: ({ open, children }) => open ? React.createElement("section", null, children) : null };
      if (name.includes("segmented-control")) return { SegmentedControl: () => null };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel }) => React.createElement("button", { onClick: onConfirm, "data-confirmed-label": confirmedLabel }, label) };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Slide: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return { formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      return {};
    },
  };
  vm.runInNewContext(code, context);
  const host = document.createElement("main"); document.body.append(host);
  const header = document.createElement("header"), pane = document.createElement("div"), foot = document.createElement("footer");
  host.append(header, pane, foot);
  const root = createRoot(pane);
  await act(async () => {
    root.render(React.createElement(context.module.exports.SendFlow, {
      start: { address: "", amount: 0, ...start }, draft, balance: 100, price: 0, header, foot, onFoot() {},
      contacts: { alice: { name: "Alice", request: "alice" } }, onContact() {},
      onSend: payment => { sent.push(payment); return onSend(payment); }, onGift: amount => { gifts.push(amount); return Promise.resolve("https://wallet.test/#gift=test"); },
      onGiftLink() {}, onDone: () => { done++; },
    }));
    await tick();
  });
  return {
    host, sent, gifts, wallet, draft, done: () => done,
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async scan(value) { assert.ok(scanner, "scanner mounted"); await act(async () => { scanner.onResult(value); await tick(); }); },
    async fill(value) {
      const input = host.querySelector("input"); assert.ok(input, "typed request field available");
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    async type(value) { await this.click("Paste"); await this.fill(value); await this.click("Done"); },
    async expireLink() { await this.settle(() => { for (const [timer, expire] of linkTimers) { linkTimers.delete(timer); expire(); } }); },
    async deliverRequest(value) {
      const watch = linkWatches.findLast(watch => !watch.signal.aborted);
      assert.ok(watch, "waiting for a payment-link request");
      await this.settle(() => watch.onMessage({ type: "request", request: value }));
    },
    async finishNavigation() { await this.settle(() => { for (const [timer, finish] of navigationTimers) { navigationTimers.delete(timer); finish(); } }); },
    async close() { await act(async () => { root.unmount(); await tick(); }); host.remove(); },
  };
}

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
      await app.click("Paste");
      await app.click("Gift"); await app.click("5");
      await app.settle(() => addressCheck.resolve(isBitcoin));
      assert.ok(app.button("Slide to send a gift"), "an earlier request must not replace the gift pad");
      await app.click("Slide to send a gift");
      assert.deepEqual(app.gifts, [5]);
      assert.equal(app.sent.length, 0);
    } finally { await app.close(); }
  });
}

test("Send: choosing Gift discards a stale clipboard result", async () => {
  const clipboard = deferred();
  const app = await harness({ clipboard: () => clipboard.promise });
  try {
    await app.click("Paste");
    await app.click("Gift"); await app.click("5");
    await app.settle(() => clipboard.resolve("alice"));
    assert.ok(app.button("Slide to send a gift"), "a clipboard read from recipient selection must not replace the gift pad");
    await app.click("Slide to send a gift");
    assert.deepEqual(app.gifts, [5]);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

for (const kind of ["link", "withdrawal"]) {
  test(`Send: an unchecked restored ${kind} cannot join a kept payment after failure`, async () => {
    const status = deferred();
    const draft = { current: null };
    const options = { draft, withdrawals: { available: kind === "withdrawal", isAddress: async value => value === "bc1-target", status: () => status.promise } };
    const first = await harness(options);
    try {
      await first.click("Pay Alice"); await first.click("2"); await first.click("Add another payment");
      await first.type(kind === "link" ? "https://wallet.test/?pay-link#waiting" : "bc1-target");
      await first.click("3");
    } finally { await first.close(); }
    const app = await harness(options);
    try {
      if (kind === "link") await app.expireLink();
      else await app.settle(() => status.reject(new Error("Bridge unavailable")));
      await app.click("Change the payment to Alice");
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

test("Send: a resolved payment link remains single-only after its draft is restored", async () => {
  const draft = { current: null };
  const first = await harness({ draft });
  try {
    await first.type("https://wallet.test/?pay-link#resolved");
    await first.deliverRequest("alice");
    await first.click("5");
  } finally { await first.close(); }
  const app = await harness({ draft });
  try {
    await app.click("Add another payment");
    assert.ok(app.button("Slide to send"), "a restored payment link cannot start another payee");
    assert.equal(Boolean(app.button("Paste")), false);
    assert.match(app.host.textContent, /payment link is paid on its own/i);
    await app.click("Slide to send");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].address, "alice", "the resolved request survives restoration without a new rendezvous promise");
    assert.equal(app.sent[0].amount, 5);
    assert.equal(app.sent[0].batch, undefined);
  } finally { await app.close(); }
});

test("Send: an asynchronous refusal keeps the payment on the pad without reporting Sent", async () => {
  const acknowledgement = deferred();
  let retryAccepted = false;
  const app = await harness({ onSend: () => retryAccepted ? true : acknowledgement.promise });
  try {
    await app.click("Pay Alice"); await app.click("5"); await app.click("Slide to send");
    assert.equal(app.button("Slide to send").getAttribute("data-confirmed-label"), "Sending");
    await app.click("Slide to send");
    assert.equal(app.sent.length, 1, "an outstanding acknowledgement prevents another submission");
    await app.finishNavigation();
    assert.equal(app.done(), 0, "submission alone must not leave Send");
    await app.settle(() => acknowledgement.resolve(false));
    assert.ok(app.button("Slide to send"), "a refused send remains available to retry");
    assert.ok(app.draft.current, "a refusal does not consume the draft");
    await app.finishNavigation();
    assert.equal(app.done(), 0);
    retryAccepted = true;
    await app.click("Slide to send"); await app.finishNavigation();
    assert.equal(app.sent.length, 2);
    assert.equal(app.done(), 1, "an accepted retry can complete the flow");
  } finally { acknowledgement.resolve(false); await app.close(); }
});

for (const asynchronous of [false, true]) {
  test(`Send: a ${asynchronous ? "delayed" : "synchronous"} refusal preserves a waiting payment link for retry`, async () => {
    const acknowledgement = deferred();
    let attempts = 0;
    const app = await harness({ onSend: () => ++attempts === 1 ? (asynchronous ? acknowledgement.promise : false) : true });
    try {
      await app.type("https://wallet.test/?pay-link#refused"); await app.click("5");
      await app.click("Slide to send");
      if (asynchronous) await app.settle(() => acknowledgement.resolve(false));
      await app.finishNavigation();
      assert.equal(app.done(), 0);
      await app.deliverRequest("alice");
      await app.click("Slide to send");
      assert.equal(app.sent.length, 2);
      assert.equal(await app.sent[1].address, "alice", "a refused handoff must not lose the request being watched");
      assert.equal(app.sent[1].amount, 5);
    } finally { acknowledgement.resolve(false); await app.close(); }
  });
}

test("Send: choosing a replacement payee on the first step detaches the original queue ID", async () => {
  const app = await harness({ start: { address: "original", amount: 5, queued: "q-original" }, parseRequest: async value => {
    if (value === "original") throw new Error("Old request unavailable");
    return invoice(value);
  } });
  try {
    await app.click("Pay Alice");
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
      await app.click("Pay Alice"); await app.click("Slide to send");
      assert.equal(app.sent.length, 0, "the gift amount belongs only to that gift");
      await app.click("3"); await app.click("Slide to send");
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].amount, 3);
    } finally { await app.close(); }
  });
}

for (const clipboard of ["", "not a payment request"]) {
  test(`Send: a readable ${clipboard ? "invalid" : "empty"} clipboard permits typed entry`, async () => {
    const app = await harness({ clipboard: async () => clipboard });
    try {
      await app.click("Paste");
      await app.fill("alice"); await app.click("Done");
      await app.click("3"); await app.click("Slide to send");
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].address, "alice");
      assert.equal(app.sent[0].amount, 3);
    } finally { await app.close(); }
  });
}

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
    app.wallet.withdrawals.status = async () => ({ ...bridge, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" });
    await app.click("Retry");
    assert.match(app.host.textContent, /Unlock form/);
    assert.equal(Boolean(app.button("Scan")), false);
    await app.click("Back");
    assert.equal(app.done(), 1);
  } finally { await app.close(); }
});
