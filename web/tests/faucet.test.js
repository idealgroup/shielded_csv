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

// Real React hooks and the shared actions/discovery, wired as the app wires
// them (main.jsx): the ask on record follows the faucet's word, and the pane
// of a picked Faucet shows it. Only the visual shell, navigation, wallet, and
// HTTP boundaries are replaced.
async function harness({ fetch = async url => response(url.endsWith("/status") ? { providers: [], welcome_amount: 5 } : { enabled: true }), submit = async () => {}, request = async () => "same-wallet" } = {}) {
  const priorFetch = globalThis.fetch;
  globalThis.fetch = fetch;
  const navigations = [];
  const context = {
    module: { exports: {} }, h: React.createElement, window, document,
    location: { search: "" }, URLSearchParams,
    require(name) {
      if (name === "react") return require("react");
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { discoverFaucetActions };
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled }) => React.createElement("button", { onClick, disabled }, children) };
      return { formatBtc: amount => `B ${amount}` };
    },
  };
  vm.runInNewContext(code, context);
  const { FaucetPane, useFaucetOffers } = context.module.exports;
  function App() {
    const offers = useFaucetOffers();
    const [ask, setAsk] = React.useState(null);
    const [busy, setBusy] = React.useState(false);
    const [actions] = React.useState(() => createFaucetActions({
      request, submit, faucet: "/faucet", navigate: url => navigations.push(url), onBusy: setBusy,
      onStatus: status => setAsk(status === "redelivering" ? null : { state: "queued" }),
      onResult: result => result?.error && setAsk({ state: "failed", note: result.description || result.title }),
    }));
    return React.createElement(FaucetPane, { offers, ask, askedAgo: "just now", welcomed: null, busy,
      onWelcome: () => { setAsk({ state: "asked" }); actions.welcome(); },
      onSignIn: provider => { setAsk({ state: "asked", provider }); actions.signIn(provider); } });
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

test("real React: a welcome-only faucet is asked once, and the ask stands until the faucet answers", async () => {
  const submitted = []; let finish;
  const app = await harness({ submit: async request => { submitted.push(request); await new Promise(resolve => { finish = resolve; }); } });
  try {
    assert.match(app.text(), /B 5/);
    await app.click("Ask Faucet");
    assert.deepEqual(submitted, ["same-wallet"]);
    assert.equal(app.button("Ask Faucet"), undefined, "an ask on its way cannot be made twice");
    assert.match(app.text(), /Asking the faucet/);
    await act(async () => { finish(); await tick(); });
    assert.match(app.text(), /Asked just now/);
    await app.online();
    assert.match(app.text(), /Asked just now/);
    assert.equal(app.button("Ask Faucet"), undefined);
  } finally { await app.close(); }
});

test("real React: optional retry capability failure preserves working sign-ins without alerts", async () => {
  const app = await harness({ fetch: async url => {
    if (!url.endsWith("/status")) throw new Error("missing retry route");
    return response({ providers: ["github", "google"] });
  } });
  try {
    assert.ok(app.button("Ask with GitHub")); assert.ok(app.button("Ask with Google"));
    assert.equal(app.button("Ask Faucet"), undefined);
    assert.doesNotMatch(app.text(), /Not queued|did not answer|Try again/);
    await app.click("Ask with GitHub");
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
    offline = true; await app.online();
    assert.ok(app.button("Ask with GitHub"));
  } finally { await app.close(); }
});

test("real React: a welcome that was not queued says why and is asked again with the same wallet request", async () => {
  const submitted = [];
  const app = await harness({ submit: async request => { submitted.push(request); if (submitted.length === 1) throw new Error("queue full"); } });
  try {
    await app.click("Ask Faucet"); assert.match(app.text(), /Not queued: queue full/);
    await app.online(); assert.match(app.text(), /Not queued: queue full/);
    await app.click("Ask Faucet");
    assert.deepEqual(submitted, ["same-wallet", "same-wallet"]);
    assert.match(app.text(), /Asked just now/);
    assert.doesNotMatch(app.text(), /queue full/);
  } finally { await app.close(); }
});

test("real React: failed sign-in is retried by choosing that provider again", async () => {
  let requests = 0;
  const app = await harness({ fetch: async url => response(url.endsWith("/status") ? { providers: ["github"] } : { enabled: false }),
    request: async () => { if (++requests === 1) throw new Error("wallet busy"); return "same-wallet"; } });
  try {
    await app.click("Ask with GitHub");
    assert.match(app.text(), /Not queued: wallet busy/);
    await app.click("Ask with GitHub");
    assert.equal(requests, 2); assert.equal(app.navigations.length, 1);
  } finally { await app.close(); }
});

test("real React: proof re-delivery leaves no ask standing and clears a failed one", async () => {
  let calls = 0;
  const app = await harness({ submit: async () => { if (++calls === 1) throw new Error("queue full"); return "redelivering"; } });
  try {
    await app.click("Ask Faucet");
    assert.match(app.text(), /Not queued/);
    await app.click("Ask Faucet");
    assert.equal(calls, 2);
    assert.doesNotMatch(app.text(), /Not queued|Asked just now|Asking/);
  } finally { await app.close(); }
});
