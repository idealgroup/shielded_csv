import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { createFaucetActions, createTokenStore, discoverFaucetActions } from "../client/src/get-coins.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/faucet.jsx", import.meta.url), "utf8"), {
  loader: "jsx", format: "cjs", jsxFactory: "h",
}).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const response = value => ({ ok: true, json: async () => value });

// Real React hooks and the parent's shared actions/discovery. Only the visual
// shell, navigation, wallet, and HTTP boundaries are replaced.
const TOKENS = { issuer: "https://faucet.test", today: 20771, token_keys: [{ day: 20771, key: "k1" }, { day: 20772, key: "k2" }] };
const walletTokens = () => ({
  owner: async () => "wallet-1",
  requests: async (issuer, provider) => `ask:${provider}`,
  finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
});

async function harness({ fetch = async url => response(url.endsWith("/status") ? { providers: [] } : { enabled: true }), submit = async () => {}, request = async () => "same-wallet", tokens = walletTokens(), search = "" } = {}) {
  const priorFetch = globalThis.fetch;
  globalThis.fetch = fetch;
  const navigations = [];
  const values = new Map();
  const kept = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value) };
  const context = {
    module: { exports: {} }, h: React.createElement, window, document,
    location: { search, pathname: "/", hash: "", assign: url => navigations.push(url) }, URLSearchParams,
    history: { replaceState() {} },
    require(name) {
      if (name === "react") return require("react");
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry", retryWelcome: submit };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { createFaucetActions, createTokenStore, discoverFaucetActions };
      if (name.includes("private-info")) return { PrivateSignInInfo: () => null };
      if (name.includes("private-prover")) return { proveSignIn: async () => { throw new Error("no prover"); }, verifySignIn: async () => false };
      if (name.includes("popover")) return { Popover: ({ open, onOpenChange, children }) => React.createElement("div", null,
        React.createElement("button", { onClick: () => onOpenChange(!open) }, "Open faucet"), open && children) };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled }) => React.createElement("button", { onClick, disabled }, children) };
      return { GetCoinsAction: props => React.createElement("button", props, "Get coins") };
    },
  };
  vm.runInNewContext(code, context);
  function App() {
    const [result, setResult] = React.useState(null);
    return React.createElement("div", null, React.createElement(context.module.exports.GetCoins, { request, tokens, store: createTokenStore({ storage: kept }), onResult: setResult }),
      result && React.createElement("p", { role: "status" }, `${result.title} ${result.description ?? ""}`));
  }
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  await act(async () => { root.render(React.createElement(React.StrictMode, null, React.createElement(App))); await tick(); });
  return {
    text: () => host.textContent,
    button: label => [...host.querySelectorAll("button")].find(b => b.textContent === label), navigations,
    async click(label) { const b = this.button(label); assert.ok(b, `button ${label}`); await act(async () => { b.click(); await tick(); }); },
    async online() { await act(async () => { window.dispatchEvent(new window.Event("online")); await tick(); }); },
    async close() { await act(async () => root.unmount()); host.remove(); globalThis.fetch = priorFetch; },
  };
}

test("real React: welcome-only Get coins submits directly and coalesces clicks", async () => {
  const submitted = []; let finish;
  const app = await harness({ submit: async request => { submitted.push(request); await new Promise(resolve => { finish = resolve; }); } });
  try {
    assert.equal(app.button("Open faucet"), undefined);
    await app.click("Get coins"); await app.click("Get coins");
    assert.deepEqual(submitted, ["same-wallet"]);
    assert.equal(app.text().includes("Requesting coins"), false);
    assert.equal(app.button("Get coins").disabled, true);
    await act(async () => { finish(); await tick(); });
    assert.match(app.text(), /Coin request accepted/);
    assert.match(app.text(), /Delivery is not confirmed/);
    await app.online();
    assert.match(app.text(), /Coin request accepted/);
  } finally { await app.close(); }
});

test("real React: optional retry capability failure preserves working sign-ins without alerts", async () => {
  const app = await harness({ fetch: async url => {
    if (!url.endsWith("/status")) throw new Error("missing retry route");
    return response({ providers: ["github", "google"], ...TOKENS });
  } });
  try {
    await app.click("Open faucet");
    assert.ok(app.button("GitHub")); assert.ok(app.button("Google"));
    assert.doesNotMatch(app.text(), /did not answer|Try again/);
    await app.click("GitHub");
    assert.match(app.navigations[0], /login\/github\?tokens=ask:github&first=20771$/);
  } finally { await app.close(); }
});

test("real React: provider refresh failure keeps known logins", async () => {
  let offline = false;
  const app = await harness({ fetch: async url => {
    if (url.endsWith("/status")) { if (offline) throw new Error("offline"); return response({ providers: ["github"] }); }
    return response({ enabled: true });
  } });
  try {
    await app.click("Open faucet");
    offline = true; await app.online();
    assert.ok(app.button("GitHub"));
    assert.equal(app.button("Get coins"), undefined, "known provider chooser must not become a direct welcome action");
  } finally { await app.close(); }
});

