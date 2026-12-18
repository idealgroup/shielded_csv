// The mounted explorer page, opened from a wallet link, against a scripted
// explorer service: which of the wallet's nullifiers it names to the server,
// and when.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React from "react";

const dom = new JSDOM(
  '<body><script id="network" type="application/json">{"explorer_api":"/api"}</script><div id="root"></div></body>',
  { url: "https://wallet.test/explorer#first" },
);
globalThis.window = dom.window;
globalThis.document = dom.window.document;
const reactDom = await import("react-dom/client");
const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/explorer.jsx", import.meta.url), "utf8"), {
  loader: "jsx", format: "cjs", jsxFactory: "h", jsxFragment: "React.Fragment",
}).code;

const tick = () => new Promise(resolve => setImmediate(resolve));
async function until(condition, what) {
  for (let i = 0; i < 200; i++) {
    if (condition()) return;
    await tick();
  }
  assert.fail(`timed out waiting for ${what}`);
}
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };
const element = tag => ({ children }) => React.createElement(tag, null, children);
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
// Interface components show their children and nothing else.
const components = new Proxy({}, { get: (_, name) => (name === "__esModule" ? false : wrapper) });

test("a wallet link names no nullifier before /pending answers, nor after it turns out partial", async () => {
  const sent = [];
  const gates = [];
  const answers = { "/status": { sequencing: "l1", scanned_height: 0, shielded_blocks: 0 } };
  // Requests for these paths wait until the test answers them.
  const held = path => path === "/pending" || path.startsWith("/publication/");
  const fetch = url => {
    const path = url.replace(/^\/api/, "");
    sent.push(path);
    const json = value => ({ ok: true, status: 200, json: async () => value });
    if (!held(path)) return Promise.resolve(json(path.startsWith("/blocks") ? [] : answers[path]));
    const gate = deferred();
    gates.push({ path, answer: value => gate.resolve(value === null ? { ok: false, status: 404 } : json(value)) });
    return gate.promise;
  };
  const gate = path => gates.find(g => g.path === path);
  const lookups = () => sent.filter(path => path.startsWith("/publication/"));
  const cache = { transfers: ["first", "second"].map(nullifier => ({ direction: "OUTGOING", nullifier })) };
  let poll;
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    document, location: dom.window.location, fetch, setTimeout, clearTimeout,
    localStorage: { getItem: key => (key === "glass_app_cache" ? JSON.stringify(cache) : null) },
    setInterval: callback => { poll = callback; return 1; }, clearInterval() {},
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom/client") return reactDom;
      if (name === "./explorer-data.js") return require("../client/src/explorer-data.js");
      if (name === "./explorer-witness.js") return require("../client/src/explorer-witness.js");
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, useReducedMotion: () => true,
        motion: new Proxy({}, { get: (_, tag) => element(tag) }) };
      if (name === "./shell.jsx") return { TEXT_ACTION: "", formatDigits: String };
      if (name === "./theme.js") return { watchSystemTheme() {} };
      if (name.includes("copy-button")) return { CopyButton: wrapper, useCopyToClipboard: () => ({ copy() {}, status: "" }) };
      if (name.includes("value-flash")) return { ValueFlash: ({ value }) => String(value) };
      return components;
    },
  };
  vm.runInNewContext(code, context);
  const page = () => document.getElementById("root").textContent;

  // The page is up and has asked for the pending list, which has not come.
  await until(() => gate("/pending"), "the first /pending request");
  await tick();
  assert.deepEqual(lookups(), [], "nothing is asked while the pending list is unread");

  // A complete, empty list: the first nullifier may be asked for.
  gates.shift().answer({ queued: [], queued_count: 0, in_flight: null, additional_in_flight: [], in_flight_count: 0 });
  await until(() => lookups().length === 1, "the first lookup");
  assert.deepEqual(lookups(), ["/publication/first"]);

  // The next poll finds more queued than it lists. The moment the page shows
  // that, before any later effect cleanup, the first lookup is answered.
  const observer = new dom.window.MutationObserver(() => {
    if (!page().includes("Not located yet")) return;
    observer.disconnect();
    gate("/publication/first").answer(null);
  });
  observer.observe(document.getElementById("root"), { childList: true, subtree: true, characterData: true });
  poll();
  await until(() => gates.some(g => g.path === "/pending"), "the second /pending request");
  gate("/pending").answer({ queued: [], queued_count: 120, in_flight: null, additional_in_flight: [], in_flight_count: 0 });
  await until(() => page().includes("Not located yet"), "the partial list on the page");
  assert.match(page(), /120 pending/);
  for (let i = 0; i < 5; i++) await tick();
  assert.deepEqual(lookups(), ["/publication/first"], "the second nullifier is not named");
});
