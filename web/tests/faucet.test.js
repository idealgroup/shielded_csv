import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { createFaucetActions, createTokenStore, dailyClaimsOff, discoverFaucetActions } from "../client/src/get-coins.js";
import { faucetAskIsUncertain } from "../client/src/faucet-attempts.js";
import * as faucetAsks from "../client/src/faucet-asks.js";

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

// Pane behavior with real React hooks and the shared actions/discovery.
// The app's persisted ask lifecycle is exercised separately in faucet-asks.test.js.
// A faucet with claim tokens, and a wallet whose token requests and tokens
// are plain strings naming what they were made for.
const TOKENS = { issuer: "https://faucet.test", today: 20771, campaign: { start: 20771, days: 2 },
  token_keys: [{ day: 0, key: "k0" }, { day: 20772, key: "k2" }] };
const walletTokens = () => ({
  owner: async () => "wallet-1",
  requests: async (issuer, provider) => `ask:${provider}`,
  finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
});

async function harness({ fetch = async url => response(url.endsWith("/status") ? { providers: [], welcome_amount: 5 } : { enabled: true }), submit = async () => {}, request = async () => "same-wallet", tokens = walletTokens(), claims = undefined, initialAsk = null, notice = null } = {}) {
  const priorFetch = globalThis.fetch;
  globalThis.fetch = fetch;
  const navigations = [];
  let currentOffers;
  const values = new Map();
  const kept = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value) };
  const context = {
    module: { exports: {} }, h: React.createElement, window, document,
    URLSearchParams,
    require(name) {
      if (name === "react") return require("react");
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { dailyClaimsOff, discoverFaucetActions };
      if (name.includes("faucet-providers")) return require("../client/src/faucet-providers.js");
      if (name.includes("faucet-attempts")) return { faucetAskIsUncertain };
      if (name.includes("faucet-asks")) return faucetAsks;
      if (name.includes("press-depth")) return { PressDepth: ({ children, onClick, disabled }) => React.createElement("button", { onClick, disabled }, children) };
      return { formatBtc: amount => `B ${amount}` };
    },
  };
  vm.runInNewContext(code, context);
  const { FaucetPane, useFaucetOffers } = context.module.exports;
  function App() {
    const offers = useFaucetOffers("/faucet", "/welcome-retry");
    currentOffers = offers;
    const [ask, setAsk] = React.useState(initialAsk);
    const [busy, setBusy] = React.useState(false);
    const [actions] = React.useState(() => createFaucetActions({
      request, submit, faucet: "/faucet", navigate: url => navigations.push(url), onBusy: setBusy,
      tokens, store: createTokenStore({ storage: kept }),
      onStatus: status => setAsk({ state: status === "redelivering" ? "recovering" : "queued" }),
      onResult: result => result?.error && setAsk({ state: "failed", note: result.description || result.title }),
      onUnavailable: offers.onUnavailable,
    }));
    return React.createElement(FaucetPane, { offers, ask, askedAgo: "just now", welcomed: null, busy, notice, claims,
      onClaim: () => { setAsk({ state: "asked", provider: "github", claim: true }); actions.claim("github"); },
      onWelcome: () => { setAsk({ state: "asked" }); actions.welcome(); },
      onSignIn: provider => { setAsk({ state: "asked", provider }); actions.signIn(provider); } });
  }
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  await act(async () => { root.render(React.createElement(React.StrictMode, null, React.createElement(App))); await tick(); });
  return {
    text: () => host.textContent,
    // A button that can be pressed; `greyed` finds one that is shown but cannot.
    button: label => [...host.querySelectorAll("button")].find(b => b.textContent === label && !b.disabled),
    greyed: label => [...host.querySelectorAll("button")].find(b => b.textContent === label && b.disabled), navigations,
    async click(label) { const b = this.button(label); assert.ok(b, `button ${label}`); await act(async () => { b.click(); await tick(); }); },
    async online() { await act(async () => { window.dispatchEvent(new window.Event("online")); await tick(); }); },
    async unavailable(reason) { await act(async () => { currentOffers.onUnavailable(reason); await tick(); }); },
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
    assert.ok(app.button("Retry welcome"), "an admitted welcome remains retryable after submission finishes");
  } finally { await app.close(); }
});

