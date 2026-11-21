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

const lightningBridge = { ...bridge, lightning: { network: "signet", fees_paid_by: "bridge" } };
const lightningInvoice = value => ({ invoice: value.toLowerCase(), expires_at: Math.floor(Date.now() / 1000) + 3_600 });

async function harness({ props = {}, start = {}, draft = { current: null }, isGiftSecret = () => false, clipboard = async () => { throw new Error("Clipboard unavailable"); }, withdrawals = {}, names = null, onSend = () => ({ accepted: true }), parseRequest = async value => {
  if (value === "alice" || value === "original") return invoice(value);
  throw new Error("Not a payment request");
} } = {}) {
  const stored = new Map();
  const storage = { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: key => stored.delete(key) };
  const sent = [], gifts = [], linkWatches = [], linkTimers = new Map(), navigationTimers = new Map();
  let scanner, done = 0;
  // Each render's onUnlocked, so a check can answer after Back.
  const checks = [];
  const wallet = {
    metadata: { owns: () => false, bind: () => ({ owner: "wallet-a", generation: 1 }) }, hasStoredWallet: () => true, unlockStored: async () => true,
    pendingGifts: () => [], isGiftSecret,
    parseRequest,
    withdrawals: { available: false, bridge: "https://bridge.test", isAddress: async () => false, status: async () => bridge, used: async () => false, ...withdrawals },
    // Bound calls (`as`) are the same calls here: Send has one wallet.
    ...(names ? { names: { available: true, ...names, as() { return this; } } } : {}),
  };
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { userAgent: "Test", clipboard: { readText: clipboard } }, localStorage: storage, sessionStorage: storage, AbortController, URL, URLSearchParams,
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
    TestUnlock: ({ onUnlocked }) => { checks.push(onUnlocked); return React.createElement("section", null, "Unlock form", React.createElement("button", { onClick: onUnlocked }, "Post checked")); },
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return wallet;
      if (name === "./rendezvous.js") return { watch: (secret, direction, onMessage, signal) => { linkWatches.push({ secret, direction, onMessage, signal }); } };
      if (name === "./given-gifts.js") return { createGivenGiftStore: () => ({ list: () => [] }) };
      if (name === "./captcha.js") return { GATED: true };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled, type, ...props }) => React.createElement("button", { type: type ?? "button", onClick, disabled, "aria-label": props["aria-label"] }, children) };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef }) => React.createElement("input", { "aria-label": label, value, ref: inputRef, onChange: event => onChange(event.target.value) }) };
      if (name.includes("modal")) return { Modal: ({ open, children }) => open ? React.createElement("section", null, children) : null };
      if (name.includes("segmented-control")) return { SegmentedControl: () => null };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel, disabled }) => {
        // As the real control does, keep the last handler it was rendered
        // with: `release` is a drag let go, which the motion library still
        // reports to a control that has been unmounted.
        const latest = React.useRef(onConfirm);
        latest.current = onConfirm;
        return React.createElement("button", { ref: node => { if (node) node.release = () => latest.current(); }, onClick: onConfirm, disabled, "data-confirmed-label": confirmedLabel }, label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Slide: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return { formatBtc: amount => `₿ ${amount}`, useFit: () => () => {}, Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./invites.js") return require("../client/src/invites.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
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
    root.render(React.createElement(context.module.exports.SendFlow, {
      start: { address: "", amount: 0, ...start }, draft, balance: 100, price: 0, header, foot, onFoot() {},
      contacts: { alice: { name: "Alice", request: "alice" } }, onContact() {},
      onSend: (payment, onRejected) => { sent.push(payment); return onSend(payment, onRejected); }, onGift: amount => { gifts.push(amount); return Promise.resolve("https://wallet.test/#gift=test"); },
      onGiftLink() {}, onDone: () => { done++; }, ...props,
    }));
    await tick();
  });
  return {
    host, sent, gifts, wallet, draft, done: () => done,
    async postChecked() { assert.ok(checks.length, "unlock step shown"); await this.settle(() => checks.at(-1)()); },
    checkAnswers() { assert.ok(checks.length, "unlock step shown"); checks.at(-1)(); },
    lastCheck() { assert.ok(checks.length, "unlock step shown"); return checks.at(-1); },
    buttons(label) { return [...host.querySelectorAll("button")].filter(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    button(label) { return [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === label || button.textContent === label); },
    async click(label) { const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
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

test("Send: pasted ordinary requests are reviewed in order with fixed and open amounts", async () => {
  const app = await harness({
    clipboard: async () => "  https://wallet.test/#pay=alice-fixed  \r\n\r\n web+scsv:bob\r\n cara ",
    parseRequest: async value => {
      if (value === "alice-fixed") return { ...invoice("alice"), amount: 7, memo: "Lunch" };
      return invoice(value);
    },
  });
  try {
    await app.click("Paste");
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
    await app.click("Pay Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.click("Paste");
    assert.deepEqual(app.entered(), ["alice-wrapped", "bob", "https://wallet.test/?pay-link#secret", "scsv:BOB", "not-a-request"]);
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 1: Duplicate recipient",
      "Entry 3: Use a Glass payment request",
      "Entry 4: Duplicate recipient",
      "Entry 5: Use a Glass payment request",
    ]);
    assert.ok(app.button("Change the payment to Alice"));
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
    await app.click("Paste");
    await app.click("Scan");
    await app.settle(() => parsing.resolve(invoice("alice")));
    assert.ok(app.button("Scanner back"));
    assert.equal(app.host.querySelector("textarea"), null);
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a late list cannot restore a payment removed during its read", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "bob\ncara",
    parseRequest: async value => value === "alice" ? invoice("alice") : parsing.promise,
  });
  try {
    await app.click("Pay Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.click("Paste");
    await app.click("Remove the payment to Alice");
    await app.settle(() => parsing.resolve(invoice("bob")));
    assert.equal(app.button("Change the payment to Alice"), undefined);
    assert.equal(app.host.querySelector("textarea"), null);
    assert.ok(app.button("Paste"));
  } finally { await app.close(); }
});

test("Send: a list corrected to one other destination is read on its own", async () => {
  const app = await harness({
    clipboard: async () => "bc1-target\nthanks",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.click("Paste");
    assert.match(app.host.textContent, /Entry 1: Use a Glass payment request/);
    await app.fill("bc1-target");
    await app.click("Done");
    assert.equal(app.host.querySelector("textarea"), null);
    assert.doesNotMatch(app.host.textContent, /Entry 1/);
    assert.equal(app.button("Paste"), undefined, "the withdrawal is on the pad");
  } finally { await app.close(); }
});

test("Send: removing a kept payment leaves a single request read running", async () => {
  const parsing = deferred();
  const app = await harness({
    clipboard: async () => "bob",
    parseRequest: async value => value === "alice" ? invoice("alice") : parsing.promise,
  });
  try {
    await app.click("Pay Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.click("Paste");
    await app.click("Remove the payment to Alice");
    await app.settle(() => parsing.resolve(invoice("bob")));
    assert.equal(app.button("Change the payment to Alice"), undefined);
    assert.ok(app.button("Slide to send"), "the request being read reaches the pad");
  } finally { await app.close(); }
});

test("Send: a typed list separates requests with commas, and Enter does not submit", async () => {
  const app = await harness({ parseRequest: async value => {
    if (value === "nope") throw new Error("Not a payment request");
    return invoice(value);
  } });
  try {
    await app.click("Enter request");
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
    await app.click("Enter request");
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

test("Send: a contact link followed by another request is refused, not paid alone", async () => {
  const app = await harness({
    clipboard: async () => "https://wallet.test/#contact=alice,https://wallet.test/#pay=bob",
    parseRequest: async value => invoice(value),
  });
  try {
    await app.click("Paste");
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), ["Entry 1: Use a Glass payment request"]);
    assert.deepEqual(app.entered(), ["https://wallet.test/#contact=alice", "https://wallet.test/#pay=bob"]);
    assert.equal(app.button("Slide to send"), undefined);
  } finally { await app.close(); }
});

test("Send: a comma typed after a single request is no part of it", async () => {
  const app = await harness();
  try {
    await app.click("Enter request");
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
    await app.click("Paste");
    assert.equal(app.host.querySelector("textarea"), null);
    assert.ok(app.button("Slide to withdraw"));
  } finally { await app.close(); }
});

test("Send: a Bitcoin URI followed by another request is refused, not withdrawn alone", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,https://wallet.test/#pay=bob",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
    parseRequest: async value => { if (value === "bob") return invoice(value); throw new Error("Not a payment request"); },
  });
  try {
    await app.click("Paste");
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
      await app.click("Paste");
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
    await app.click("Paste");
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"] li')].map(row => row.textContent), [
      "Entry 1: Use a Glass payment request", "Entry 2: Use a Glass payment request",
    ]);
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", "scsv:bad-request"]);
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
});

test("Send: a contact name that begins as an invoice does but is none stays a name", async () => {
  const link = `https://wallet.test/#contact=alice,${encodeURIComponent("LNBC Services")}`;
  const app = await harness({ withdrawals: { available: true, isAddress: async () => false, invoice: async () => { throw new Error("not an invoice"); } } });
  try {
    await app.click("Enter request");
    await app.fill(link);
    await app.click("Done");
    assert.equal(app.host.querySelector('[role="alert"] li'), null);
    assert.equal(app.host.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("Send: a gift fragment after a Bitcoin URI does not take over the paste", async () => {
  const app = await harness({
    clipboard: async () => "bitcoin:bc1-target?label=Alice,#gift=00112233445566778899aabbccddeeff",
    isGiftSecret: value => value === "00112233445566778899aabbccddeeff",
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.click("Paste");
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
    await app.click("Paste");
    assert.deepEqual(app.entered(), ["bitcoin:bc1-target?label=Alice", expired]);
    assert.equal(app.button("Slide to withdraw"), undefined);
  } finally { await app.close(); }
});

test("Send: a contact name shaped like an address but not one stays a name", async () => {
  const link = "https://wallet.test/#contact=alice,Team1Research";
  const app = await harness({ withdrawals: { available: true, isAddress: async () => false } });
  try {
    await app.click("Enter request");
    await app.fill(link);
    assert.deepEqual(app.entered(), [link]);
    await app.click("Done");
    assert.equal(app.host.querySelector('[role="alert"] li'), null);
    assert.equal(app.host.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("Send: an encoded contact name that reads like a request prefix is still a name", async () => {
  const link = `https://wallet.test/#contact=alice,${encodeURIComponent("Lightning: donations")}`;
  const app = await harness();
  try {
    await app.click("Enter request");
    await app.fill(link);
    assert.deepEqual(app.entered(), [link]);
    await app.click("Done");
    assert.equal(app.host.querySelector('[role="alert"] li'), null);
    assert.equal(app.host.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("Send: a contact link's encoded name is measured as it reads", async () => {
  const link = `https://wallet.test/#contact=alice,${encodeURIComponent("Ana María Fernández García")}`;
  assert.ok(link.split(",")[1].length > 40);
  const app = await harness();
  try {
    await app.click("Enter request");
    await app.fill(link);
    assert.deepEqual(app.entered(), [link]);
    await app.click("Done");
    assert.equal(app.host.querySelector('[role="alert"] li'), null);
    assert.equal(app.host.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("Send: a contact link entered alone keeps the comma before its name", async () => {
  const app = await harness();
  try {
    await app.click("Enter request");
    await app.fill("https://wallet.test/#contact=alice,Alice B");
    await app.click("Done");
    assert.equal(app.host.querySelector('[role="alert"] li'), null);
    assert.equal(app.host.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("Send: a recipient added again after a pasted list is refused at the slide", async () => {
  const app = await harness({
    clipboard: async () => "alice\nbob",
    parseRequest: async value => invoice(value),
  });
  try {
    await app.click("Paste");
    await app.click("1");
    await app.click("Change the payment to bob…bob");
    await app.click("2");
    await app.click("Add another payment");
    await app.click("Pay Alice");
    await app.click("3");
    await app.click("Slide to send 3 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Two payments have the same recipient/);
    await app.click(app.buttons("Remove the payment to Alice")[0]);
    assert.doesNotMatch(app.host.textContent, /Two payments have the same recipient/, "removing a duplicate retires the refusal");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(Array.from(app.sent[0].batch, ({ address, amount }) => [address, amount]), [["bob", 2], ["alice", 3]]);
  } finally { await app.close(); }
});

test("Send: a corrected list's last line that does not read stays in the field", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.click("Paste");
    await app.fill("not-a-request");
    await app.click("Done");
    assert.equal(app.host.querySelector("textarea")?.value, "not-a-request");
    assert.match(app.host.textContent, /Not a payment request/);
  } finally { await app.close(); }
});

test("Send: a failed correction keeps list checks and the text for the next one", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.click("Pay Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.click("Paste");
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

test("Send: a contact link for a kept recipient is refused while correcting a list", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.click("Pay Alice");
    await app.click("5");
    await app.click("Add another payment");
    await app.click("Paste");
    await app.fill("https://wallet.test/#contact=alice,Alice");
    await app.click("Done");
    assert.match(app.host.textContent, /Entry 1: Duplicate recipient/);
    assert.equal(app.host.querySelector("textarea")?.value, "https://wallet.test/#contact=alice,Alice");
    assert.equal(app.sent.length, 0);
  } finally { await app.close(); }
});

test("Send: a contact link accepted while correcting a list cannot be paid twice", async () => {
  const app = await harness({ clipboard: async () => "not-a-request\nalso-not" });
  try {
    await app.click("Paste");
    await app.fill("https://wallet.test/#contact=alice,Alice");
    await app.click("Done");
    await app.click("1");
    await app.click("Add another payment");
    await app.click("Pay Alice");
    await app.click("3");
    await app.click("Slide to send 2 payments");
    assert.equal(app.sent.length, 0);
    assert.match(app.host.textContent, /Two payments have the same recipient/);
  } finally { await app.close(); }
});

test("Send: a slide begun before a row was removed cannot send what is left", async () => {
  const app = await harness({
    clipboard: async () => "alice\nbob",
    parseRequest: async value => value === "alice" ? { ...invoice("alice"), amount: 7 } : invoice(value),
  });
  try {
    await app.click("Paste");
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
    assert.equal(app.sent[0].retryAddress, "alice", "an ordinary request supplies a string retry fallback");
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

test("Send: handing off a waiting payment link retains its URL separately from the request promise", async () => {
  const retryAddress = "https://wallet.test/?pay-link#original-link%2Fsecret";
  const app = await harness();
  try {
    await app.type(retryAddress); await app.click("5"); await app.click("Slide to send");
    assert.equal(app.sent.length, 1);
    const payment = app.sent[0];
    assert.equal(typeof payment.address?.then, "function", "the sender owns the request promise rather than a stringified placeholder");
    assert.equal(payment.retryAddress, retryAddress, "a failed wait can be reopened from the original typed link");
    assert.equal(payment.amount, 5);
    await app.deliverRequest("alice");
    assert.equal(await payment.address, "alice");
    assert.equal(payment.retryAddress, retryAddress, "request arrival does not replace the link's retry source");
  } finally { await app.close(); }
});

test("Send: a resolved payment link remains single-only after its draft is restored", async () => {
  const retryAddress = "https://wallet.test/?pay-link#resolved";
  const draft = { current: null };
  const first = await harness({ draft });
  try {
    await first.type(retryAddress);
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
    assert.equal(app.sent[0].retryAddress, retryAddress, "restoring and reparsing the request preserves its originating link");
    assert.equal(app.sent[0].amount, 5);
    assert.equal(app.sent[0].batch, undefined);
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
    await app.click("Pay Alice"); await app.click("5"); await app.click("Slide to send");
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

for (const kind of ["ordinary payment", "batch", "withdrawal", "waiting payment link"]) {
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
      else if (kind === "waiting payment link") await app.type("https://wallet.test/?pay-link#pending");
      else await app.click("Pay Alice");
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
    await app.click("Pay Alice"); await app.click("5"); await app.click("Slide to send");
    assert.match(app.host.textContent, /Wallet changed; retry with the current wallet/);
    assert.ok(app.button("Slide to send"));
    assert.ok(app.draft.current, "a payment known not to have been made stays available to correct");
    await app.finishNavigation();
    assert.equal(app.done(), 0, "a known refusal must not be reported as Sent or close the pad");
  } finally { await app.close(); }
});

for (const delayed of [false, true]) {
  test(`Send: a ${delayed ? "background" : "synchronous"} refusal preserves a waiting payment link for retry`, async () => {
    const completion = deferred();
    let attempts = 0;
    const app = await harness({ onSend: (_payment, onRejected) => {
      attempts++;
      if (attempts === 1) {
        if (!delayed) return { accepted: false, reason: "Try this payment again" };
        completion.promise.then(reason => onRejected?.(reason));
      }
      return { accepted: true };
    } });
    try {
      await app.type("https://wallet.test/?pay-link#refused"); await app.click("5");
      await app.click("Slide to send");
      if (delayed) await app.settle(() => completion.resolve("Try this payment again"));
      await app.finishNavigation();
      assert.equal(app.done(), 0);
      await app.deliverRequest("alice");
      await app.click("Slide to send");
      assert.equal(app.sent.length, 2);
      assert.equal(await app.sent[1].address, "alice", "a refused handoff must not lose the request being watched");
      assert.equal(app.sent[1].amount, 5);
    } finally { await app.close(); completion.resolve("Try this payment again"); }
  });
}

for (const delayed of [false, true]) {
  for (const outcome of ["expiry", "invalid request"]) {
    test(`Send: a ${delayed ? "background" : "synchronous"} refusal followed by link ${outcome} returns to recipient selection`, async () => {
      let reject;
      const app = await harness({ onSend: (_payment, onRejected) => {
        reject = onRejected;
        return delayed ? { accepted: true } : { accepted: false, reason: "Try this payment again" };
      } });
      try {
        await app.type("https://wallet.test/?pay-link#refused-then-unusable"); await app.click("5");
        await app.click("Slide to send");
        if (delayed) await app.settle(() => reject("Try this payment again"));
        if (outcome === "expiry") await app.expireLink();
        else await app.deliverRequest("invalid");
        assert.ok(app.button("Scan"), "an unusable link no longer occupies the amount pad");
        assert.ok(app.button("Paste"));
        assert.equal(Boolean(app.button("Slide to send")), false);
        assert.equal(Boolean(app.button("Change the payment to Payment link")), false);
        assert.match(app.host.textContent, outcome === "expiry" ? /The payee has not answered this payment link/ : /Not a payment request/);
        await app.finishNavigation();
        assert.equal(app.done(), 0);
        await app.click("Pay Alice"); await app.click("3"); await app.click("Slide to send");
        assert.equal(app.sent[1].address, "alice", "recipient selection can replace the failed link immediately");
        assert.equal(app.sent[1].amount, 3);
      } finally { await app.close(); }
    });
  }
}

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
          assert.ok(app.button(`Change the payment to ${expected}`).querySelector("span").classList.contains("font-bold"), "the selected survivor stays selected, or the next survivor replaces a removed selection");
          await app.click("Slide to send 2 payments");
          assert.deepEqual(Array.from(app.sent[1].batch, ({ address, amount }) => ({ address, amount })), [{ address: "original", amount: 3 }, { address: "third", amount: 4 }]);
        }
      } finally { await app.close(); }
    });
  }
}

for (const outcome of ["request", "expiry"]) {
  test(`Send: retiring a queued waiting link after its ${outcome} cannot repopulate the fresh draft`, async () => {
    const reason = "A queued payment was removed. Nothing was sent.";
    let reject;
    const app = await harness({
      start: { address: "https://wallet.test/?pay-link#retired-queue", amount: 5, queued: "q-retired" },
      onSend: (_payment, onRejected) => { reject = onRejected; return { accepted: true }; },
    });
    try {
      await app.click("Slide to send");
      if (outcome === "request") await app.deliverRequest("alice");
      else await app.expireLink();
      await app.settle(() => reject({ reason, removedQueued: ["q-retired"] }));
      assert.ok(app.button("Scan"));
      assert.ok(app.button("Paste"));
      assert.equal(Boolean(app.button("Change the payment to Payment link")), false, "the retired wait cannot give its recipient to the replacement entry");
      assert.equal(app.draft.current, null);
      assert.match(app.host.textContent, /A queued payment was removed\. Nothing was sent\./);
      assert.doesNotMatch(app.host.textContent, /The payee has not answered this payment link/);
      await app.finishNavigation();
      assert.equal(app.done(), 0);
      await app.click("Pay Alice"); await app.click("3"); await app.click("Slide to send");
      assert.equal(app.sent[1].address, "alice");
      assert.equal(app.sent[1].queued, undefined);
    } finally { await app.close(); }
  });
}

test("Send: an accepted sender keeps watching its payment link after the pad closes", async () => {
  let request;
  const app = await harness({ onSend: payment => { request = payment.address; return { accepted: true }; } });
  let closed = false;
  try {
    await app.type("https://wallet.test/?pay-link#owned-by-sender"); await app.click("5");
    await app.click("Slide to send"); await app.finishNavigation();
    assert.equal(app.done(), 1);
    await app.close(); closed = true;
    await app.deliverRequest("alice");
    assert.equal(await request, "alice", "closing Send cannot stop the request its sender owns");
  } finally { if (!closed) await app.close(); }
});

test("Send: a payment link's fixed amount arriving under a slide ends that gesture", async () => {
  const app = await harness({ parseRequest: async value => ({ ...invoice(value), amount: 9 }) });
  try {
    await app.type("https://wallet.test/?pay-link#mid-slide"); await app.click("5");
    const control = app.button("Slide to send");
    await app.deliverRequest("alice");
    assert.match(app.host.textContent, /₿ 9/);
    assert.equal(control.isConnected, false, "a key hold begun on the typed amount ends with its control");
    let released;
    await app.settle(() => { released = control.release(); });
    assert.equal(released, false, "a drag begun on the typed amount is refused when it is let go");
    assert.equal(app.sent.length, 0, "neither amount is sent by the earlier gesture");
    await app.click("Slide to send");
    assert.equal(app.sent[0]?.amount, 9, "a fresh slide confirms the amount now shown");
  } finally { await app.close(); }
});

for (const outcome of ["expiry", "fixed-amount request"]) {
  test(`Send: an accepted payment link's ${outcome} cannot change its confirmed pad during handoff`, async () => {
    let task;
    const app = await harness({
      onSend: payment => {
        task = Promise.resolve(payment.address).then(request => ({ request }), error => ({ error: error.message }));
        return { accepted: true };
      },
      parseRequest: async value => ({ ...invoice(value), amount: 9 }),
    });
    try {
      await app.type("https://wallet.test/?pay-link#handed-off"); await app.click("5");
      await app.click("Slide to send");
      if (outcome === "expiry") await app.expireLink();
      else await app.deliverRequest("alice");
      assert.ok(app.button("Slide to send"), "the sender owns the link outcome after accepting the handoff");
      assert.equal(app.button("Slide to send").getAttribute("data-confirmed-label"), "Sending");
      assert.match(app.host.textContent, /₿ 5/);
      assert.doesNotMatch(app.host.textContent, /₿ 9|The payee has not answered this payment link/);
      const result = await task;
      if (outcome === "expiry") assert.match(result.error, /The payee has not answered this payment link/);
      else assert.equal(result.request, "alice");
      await app.finishNavigation();
      assert.equal(app.done(), 1, "a local link callback cannot cancel the accepted handoff");
    } finally { await app.close(); }
  });
}

for (const acknowledgement of [undefined, true]) {
  test(`Send: ${acknowledgement === undefined ? "an absent" : "a boolean"} acknowledgement cannot claim a payment was accepted`, async () => {
    const app = await harness({ onSend: () => acknowledgement });
    try {
      await app.click("Pay Alice"); await app.click("5"); await app.click("Slide to send");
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

test("Send: opening manual entry clears an earlier request error", async () => {
  const app = await harness();
  try {
    await app.click("Scan"); await app.scan("invalid-request");
    assert.match(app.host.textContent, /Not a payment request/);
    await app.click("Enter request");
    assert.ok(app.host.querySelector("textarea"));
    assert.doesNotMatch(app.host.textContent, /Not a payment request/, "manual entry starts a new attempt without the previous error");
    await app.fill("alice"); await app.click("Done");
    assert.ok(app.button("Slide to send"));
  } finally { await app.close(); }
});

test("Send: invalid clipboard entry keeps the reason for correcting its prefilled text", async () => {
  const app = await harness({ clipboard: async () => "invalid-request" });
  try {
    await app.click("Paste");
    assert.equal(app.host.querySelector("textarea")?.value, "invalid-request");
    assert.match(app.host.textContent, /Not a payment request/, "automatic correction keeps the failure that just opened the field");
    await app.fill("alice");
    assert.doesNotMatch(app.host.textContent, /Not a payment request/, "editing the request retires the error for its old value");
  } finally { await app.close(); }
});

test("Send: a withdrawal's Paste opens the focused field without reading the clipboard", async () => {
  let reads = 0;
  const app = await harness({
    start: { withdraw: true },
    clipboard: async () => { reads++; return "bc1-target"; },
    withdrawals: { available: true, isAddress: async value => value === "bc1-target" },
  });
  try {
    await app.click("Paste");
    assert.equal(reads, 0, "the clipboard is left to the field's own paste");
    const input = app.host.querySelector("input");
    assert.ok(input, "the address field opens at once");
    assert.equal(input.value, "");
    assert.ok(document.activeElement === input, "focused in the tap, so the keyboard and its paste menu come up");
    await app.fill("bc1-target"); await app.click("Done");
    assert.ok(app.button("Slide to withdraw"));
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
    app.wallet.withdrawals.status = async () => ({ ...bridge, gate: { issuer: "bridge", epoch: 1 }, post_code: "CODE" });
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
    await app.click("Add another payment");
    assert.match(app.host.textContent, /A withdrawal is made on its own/);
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
    await app.click("Paste");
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

test("Send: @handle of a registered wallet pays its kept address as a tip", async () => {
  const names = tipNames({ carol: { registered: true, handle: "carol", address: "a".repeat(64) } });
  const app = await harness({ names });
  try {
    await app.type("@Carol");
    assert.deepEqual(names.calls, [["resolve", "carol"]]);
    assert.match(app.host.textContent, /@carol/);
    assert.match(app.host.textContent, /Their wallet/);
    assert.doesNotMatch(app.host.textContent, /has no wallet yet/);
    await app.click("5");
    await app.click("Slide to tip @carol");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "carol", amount: 5, registered: true, address: "a".repeat(64), binding: { owner: "wallet-a", generation: 1 } } }]), "the tip names the wallet its route was read for");
  } finally { await app.close(); }
});

test("Send: @handle with no wallet says where the tip waits, and pays escrow", async () => {
  const names = tipNames({ dave: { registered: false, handle: "dave", address: null } });
  const app = await harness({ names, start: { address: "@dave" } });
  try {
    assert.match(app.host.textContent, /@dave has no wallet yet\. They can claim this by signing in with X\. Until they do, you can take it back, and this network's tip service holds it\./);
    await app.click("3");
    await app.click("Add another payment");
    assert.match(app.host.textContent, /A tip is made on its own/);
    await app.click("Slide to tip @dave");
    assert.equal(JSON.stringify(app.sent), JSON.stringify([{ tip: { handle: "dave", amount: 3, registered: false, address: null, binding: { owner: "wallet-a", generation: 1 } } }]));
  } finally { await app.close(); }
});

test("Send: a tip service refusal stays on the first step in its own words", async () => {
  const names = tipNames({ carol: Object.assign(new Error("the names service refused (503): exhausted"), { namesCode: "exhausted" }) });
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /@carol can't take tips right now/);
    assert.equal(app.button("Slide to send"), undefined);
  } finally { await app.close(); }
});

test("Send: a handle whose wallet changed is paid anew only once the user asks", async () => {
  const names = tipNames({ carol: Object.assign(new Error("changed"), { namesCode: "key_changed" }) });
  const app = await harness({ names });
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /@carol's wallet changed since you last tipped them/);
    assert.deepEqual(names.calls, [["resolve", "carol"]], "the kept address is not replaced by itself");
    await app.click("Pay @carol's new wallet");
    assert.deepEqual(names.calls, [["resolve", "carol"], ["forget", "carol"], ["resolve", "carol"]]);
    assert.match(app.host.textContent, /Their wallet/);
  } finally { await app.close(); }
});

test("Send: without a names service @handle is no payee, as before", async () => {
  const app = await harness();
  try {
    await app.type("@carol");
    assert.match(app.host.textContent, /Not a payment request/);
  } finally { await app.close(); }
});

// X profiles on the tip pad (web/README.md, Tips to X handles): the tip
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
    assert.match(app.host.textContent, /@CaRol/, "the handle in X's case");
    assert.match(app.host.textContent, /X handle/);
    assert.match(app.host.textContent, /No wallet yet/);
    const picture = app.host.querySelector("img");
    assert.equal(picture?.getAttribute("src"), "https://names.test/profile/carol/picture");
    await app.click("5");
    await app.click("Slide to tip @CaRol");
    assert.equal(app.sent.length, 1);
    assert.equal(app.sent[0].tip.handle, "carol", "the handle stays the identity");
    assert.equal(app.sent[0].tip.profile.name, "Carol (the real one)", "kept by the wallet once the tip is paid");
    assert.deepEqual(app.sent[0].tip.binding, { owner: "wallet-a", generation: 1 }, "for the wallet the tip was read for");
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
    assert.doesNotMatch(app.host.textContent, /has no wallet yet/);
    assert.equal([...app.host.querySelectorAll("button")].some((b) => /^Slide to/.test(b.textContent)), false);
    await app.click("5");
    assert.equal(app.sent.length, 0);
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
      assert.match(app.host.textContent, /Couldn't check this handle on X/);
      assert.match(app.host.textContent, /@dave/);
      assert.equal(app.host.querySelector("img"), null);
      assert.ok(app.host.querySelector("[data-avatar=neutral]"));
      await app.click("3");
      await app.click("Slide to tip @dave");
      assert.equal(app.sent.length, 1);
      assert.equal(app.sent[0].tip.profile, undefined, "nothing to keep for an unchecked handle");
    } finally { await app.close(); }
  });
}

test("Send: Tip on X suggests only handles tipped before, then the handle typed", async () => {
  const calls = [];
  const names = { ...tipNames({ carmen: { registered: false, handle: "carmen", address: null }, carl: { registered: false, handle: "carl", address: null } }, calls),
    profile: profileOf({ carmen: { state: "found", handle: "Carmen", name: "Carmen M", picture: null } }, calls) };
  const profiles = { carmen: { handle: "Carmen", name: "Carmen M", picture: false, at: 2 } };
  const app = await harness({ names, props: { tipped: ["carmen", "bob"], profiles } });
  try {
    assert.match(app.host.textContent, /Send to anyone by their X handle\. They don't need a wallet yet\./);
    await app.click("Tip on X");
    assert.ok(app.host.querySelector("input[aria-label='X handle']"));
    const field = app.host.querySelector("input[aria-label='X handle']");
    await app.settle(() => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(field, "@CA");
      field.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    assert.ok(app.button("Tip Carmen M, @Carmen"), "a tipped handle starting with it, with its saved name");
    assert.equal(app.button("Tip @bob"), undefined, "not one that does not start with it");
    assert.ok(app.button("Tip @ca"), "the handle typed, last");
    assert.deepEqual(calls, [], "nothing is asked of any server while typing");
    await app.click("Tip @ca");
    // Not a tipped handle and no answer for it: it fails back to Tip on X.
    assert.ok(app.host.querySelector("input[aria-label='X handle']"));
    await app.click("Tip Carmen M, @Carmen");
    assert.match(app.host.textContent, /Slide to tip @Carmen/);
  } finally { await app.close(); }
});

// A handle pasted whole is read whole: `@` and 15 characters fit the
// field, and one too long is refused, never cut down to another's handle.
test("Send: Tip on X refuses a handle too long rather than tip a shorter one", async () => {
  const calls = [];
  const app = await harness({ names: tipNames({}, calls) });
  try {
    await app.click("Tip on X");
    const field = app.host.querySelector("input[aria-label='X handle']");
    assert.ok(field.maxLength === -1 || field.maxLength >= 16, "the field does not cut a pasted @handle short");
    const type = (value) => app.settle(() => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(field, value);
      field.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await type("@abcdefghijklmno");
    assert.ok(app.button("Tip @abcdefghijklmno"), "the 15-character handle pasted with its @");
    await type("abcdefghijklmnop");
    assert.equal(app.button("Tip @abcdefghijklmno"), undefined, "not the first 15 of a longer one");
    assert.equal([...app.host.querySelectorAll("button")].some((b) => /^Tip @/.test(b.textContent)), false);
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
    await app.click("Tip on X");
    const field = app.host.querySelector("input[aria-label='X handle']");
    const type = (value) => app.settle(() => {
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(field, value);
      field.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    for (const value of ["@@max", "@ max", "ma x"]) {
      await type(value);
      assert.equal(field.value, value, "shown as typed");
      assert.equal([...app.host.querySelectorAll("button")].some((b) => /^Tip /.test(b.getAttribute("aria-label") ?? b.textContent)), false, value);
      assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/, value);
    }
    await type(" @Max ");
    assert.ok(app.button("Tip @max"), "one @ and the space around it are fine");
    assert.deepEqual(calls, []);
  } finally { await app.close(); }
});

test("Send: without a names service there is no Tip on X", async () => {
  const app = await harness();
  try {
    assert.equal(app.button("Tip on X"), undefined);
    assert.doesNotMatch(app.host.textContent, /Send to anyone by their X handle/);
  } finally { await app.close(); }
});
