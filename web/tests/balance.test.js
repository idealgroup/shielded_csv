import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import { buildSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

// The real `Balance` (shell.jsx), as Send's review header uses it: the
// figure a screen reader hears is a live status named by its label, whether
// it is the ₿ digits (ValueFlash) or a dollar amount being typed (`text`).
const dom = new JSDOM("<body></body>", { url: "https://wallet.test", pretendToBeVisual: true });
for (const name of ["HTMLElement", "SVGElement", "Element", "Node", "getComputedStyle", "requestAnimationFrame", "cancelAnimationFrame"]) globalThis[name] ??= dom.window[name];
globalThis.window ??= dom.window;
globalThis.document ??= dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
// The observers, with what each watches, which a test calls as a resize would.
const observers = new Set();
globalThis.ResizeObserver ??= class {
  constructor(callback) { this.callback = callback; this.targets = new Set(); }
  observe(target) { this.targets.add(target); observers.add(this); }
  unobserve(target) { this.targets.delete(target); }
  disconnect() { this.targets.clear(); observers.delete(this); }
};
const frame = () => new Promise((resolve) => requestAnimationFrame(resolve));
globalThis.matchMedia ??= () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
for (const name of ["addEventListener", "removeEventListener"]) globalThis[name] ??= window[name].bind(window);
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const built = buildSync({
  entryPoints: [new URL("../client/src/shell.jsx", import.meta.url).pathname], bundle: true, write: false, format: "cjs",
  jsx: "transform", jsxFactory: "React.createElement", jsxFragment: "React.Fragment", external: ["react", "react-dom", "motion/react", "motion"],
  banner: { js: "const React = require('react');" }, logLevel: "silent",
});
const shell = { exports: {} };
new Function("require", "module", "exports", "window", "document", built.outputFiles[0].text)(require, shell, shell.exports, window, document);
const { Balance, useYieldingTop } = shell.exports;

async function render(props) {
  const host = document.body.appendChild(document.createElement("div"));
  const root = createRoot(host);
  await act(async () => root.render(React.createElement(Balance, props)));
  return { host, update: (next) => act(async () => root.render(React.createElement(Balance, next))), close: () => act(async () => root.unmount()) };
}

test("Balance: a typed dollar amount is a live output named by its label", async () => {
  const view = await render({ balance: 50, text: "$0.05", label: "Amount to send in $", usd: "₿ 50", sub: "of ₿ 100 available", arrow: false });
  try {
    const output = view.host.querySelector("output");
    assert.ok(output, "an <output>, a live status, not a plain span");
    assert.equal(output.getAttribute("aria-label"), "Amount to send in $");
    assert.equal(output.textContent, "$0.05");
    assert.equal(output.closest("[aria-hidden=true]"), null, "not hidden from screen readers");
    await view.update({ balance: 60, text: "$0.06", label: "Amount to send in $", usd: "₿ 60", sub: "of ₿ 100 available", arrow: false });
    assert.equal(view.host.querySelector("output").textContent, "$0.06", "said again as it changes");
  } finally { await view.close(); }
});

test("Balance: the ₿ figure keeps ValueFlash's live, labelled reading", async () => {
  const view = await render({ balance: 5, label: "Amount to send in ₿", usd: "$0.01", arrow: false });
  try {
    assert.equal(view.host.querySelector("output"), null);
    const live = view.host.querySelector('[aria-live="polite"]');
    assert.ok(live, "ValueFlash's live region");
    assert.equal(live.textContent, "Amount to send in ₿: 5");
  } finally { await view.close(); }
});

// `useYieldingTop`, under a stand-in layout: the header takes 92, 42, 24 or
// no pixels by the frame's `data-top-yield`, and what it gives up goes to
// the review's notes, which need `need` pixels and are cut off with less;
// a notice opening under the review takes `taken` pixels from them.
test("useYieldingTop: the header takes the largest size that leaves the review's notes whole", async () => {
  const header = { undefined: 92, short: 42, line: 24, none: 0 };
  let need = 0, taken = 0;
  const notesRoom = (el) => 40 + 92 - header[el.closest("main").dataset.topYield] - taken;
  const proto = window.HTMLElement.prototype;
  const saved = ["scrollHeight", "clientHeight"].map((key) => [key, Object.getOwnPropertyDescriptor(proto, key)]);
  Object.defineProperty(proto, "scrollHeight", { configurable: true, get() { return this.classList.contains("send-review-notes") ? need : 0; } });
  Object.defineProperty(proto, "clientHeight", { configurable: true, get() { return this.classList.contains("send-review-notes") ? notesRoom(this) : 0; } });
  function Review({ active }) {
    const pane = React.useRef(null);
    useYieldingTop(pane, active);
    return React.createElement("div", { ref: pane, className: "send-review" }, React.createElement("div", { className: "send-review-notes" }));
  }
  const host = document.body.appendChild(document.createElement("main"));
  host.appendChild(document.createElement("div")).className = "wallet-frame-top";
  const root = createRoot(host.appendChild(document.createElement("div")));
  const show = (active) => act(async () => root.render(React.createElement(Review, { active })));
  // A resize as the observers watching `target` see it, refitted on the
  // next frame.
  const resize = (to, target = host) => act(async () => {
    need = to;
    for (const watch of observers) if (watch.targets.has(target)) watch.callback([]);
    await frame();
  });
  try {
    need = 40;
    await show(true);
    assert.equal(host.dataset.topYield, undefined, "notes that fit leave the header as it is");
    await resize(41);
    assert.equal(host.dataset.topYield, "short", "a pixel short, it takes two lines");
    await resize(40 + 92 - 24);
    assert.equal(host.dataset.topYield, "line");
    await resize(40 + 92 - 24 + 1);
    assert.equal(host.dataset.topYield, "none");
    await resize(500);
    assert.equal(host.dataset.topYield, "none", "notes that do not fit even so go without the header");
    await resize(60);
    assert.equal(host.dataset.topYield, "short", "and it comes back as the room does");
    // The wallet-busy notice takes the review's room while the frame keeps
    // its size: the pane's own observer refits it.
    const pane = host.querySelector(".send-review");
    taken = 30;
    await resize(61, pane);
    assert.equal(host.dataset.topYield, "line", "the pane itself is watched");
    taken = 0;
    await resize(61, pane);
    assert.equal(host.dataset.topYield, "short", "and the header comes back as the notice closes");
    await show(false);
    assert.equal(host.dataset.topYield, undefined, "a review that does not ask leaves the header alone");
  } finally {
    await act(async () => root.unmount());
    host.remove();
    for (const [key, descriptor] of saved) {
      if (descriptor) Object.defineProperty(proto, key, descriptor);
      else delete proto[key];
    }
  }
});
