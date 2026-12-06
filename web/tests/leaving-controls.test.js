import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

// The real Motion library and the app's own `Fade`: a view that is fading
// out keeps the props of its last render, so its controls must take no taps
// from the moment it starts to leave.
const dom = new JSDOM("<body></body>", { url: "https://wallet.test", pretendToBeVisual: true });
for (const name of ["HTMLElement", "SVGElement", "Element", "Node", "getComputedStyle", "requestAnimationFrame", "cancelAnimationFrame"]) globalThis[name] ??= dom.window[name];
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const { AnimatePresence } = require("motion/react");
const source = readFileSync(new URL("../client/src/motion.jsx", import.meta.url), "utf8");
const code = transformSync(source, { loader: "jsx", format: "cjs", jsx: "transform", jsxFactory: "React.createElement" }).code;
const module = { exports: {} };
new Function("require", "module", "exports", "React", code)(require, module, module.exports, React);
const { Fade } = module.exports;

test("a view that starts to leave takes no taps while it fades out", async () => {
  const host = document.body.appendChild(document.createElement("div"));
  const root = createRoot(host);
  const view = (request) =>
    React.createElement(AnimatePresence, { initial: false, mode: "popLayout" },
      React.createElement(Fade, { key: request, as: "span", className: "foot" },
        React.createElement("button", { "data-request": request }, "Copy")));
  await act(async () => root.render(view("old")));
  const old = host.querySelector('[data-request="old"]');
  assert.equal(old.closest(".foot").hasAttribute("inert"), false);

  await act(async () => root.render(view("new")));
  // Still on the page, mid-fade, beside the view that replaced it.
  assert.equal(old.isConnected, true);
  assert.equal(old.closest(".foot").hasAttribute("inert"), true);
  const next = host.querySelector('[data-request="new"]');
  assert.equal(next.closest(".foot").hasAttribute("inert"), false);
  await act(async () => root.unmount());
});

// The wallet's frame shows a tab's screen as soon as the tab is chosen and
// drops the screen before at once, rather than holding the new one back
// until the old one's fade has finished, which a long wallet call keeping
// the page busy could put off for seconds, or letting the two overlap.
test("a wallet tab tapped shows its screen at once, and the one before goes", async () => {
  const { buildSync } = await import("esbuild");
  const built = buildSync({
    entryPoints: [new URL("../client/src/shell.jsx", import.meta.url).pathname], bundle: true, write: false, format: "cjs",
    jsx: "transform", jsxFactory: "React.createElement", jsxFragment: "React.Fragment", external: ["react", "react-dom", "motion/react", "motion"],
    banner: { js: "const React = require('react');" }, logLevel: "silent",
  });
  const shell = { exports: {} };
  globalThis.ResizeObserver ??= class { observe() {} disconnect() {} };
  globalThis.matchMedia ??= () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  for (const name of ["addEventListener", "removeEventListener"]) globalThis[name] ??= window[name].bind(window);
  new Function("require", "module", "exports", "window", "document", built.outputFiles[0].text)(require, shell, shell.exports, window, document);
  const { WalletFrame } = shell.exports;
  const host = document.body.appendChild(document.createElement("div"));
  const root = createRoot(host);
  const frame = (tab) => React.createElement(WalletFrame, { tab, onSelect() {} }, React.createElement("p", { "data-screen": tab }, tab));
  await act(async () => root.render(frame("home")));
  const home = host.querySelector('[data-screen="home"]');
  await act(async () => root.render(frame("contacts")));
  assert.ok(host.querySelector('[data-screen="contacts"]'), "the tab's screen is on the page at once");
  assert.equal(home.isConnected, false, "the screen before is gone, not fading over it");
  await act(async () => root.unmount());
});