test("real React: optional retry capability failure preserves working sign-ins without alerts", async () => {
  const app = await harness({ fetch: async url => {
    if (!url.endsWith("/status")) throw new Error("missing retry route");
    return response({ providers: ["github", "x"], ...TOKENS });
  } });
  try {
    assert.ok(app.button("Ask with GitHub")); assert.ok(app.button("Ask with X"));
    assert.equal(app.button("Ask Faucet"), undefined);
    assert.doesNotMatch(app.text(), /Not queued|did not answer|Try again/);
    await app.click("Ask with GitHub");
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
  const tokens = walletTokens();
  tokens.requests = async () => { if (++requests === 1) throw new Error("wallet busy"); return "ask:github"; };
  const app = await harness({ tokens, fetch: async url => response(url.endsWith("/status") ? { providers: ["github"], ...TOKENS } : { enabled: false }) });
  try {
    await app.click("Ask with GitHub");
    assert.match(app.text(), /Not queued: wallet busy/);
    await app.click("Ask with GitHub");
    assert.equal(requests, 2); assert.equal(app.navigations.length, 1);
  } finally { await app.close(); }
});

test("real React: proof re-delivery clears the error and keeps recovery retryable", async () => {
  let calls = 0;
  const app = await harness({ submit: async () => { if (++calls === 1) throw new Error("queue full"); return "redelivering"; } });
  try {
    await app.click("Ask Faucet");
    assert.match(app.text(), /Not queued/);
    await app.click("Ask Faucet");
    assert.equal(calls, 2);
    assert.doesNotMatch(app.text(), /Not queued|Asked just now|Asking/);
    assert.match(app.text(), /Proof recovery requested/);
    await app.click("Retry recovery");
    assert.equal(calls, 3, "a recovery that stops can be requested again");
    assert.ok(app.button("Retry recovery"));
  } finally { await app.close(); }
});

test("real React: permanent welcome refusals hide the welcome until capabilities are checked again", async () => {
  for (const reason of ["disabled", "request"]) {
    const app = await harness({
      fetch: async url => response(url.endsWith("/status") ? { providers: ["github", "x"], ...TOKENS } : { enabled: true }),
      submit: async () => {
        const error = new Error("Fix the welcome configuration");
        error.permanent = true;
        error.reason = reason;
        throw error;
      },
    });
    try {
      await app.click("Ask Faucet");
      assert.equal(app.button("Ask Faucet"), undefined);
      assert.ok(app.button("Ask with GitHub"));
      assert.ok(app.button("Ask with X"));
      assert.match(app.text(), /Not queued: Fix the welcome configuration/);
      await app.online();
      assert.ok(app.button("Ask Faucet"), "a fresh capability check can restore the welcome action");
      assert.match(app.text(), /Not queued: Fix the welcome configuration/, "rechecking does not discard the refusal");
    } finally { await app.close(); }
  }
});

test("real React: a capability check started before a permanent refusal cannot re-enable the welcome", async () => {
  const pending = [];
  let delayed = true;
  const app = await harness({ fetch: async url => {
    if (url.endsWith("/status")) return response({ providers: ["github"] });
    if (delayed) return new Promise(resolve => pending.push(resolve));
    return response({ enabled: true });
  } });
  try {
    assert.ok(pending.length);
    await app.unavailable("request");
    await act(async () => { for (const finish of pending) finish(response({ enabled: true })); await tick(); });
    assert.equal(app.button("Ask Faucet"), undefined, "the old response must not undo the hard refusal");
    assert.ok(app.button("Ask with GitHub"));
    delayed = false;
    await app.online();
    assert.ok(app.button("Ask Faucet"));
  } finally { await app.close(); }
});

test("real React: temporary welcome failures do not suppress the supported action", async () => {
  const app = await harness();
  try {
    await app.unavailable("unavailable");
    assert.ok(app.button("Ask Faucet"));
  } finally { await app.close(); }
});

test("real React: with today's token kept the pane offers a claim, and only the sign-ins not yet used", async () => {
  const fetch = async url => response(url.endsWith("/status") ? { providers: ["github", "x"], amount: 100, ...TOKENS } : { enabled: false });
  const ready = await harness({ fetch, claims: { claimable: true, provider: "x", signable: ["github"] } });
  try {
    assert.match(ready.text(), /Today's coins are ready/);
    assert.ok(ready.button("Claim today's X coins"));
    assert.ok(ready.button("Ask with GitHub"));
    assert.equal(ready.button("Ask with X"), undefined);
  } finally { await ready.close(); }
  const done = await harness({ fetch, claims: { claimable: false, enrolled: true, signable: [] } });
  try {
    assert.match(done.text(), /Today's coins are claimed\. Come back tomorrow/);
    assert.doesNotMatch(done.text(), /Claim today's/);
    assert.equal(done.button("Ask with GitHub"), undefined);
  } finally { await done.close(); }
  // No sign-in for this campaign and none on offer: the faucet is closed.
  const closed = await harness({ fetch, claims: { claimable: false, enrolled: false, signable: [] } });
  try {
    assert.match(closed.text(), /not taking sign-ins now/);
    assert.equal(closed.button("Ask with GitHub"), undefined);
  } finally { await closed.close(); }
  // Before the kept tokens are read, every sign-in the faucet has.
  const unknown = await harness({ fetch });
  try {
    for (const label of ["Ask with GitHub", "Ask with X"]) assert.ok(unknown.button(label), label);
  } finally { await unknown.close(); }
});

test("real React: an abandoned sign-in can be explicitly restarted without claiming it failed", async () => {
  const app = await harness({ fetch: async url => response(url.endsWith("/status") ? { providers: ["github"], ...TOKENS } : { enabled: true }),
    initialAsk: { state: "asked", provider: "github" } });
  try {
    assert.match(app.text(), /Your GitHub sign-in didn't finish\. Ask again to continue\./);
    assert.doesNotMatch(app.text(), /Not queued/);
    await app.click("Ask with GitHub");
    assert.equal(app.navigations.length, 1);
  } finally { await app.close(); }
});

test("real React: a sign-in failure before an ask is recorded remains visible on Request", async () => {
  const app = await harness({
    fetch: async url => response(url.endsWith("/status") ? { providers: ["github"], ...TOKENS } : { enabled: false }),
    notice: { error: true, title: "Could not ask Faucet", description: "Could not load this wallet's transfers" },
  });
  try {
    assert.match(app.text(), /Could not ask Faucet/);
    assert.match(app.text(), /Could not load this wallet's transfers/);
    assert.doesNotMatch(app.text(), /Not queued|Asking the faucet/);
    assert.ok(app.button("Ask with GitHub"));
  } finally { await app.close(); }
});


test("real React: a persisted queued sign-in keeps providers available for a later claim", async () => {
  const app = await harness({ initialAsk: { state: "queued", provider: "github", request: "same-wallet" },
    fetch: async url => response(url.endsWith("/status") ? { providers: ["github", "x"], ...TOKENS } : { enabled: false }) });
  try {
    assert.match(app.text(), /Asked just now/);
    assert.doesNotMatch(app.text(), /Not queued|didn't finish/);
    assert.ok(app.button("Ask with GitHub"));
    assert.ok(app.button("Ask with X"));
    await app.click("Ask with GitHub");
    assert.match(app.navigations[0], /login\/github\?tokens=ask:github&first=20771$/);
  } finally { await app.close(); }
});

// The module as the faucet page loads it, with no address to read at load:
// the page reads its own callback with `readFaucetOutcome`.
function outcomeReader() {
  const context = {
    module: { exports: {} }, URL, URLSearchParams,
    require(name) {
      if (name === "react") return React;
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { dailyClaimsOff, discoverFaucetActions };
      if (name.includes("faucet-attempts")) return { faucetAskIsUncertain };
      if (name.includes("faucet-asks")) return faucetAsks;
      if (name.includes("press-depth")) return { PressDepth() {} };
      return { formatBtc: value => String(value) };
    },
  };
  vm.runInNewContext(code, context);
  return context.module.exports.readFaucetOutcome;
}

test("reading a callback finds its outcome among other parameters, and none without one", () => {
  const readFaucetOutcome = outcomeReader();
  // The sign-in went through: its ask goes on to fetch its tokens.
  assert.deepEqual({ ...readFaucetOutcome("?keep=1&faucet=issued&provider=github") }, { state: "asked", note: "", step: "claiming", resume: "github" });
  assert.equal(readFaucetOutcome("?keep=1&next=123"), null);
});

test("an account turned away for too little activity is told so, with no thresholds", () => {
  const readFaucetOutcome = outcomeReader();
  assert.deepEqual({ ...readFaucetOutcome("?faucet=inactive") }, {
    state: "failed",
    note: "This account has too little activity to join. Sign in with an account you actively use",
    refused: true,
  });
  // An outcome the page does not know reads as a failed sign-in.
  assert.equal(readFaucetOutcome("?faucet=unknown").note, "The sign-in failed");
});

test("an account that joined an earlier campaign is told this one is for new accounts", () => {
  assert.deepEqual({ ...outcomeReader()("?faucet=enrolled_before") }, {
    state: "failed",
    note: "This account already joined an earlier campaign, and this one is for new accounts only",
    refused: true,
  });
});

test("a GitHub account turned away for too little activity is told what counts", () => {
  const readFaucetOutcome = outcomeReader();
  const github = "This GitHub account shows too little public activity: the faucet counts repositories, issues, "
    + "pull requests and reviews, not commits, overall and in the year before its cutoff date. "
    + "Sign in with an account you actively use";
  assert.deepEqual({ ...readFaucetOutcome("?faucet=inactive&provider=github") }, {
    state: "failed",
    note: github,
    refused: true,
  });
  // X, or no provider (a faucet released before it said), keeps X's text.
  const x = "This account has too little activity to join. Sign in with an account you actively use";
  assert.equal(readFaucetOutcome("?faucet=inactive&provider=x").note, x);
  assert.equal(readFaucetOutcome("?faucet=inactive").note, x);
});
