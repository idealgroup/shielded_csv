import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { createFaucetActions, discoverFaucetActions } from "../client/src/get-coins.js";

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
async function harness({ fetch = async url => response(url.endsWith("/status") ? { providers: [] } : { enabled: true }), submit = async () => {}, request = async () => "same-wallet" } = {}) {
  const priorFetch = globalThis.fetch;
  globalThis.fetch = fetch;
  const navigations = [];
  const context = {
    module: { exports: {} }, h: React.createElement, window, document,
    location: { search: "", assign: url => navigations.push(url) }, URLSearchParams,
    require(name) {
      if (name === "react") return require("react");
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry", retryWelcome: submit };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { createFaucetActions, discoverFaucetActions };
      if (name.includes("popover")) return { Popover: ({ open, onOpenChange, children }) => React.createElement("div", null,
        React.createElement("button", { onClick: () => onOpenChange(!open) }, "Open faucet"), open && children) };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled }) => React.createElement("button", { onClick, disabled }, children) };
      return { GetCoinsAction: props => React.createElement("button", props, "Get coins") };
    },
  };
  vm.runInNewContext(code, context);
  function App() {
    const [result, setResult] = React.useState(null);
    return React.createElement("div", null, React.createElement(context.module.exports.GetCoins, { request, onResult: setResult }),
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
    return response({ providers: ["github", "google"] });
  } });
  try {
    await app.click("Open faucet");
    assert.ok(app.button("GitHub")); assert.ok(app.button("Google"));
    assert.doesNotMatch(app.text(), /did not answer|Try again/);
    await app.click("GitHub");
    assert.match(app.navigations[0], /login\/github\?request=same-wallet/);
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
  const app = await harness({ fetch: async url => response(url.endsWith("/status") ? { providers: ["github"] } : { enabled: false }),
    request: async () => { if (++requests === 1) throw new Error("wallet busy"); return "same-wallet"; } });
  try {
    await app.click("Open faucet"); await app.click("GitHub");
    assert.match(app.text(), /Could not start sign-in/);
    await app.click("Open faucet"); await app.click("Open faucet");
    assert.equal(app.button("Try again"), undefined, "operation retries belong to the action, not a stale popover control");
    await app.click("GitHub");
    assert.equal(requests, 2); assert.equal(app.navigations.length, 1);
    assert.doesNotMatch(app.text(), /Could not start sign-in/);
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
