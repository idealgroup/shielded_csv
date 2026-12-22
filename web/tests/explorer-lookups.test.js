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

// Mounts the page afresh at /explorer`hash` against `fetch` (called as
// `fetch(url, { signal })`, with the /api prefix kept). The page's poll timer and `pageshow` listener
// are handed back rather than run, and every request timeout is held until
// `expire()` ends them all, so a test decides when a request times out.
function mount(fetch, { cache = { transfers: [] }, hash = "", any = true } = {}) {
  dom.window.history.replaceState(null, "", `/explorer${hash}`);
  const root = document.createElement("div");
  root.id = "root";
  document.getElementById("root").replaceWith(root);
  let poll;
  const listeners = {};
  const timeouts = [];
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    document, location: dom.window.location, fetch, setTimeout, clearTimeout, AbortController,
    AbortSignal: {
      // `any: false` is a browser without `AbortSignal.any`.
      ...(any ? { any: signals => AbortSignal.any(signals) } : {}),
      timeout: () => { const timeout = new AbortController(); timeouts.push(timeout); return timeout.signal; },
    },
    window: { addEventListener: (type, listener) => { listeners[type] = listener; }, removeEventListener() {} },
    localStorage: { getItem: key => (key === "glass_app_cache" ? JSON.stringify(cache) : null) },
    setInterval: callback => { poll = callback; return 1; }, clearInterval() {},
    require(name) {
      if (name === "react") return React;
      if (name === "react-dom/client") return reactDom;
      if (name === "./explorer-data.js") return require("../client/src/explorer-data.js");
      if (name === "./explorer-witness.js") return require("../client/src/explorer-witness.js");
      if (name === "./maintenance.js") return require("../client/src/maintenance.js");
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
  return {
    poll: () => poll(),
    restore: () => listeners.pageshow({ persisted: true }),
    expire: () => timeouts.splice(0).forEach(timeout => timeout.abort(new Error("signal timed out"))),
    page: () => root.textContent,
  };
}

// A scripted explorer service: `answers[path]` (a function of the request
// count for that path, or a value) answers at once; a path in `holding` waits
// until the test answers it. Every request ends as its signal aborts.
function service(answers, holding = () => false) {
  const sent = [];
  const gates = [];
  const json = value => ({ ok: true, status: 200, json: async () => value });
  const fetch = (url, { signal } = {}) => {
    const path = url.replace(/^\/api/, "").replace(/^\/blocks\?.*/, "/blocks");
    sent.push(path);
    const count = sent.filter(p => p === path).length;
    return new Promise((resolve, reject) => {
      signal?.addEventListener("abort", () => reject(signal.reason));
      if (holding(path, count)) {
        gates.push({ path, signal, answer: value => resolve(value === null ? { ok: false, status: 404 } : json(value)) });
        return;
      }
      const answer = typeof answers[path] === "function" ? answers[path](count) : answers[path];
      resolve(answer instanceof Error ? { ok: false, status: 500, statusText: answer.message } : json(answer));
    });
  };
  return { fetch, sent, gates, gate: path => gates.find(g => g.path === path && !g.signal?.aborted) };
}

const STATUS = { sequencing: "l1", scanned_height: 899, shielded_blocks: 3 };
const BLOCK = { number: 3, height: 900, root: "r3", block_hash: "h3", txs: [{ txid: "t3", nullifiers: ["other"] }] };
const PENDING = { queued: [], queued_count: 7, in_flight: null, additional_in_flight: [], in_flight_count: 0 };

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
  const { poll, page } = mount(fetch, { cache, hash: "#first" });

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

test("a slow /pending does not hold back status and blocks, nor empty blocks show before /blocks answers", async () => {
  const api = service({ "/status": STATUS, "/blocks": [] }, path => path === "/pending" || path === "/blocks");
  const { page } = mount(api.fetch);
  await until(() => page().includes("900 DA blocks"), "status, shown while /blocks and /pending wait");
  assert.equal(page().includes("Loading…"), true, "Landed waits for /blocks");
  assert.equal(page().includes("No sigils have landed yet"), false);
  api.gate("/blocks").answer([BLOCK]);
  await until(() => page().includes("Block 3"), "the block, shown while /pending waits");
  assert.equal(page().includes("pending"), false, "the pending count is not known yet");
  api.gate("/pending").answer(PENDING);
  await until(() => page().includes("7 pending"), "the pending count once /pending answers");
});

test("a hung request times out and no longer blocks later polls", async () => {
  const api = service({ "/status": STATUS, "/blocks": [BLOCK], "/pending": PENDING }, (path, count) => path === "/pending" && count === 1);
  const { poll, page, expire } = mount(api.fetch);
  await until(() => page().includes("Block 3"), "the first poll's blocks");
  const sentBefore = api.sent.length;
  poll();
  await tick();
  assert.equal(api.sent.length, sentBefore, "a poll in flight holds the next");
  expire();
  await until(() => page().includes("did not answer"), "the timed-out poll's error");
  assert.equal(page().includes("Block 3"), true, "the timeout keeps the blocks shown");
  poll();
  await until(() => page().includes("7 pending"), "the next poll's pending count");
  assert.equal(page().includes("did not answer"), false, "a complete poll clears the error");
});

test("a failed poll keeps the status, blocks and pending already shown", async () => {
  const down = new Error("Service Unavailable");
  const answer = value => count => (count === 1 ? value : down);
  const api = service({ "/status": answer(STATUS), "/blocks": answer([BLOCK]), "/pending": answer(PENDING) });
  const { poll, page } = mount(api.fetch);
  await until(() => page().includes("7 pending") && page().includes("Block 3"), "the first poll");
  poll();
  await until(() => page().includes("did not answer (500 Service Unavailable)"), "the failed poll's error");
  assert.equal(page().includes("Block 3"), true);
  assert.equal(page().includes("Loading…"), false);
  assert.equal(page().includes("900"), true, "the status is kept");
});

test("a poll the site answers for while the explorer restarts says so, and the next one clears it", async () => {
  const restart = { ok: false, status: 503, statusText: "Service Unavailable", headers: new Headers({ "X-Maintenance": "restart" }) };
  const api = service({ "/status": STATUS, "/blocks": [BLOCK], "/pending": PENDING });
  let restarting = false;
  const fetch = (url, options) => (restarting ? Promise.resolve(restart) : api.fetch(url, options));
  const { poll, page } = mount(fetch);
  await until(() => page().includes("Block 3"), "the first poll");
  restarting = true;
  poll();
  await until(() => page().includes("The service is restarting. Back in a minute."), "the restart notice");
  assert.equal(page().includes("did not answer"), false);
  assert.equal(page().includes("Block 3"), true);
  restarting = false;
  poll();
  await until(() => !page().includes("restarting"), "the next poll");
});

test("a page restored from the back/forward cache polls afresh instead of waiting on its old request", async () => {
  const api = service({ "/status": STATUS, "/blocks": [BLOCK], "/pending": PENDING }, (path, count) => path === "/pending" && count === 1);
  const { poll, page, restore } = mount(api.fetch);
  await until(() => page().includes("Block 3"), "the first poll's blocks");
  const stale = api.gate("/pending");
  poll();
  await tick();
  assert.equal(api.sent.filter(path => path === "/status").length, 1, "the hung poll holds the timer's poll");
  restore();
  assert.equal(stale.signal.aborted, true, "the old request is abandoned");
  await until(() => page().includes("7 pending"), "the fresh poll's pending count");
  assert.equal(api.sent.filter(path => path === "/status").length, 2);
  assert.equal(page().includes("did not answer"), false, "the abandoned poll sets no error");
});

test("without AbortSignal.any a request still ends on its timeout and on a restore", async () => {
  const api = service({ "/status": STATUS, "/blocks": [BLOCK], "/pending": PENDING }, (path, count) => path === "/pending" && count <= 2);
  const { poll, page, expire, restore } = mount(api.fetch, { any: false });
  await until(() => page().includes("Block 3"), "the first poll's blocks");
  expire();
  await until(() => page().includes("did not answer"), "the timed-out poll's error");
  poll();
  await until(() => api.sent.filter(path => path === "/pending").length === 2, "the second poll");
  const stale = api.gate("/pending");
  restore();
  assert.equal(stale.signal.aborted, true, "the old request is abandoned");
  await until(() => page().includes("7 pending"), "the fresh poll's pending count");
});