test("real React: failed direct welcome can be retried with the same wallet request", async () => {
  const submitted = [];
  const app = await harness({ submit: async request => { submitted.push(request); if (submitted.length === 1) throw new Error("queue full"); } });
  try {
    await app.click("Get coins"); assert.match(app.text(), /queue full/);
    await app.online(); assert.match(app.text(), /queue full/);
    await app.click("Get coins");
    assert.deepEqual(submitted, ["same-wallet", "same-wallet"]);
    assert.match(app.text(), /Coin request accepted/);
    assert.doesNotMatch(app.text(), /queue full/);
  } finally { await app.close(); }
});

test("real React: failed sign-in is retried by choosing that provider again", async () => {
  let requests = 0;
  const tokens = walletTokens();
  tokens.requests = async () => { if (++requests === 1) throw new Error("wallet busy"); return "ask:github"; };
  const app = await harness({ tokens, fetch: async (url, options) => {
    if (url.endsWith("/status")) return response({ providers: ["github"], ...TOKENS });
    if (url.endsWith("/tokens")) return { ok: false, status: 404, json: async () => ({ error: "unknown" }) };
    return response({ enabled: false });
  } });
  try {
    // The quiet restore probe was the first, failed, call.
    assert.equal(requests, 1);
    await app.click("Open faucet"); await app.click("GitHub");
    assert.equal(requests, 2); assert.equal(app.navigations.length, 1);
    tokens.requests = async () => { throw new Error("wallet busy"); };
    await app.click("GitHub");
    assert.match(app.text(), /Could not start sign-in/);
    await app.click("Open faucet"); await app.click("Open faucet");
    assert.equal(app.button("Try again"), undefined, "operation retries belong to the action, not a stale popover control");
    tokens.requests = async () => "ask:github";
    await app.click("GitHub");
    assert.equal(app.navigations.length, 2);
    assert.doesNotMatch(app.text(), /Could not start sign-in/);
  } finally { await app.close(); }
});

test("real React: back from a sign-in the coins are claimed at once, then the provider is no longer offered", async () => {
  const redeemed = [];
  const app = await harness({ search: "?faucet=issued&provider=github", fetch: async (url, options) => {
    if (url.endsWith("/status")) return response({ providers: ["github"], ...TOKENS });
    if (url.endsWith("/tokens")) return { ok: true, status: 200, json: async () => ({ start: 20771, tokens: "answer" }) };
    if (url.endsWith("/redeem")) { redeemed.push(JSON.parse(options.body)); return { ok: true, status: 200, json: async () => ({ outcome: "paid" }) }; }
    return response({ enabled: false });
  } });
  try {
    await act(async () => { await tick(); await tick(); });
    assert.deepEqual(redeemed, [{ token: "github-20771", request: "same-wallet" }]);
    assert.match(app.text(), /Coins on the way/);
    assert.equal(app.navigations.length, 0);
    await app.click("Open faucet");
    assert.equal(app.button("GitHub"), undefined);
    assert.equal(app.button("Claim coins"), undefined);
    assert.match(app.text(), /Come back tomorrow/);
  } finally { await app.close(); }
});

test("real React: a kept token is claimed from the chooser without a sign-in", async () => {
  let today = 20771; const redeemed = [];
  const app = await harness({ search: "?faucet=issued&provider=github", fetch: async (url, options) => {
    if (url.endsWith("/status")) return response({ providers: ["github"], ...TOKENS, today });
    if (url.endsWith("/tokens")) return { ok: true, status: 200, json: async () => ({ start: 20771, tokens: "answer" }) };
    if (url.endsWith("/redeem")) { redeemed.push(JSON.parse(options.body).token); return { ok: true, status: 200, json: async () => ({ outcome: "paid" }) }; }
    return response({ enabled: false });
  } });
  try {
    await act(async () => { await tick(); await tick(); });
    today = 20772; await app.online();
    await app.click("Open faucet");
    await app.click("Claim coins");
    assert.deepEqual(redeemed, ["github-20771", "github-20772"]);
    assert.equal(app.navigations.length, 0);
    assert.match(app.text(), /Coins on the way/);
  } finally { await app.close(); }
});

test("real React: proof re-delivery shows no notice and clears an earlier one", async () => {
  let calls = 0;
  const app = await harness({ submit: async () => { if (++calls === 1) throw new Error("queue full"); return "redelivering"; } });
  try {
    await app.click("Get coins");
    assert.match(app.text(), /Could not get coins/);
    await app.click("Get coins");
    assert.equal(calls, 2);
    assert.equal(document.querySelector('[role="status"]'), null, "re-delivery leaves no notice");
    assert.equal(app.button("Get coins").disabled, false);
  } finally { await app.close(); }
});
