import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transformSync } from "esbuild";
import { createGetCoinsAction, createFaucetActions, discoverFaucetActions } from "../client/src/get-coins.js";
import { faucetAskIsUncertain } from "../client/src/faucet-attempts.js";

function action(overrides = {}) {
  const results = [], busy = [], submitted = [];
  return { results, busy, submitted, click: createGetCoinsAction({
    request: async () => "saved-wallet-address",
    submit: async request => { submitted.push(request); },
    onBusy: state => busy.push(state),
    onResult: result => results.push(result),
    ...overrides,
  }) };
}

test("Get coins displays each explicit sender status and handles older servers", async () => {
  for (const [status, title] of [["new", "Welcome payment queued"], ["pending", "Welcome payment pending"], [undefined, "Coin request accepted"]]) {
    const app = action({ submit: async () => status });
    await app.click();
    assert.equal(app.results.at(-1).title, title);
    assert.doesNotMatch(app.results.at(-1).description, /If |already received your payment/);
  }
});

test("proof recovery stays silent throughout the request", async () => {
  const app = action({ submit: async () => "redelivering" });
  await app.click();
  assert.deepEqual(app.results, [null, null]);
  assert.deepEqual(app.busy, [true, false]);
});

test("rapid clicks share one submission and a later click reuses the same address", async () => {
  let finish, calls = 0;
  const app = action({ submit: async request => {
    app.submitted.push(request);
    if (++calls === 1) await new Promise(resolve => { finish = resolve; });
  } });
  const first = app.click();
  await Promise.resolve();
  await app.click();
  assert.equal(calls, 1);
  assert.deepEqual(app.results, [null], "a pending request must not show a progress popup");
  assert.deepEqual(app.busy, [true]);
  finish(); await first;
  await app.click();
  assert.deepEqual(app.submitted, ["saved-wallet-address", "saved-wallet-address"]);
});

test("failures remain visible and the same Get coins action retries the submission", async () => {
  let calls = 0;
  const app = action({ submit: async request => {
    app.submitted.push(request);
    if (++calls === 1) throw new Error("The faucet is unavailable");
  } });
  await app.click();
  assert.equal(app.results.at(-1).error, true);
  assert.equal(app.results.at(-1).description, "The faucet is unavailable");
  await app.click();
  assert.deepEqual(app.submitted, ["saved-wallet-address", "saved-wallet-address"]);
  assert.equal(app.results.at(-1).title, "Coin request accepted");
});

test("a wallet request failure is reported without submitting or leaving the action busy", async () => {
  const app = action({ request: async () => { throw new Error("Wallet is busy"); } });
  await app.click();
  assert.equal(app.submitted.length, 0);
  assert.equal(app.results.at(-1).description, "Wallet is busy");
  assert.deepEqual(app.busy, [true, false]);
});

function components() {
  const require = createRequire(import.meta.url);
  const context = { module: { exports: {} }, h: React.createElement, URLSearchParams,
    location: { search: "" },
    require(name) {
      if (name === "react") return require("react");
      if (name.includes("captcha")) return { WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { discoverFaucetActions };
      if (name.includes("faucet-attempts")) return { faucetAskIsUncertain };
      if (name.includes("press-depth")) return { PressDepth: ({ children, wrapperClassName, ...props }) => React.createElement("button", props, children) };
      if (name.includes("shell")) return { formatBtc: amount => `B ${amount}` };
      throw new Error(`Unexpected dependency ${name}`);
    },
  };
  vm.runInNewContext(transformSync(readFileSync(new URL("../client/src/faucet.jsx", import.meta.url), "utf8"), {
    loader: "jsx", format: "cjs", jsxFactory: "h",
  }).code, context);
  return context.module.exports;
}

const offers = (overrides = {}) => ({ providers: [], welcome: false, amounts: { welcome: null, claim: null }, ...overrides });
const pane = props => renderToStaticMarkup(React.createElement(components().FaucetPane, { offers: offers(), ask: null, welcomed: null, ...props }));
const buttons = html => (html.match(/<button[^>]*>[^<]*/g) ?? []).map(b => b.replace(/<button[^>]*>/, ""));

test("a faucet that offers nothing has no button, and a welcomed wallet is told so", () => {
  assert.deepEqual(buttons(pane({})), []);
  const html = pane({ welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" });
  assert.match(html, /Welcomed yesterday, nothing more to ask/);
  assert.deepEqual(buttons(html), []);
});

test("a welcome not yet paid is one Ask Faucet button with the fixed amount", () => {
  const html = pane({ offers: offers({ welcome: true, amounts: { welcome: 5, claim: null } }) });
  assert.deepEqual(buttons(html), ["Ask Faucet"]);
  assert.match(html, /B 5/);
  assert.doesNotMatch(html, /Retry welcome|Check faucet status|Sign in to claim/);
});

test("sign-ins each get a button, and a welcomed wallet can still recover its proof", () => {
  const signIns = offers({ providers: ["github", "google", "x"], welcome: true, amounts: { welcome: 5, claim: 100 } });
  assert.deepEqual(buttons(pane({ offers: signIns })), ["Ask with GitHub", "Ask with Google", "Ask with X", "Ask Faucet"]);
  const html = pane({ offers: signIns, welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" });
  assert.deepEqual(buttons(html), ["Ask with GitHub", "Ask with Google", "Ask with X", "Recover proof"]);
  assert.match(html, /B 100/);
});

test("scheduled recovery remains retryable without offering another welcome", () => {
  const welcome = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  for (const welcomed of [null, "2026-01-01T00:00:00Z"]) {
    const html = pane({ offers: welcome, ask: { state: "recovering", amount: 5 }, welcomed });
    assert.deepEqual(buttons(html), ["Retry recovery"]);
    assert.match(html, /Proof recovery requested\. Retry if the coins do not arrive\./);
    assert.doesNotMatch(html, /nothing more to ask|Not queued/);
  }
  const failed = pane({ offers: welcome, ask: { state: "failed", recovery: true, note: "The faucet is unavailable." } });
  assert.deepEqual(buttons(failed), ["Retry recovery"]);
  assert.match(failed, /Not queued: The faucet is unavailable/);
  assert.match(failed, /This does not create another coin/);
});

test("an ask on its way or queued has no button, and one that failed says why and can be asked again", () => {
  const welcome = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  for (const state of ["asked", "queued"]) assert.deepEqual(buttons(pane({ offers: welcome, ask: { state, amount: 5 }, askedAgo: "just now", busy: true })), []);
  assert.match(pane({ offers: welcome, ask: { state: "queued", amount: 5 }, askedAgo: "just now" }), /Asked just now/);
  const failed = pane({ offers: welcome, ask: { state: "failed", note: "The faucet queue is full.", amount: 5 } });
  assert.match(failed, /Not queued: The faucet queue is full\./);
  assert.deepEqual(buttons(failed), ["Ask Faucet"]);
});

test("uncertain asks have explicit retry or restart while active submissions remain protected", () => {
  const supported = offers({ welcome: true, providers: ["github"] });
  for (const state of ["asked", "interrupted"]) {
    const html = pane({ offers: supported, ask: { state, provider: null }, busy: false });
    assert.deepEqual(buttons(html), ["Ask with GitHub", "Retry welcome"]);
    assert.match(html, /Welcome submission may have been interrupted\. Retry checks the same request\./);
    assert.doesNotMatch(html, /Not queued/);
  }
  const signIn = pane({ offers: supported, ask: { state: "asked", provider: "github" }, busy: false });
  assert.deepEqual(buttons(signIn), ["Restart with GitHub", "Ask Faucet"]);
  assert.match(signIn, /Sign-in may still be open in another tab/);
  for (const provider of [null, "github"]) {
    assert.deepEqual(buttons(pane({ offers: supported, ask: { state: "asked", provider }, busy: true })), []);
  }
});

test("a notice is visible without an ask row and distinguishes failures from payment status", () => {
  const failed = pane({ notice: { error: true, title: "Could not ask Faucet", description: "Free browser storage and retry." } });
  assert.match(failed, /role="alert"/);
  assert.match(failed, /Could not ask Faucet/);
  assert.match(failed, /Free browser storage and retry\./);
  const accepted = pane({ notice: { error: false, title: "Faucet payment on the way", description: "The payment shows in Activity when it arrives." } });
  assert.match(accepted, /role="status"/);
  assert.doesNotMatch(accepted, /role="alert"/);
  assert.match(accepted, /Faucet payment on the way/);
});

test("a browser without coordination offers neither initial requests nor retries", () => {
  const supported = offers({ welcome: true, providers: ["github"] });
  for (const ask of [null, { state: "asked" }, { state: "interrupted" },
    { state: "failed" }, { state: "recovering" }, { state: "asked", provider: "github" }]) {
    const html = pane({ offers: supported, ask, busy: false, coordinationAvailable: false });
    assert.deepEqual(buttons(html), []);
    assert.match(html, /Use HTTPS and an up-to-date browser/);
    assert.doesNotMatch(html, /may have been interrupted|Sign-in may still be open/);
  }
});

test("the faucet's row leads while it has something to pay and says what", () => {
  const { faucetLine, faucetPays } = components();
  const welcome = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  assert.equal(faucetPays({ offers: welcome, welcomed: null }), true);
  assert.equal(faucetLine({ offers: welcome, welcomed: null }), "Pays B 5 to each new wallet");
  assert.equal(faucetPays({ offers: welcome, welcomed: "2026-01-01T00:00:00Z" }), false);
  assert.equal(faucetLine({ offers: welcome, welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" }), "Welcomed yesterday");
  const signIns = offers({ providers: ["github"], amounts: { welcome: null, claim: 100 } });
  assert.equal(faucetPays({ offers: signIns, welcomed: "2026-01-01T00:00:00Z" }), true);
  assert.equal(faucetLine({ offers: signIns, welcomed: "2026-01-01T00:00:00Z" }), "Pays B 100 a day to each sign-in");
  assert.equal(faucetPays({ offers: offers(), welcomed: null }), false);
});

test("an accepted welcome reports the faucet's own status, and a failure none", async () => {
  for (const status of ["new", "pending", "redelivering", undefined]) {
    const heard = [];
    await createGetCoinsAction({ request: async () => "saved", submit: async () => status, onBusy() {}, onResult() {}, onStatus: value => heard.push(value) })();
    assert.deepEqual(heard, [status]);
  }
  const heard = [];
  await createGetCoinsAction({ request: async () => "saved", submit: async () => { throw new Error("offline"); }, onBusy() {}, onResult() {}, onStatus: value => heard.push(value) })();
  assert.deepEqual(heard, []);
});

test("provider sign-in reuses the saved wallet request and redirects to the chosen provider", async () => {
  const destinations = [], results = [], busy = [];
  const actions = createFaucetActions({ request: async () => "saved+request", faucet: "/faucet/",
    navigate: url => destinations.push(url), onResult: value => results.push(value), onBusy: value => busy.push(value) });
  for (const provider of ["github", "google", "x"]) await actions.signIn(provider);
  assert.deepEqual(destinations, ["github", "google", "x"].map(p => `/faucet/login/${p}?request=saved%2Brequest`));
  assert.deepEqual(busy, [true, false, true, false, true, false]);
  assert.equal(results.at(-1).title, "Opening sign-in…");
});

test("a provider request failure can retry sign-in and cannot leave the controls busy", async () => {
  let calls = 0; const destinations = [], results = [], busy = [];
  const actions = createFaucetActions({ request: async () => { if (++calls === 1) throw new Error("Wallet busy"); return "saved"; },
    faucet: "/faucet", navigate: url => destinations.push(url), onResult: value => results.push(value), onBusy: value => busy.push(value) });
  await actions.signIn("github");
  assert.equal(results.at(-1).title, "Could not start sign-in");
  await actions.signIn("github");
  assert.deepEqual(destinations, ["/faucet/login/github?request=saved"]);
  assert.equal(busy.at(-1), false);
});

test("hard welcome refusals suppress that action without discarding the notice", async () => {
  const reasons = [];
  const app = action({ submit: async () => { const e = new Error("Fix network settings"); e.reason = "request"; e.permanent = true; throw e; },
    onUnavailable: reason => reasons.push(reason) });
  await app.click();
  assert.deepEqual(reasons, ["request"]);
  assert.equal(app.results.at(-1).description, "Fix network settings");
});

async function discover({ retry = "/welcome-retry", status = { providers: [] }, enabled = true } = {}) {
  const calls = [], result = {};
  globalThis.fetch = async url => {
    calls.push(url);
    return { ok: true, json: async () => url.endsWith("/status") ? status : { enabled } };
  };
  await discoverFaucetActions({ faucet: "/faucet", retry, onProviders: value => { result.providers = value; }, onWelcome: value => { result.welcome = value; } });
  return { calls, ...result };
}

test("the faucet's amounts are reported where it states them", async () => {
  const amounts = [];
  globalThis.fetch = async url => ({ ok: true, json: async () => url.endsWith("/status") ? { providers: [], amount: 100, welcome_amount: 5 } : { enabled: true } });
  await discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry", onProviders() {}, onWelcome() {}, onAmounts: value => amounts.push(value) });
  globalThis.fetch = async url => ({ ok: true, json: async () => url.endsWith("/status") ? { providers: [], welcome_amount: null } : { enabled: true } });
  await discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry", onProviders() {}, onWelcome() {}, onAmounts: value => amounts.push(value) });
  assert.deepEqual(amounts, [{ welcome: 5, claim: 100 }, { welcome: null, claim: null }]);
});

test("no captcha hides welcome but preserves configured provider claims", async () => {
  const result = await discover({ retry: null, status: { providers: ["github", "google", "x"] } });
  assert.deepEqual(result.calls, ["/faucet/status"]);
  assert.equal(result.welcome, false);
  assert.deepEqual(result.providers, ["github", "google", "x"]);
});

test("a server without FAUCET_WELCOME_URL hides its otherwise configured welcome action", async () => {
  const result = await discover({ enabled: false });
  assert.equal(result.welcome, false);
  assert.deepEqual(result.providers, []);
});

test("a funded or empty faucet can both support idempotent recovery", async () => {
  const result = await discover({ status: { balance: 0, welcome_available: false, providers: [] } });
  assert.equal(result.welcome, true);
});

test("a stalled retry-capability check does not delay configured login providers", async () => {
  let finish; const result = {};
  globalThis.fetch = async url => url.endsWith("/status")
    ? { ok: true, json: async () => ({ providers: ["github"] }) }
    : new Promise(resolve => { finish = resolve; });
  const pending = discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry",
    onProviders: value => { result.providers = value; }, onWelcome: value => { result.welcome = value; } });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(result.providers, ["github"]);
  finish({ ok: true, json: async () => ({ enabled: false }) }); await pending;
  assert.equal(result.welcome, false);
});

test("a status failure still permits a supported welcome action", async () => {
  const result = {};
  globalThis.fetch = async url => {
    if (url.endsWith("/status")) throw new Error("offline status");
    return { ok: true, json: async () => ({ enabled: true }) };
  };
  await discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry",
    onProviders: value => { result.providers = value; }, onWelcome: value => { result.welcome = value; } });
  assert.deepEqual(result.providers, []);
  assert.equal(result.welcome, true);
});

test("a failed provider refresh does not discard previously discovered logins", async () => {
  const shown = { providers: ["github"], failed: false };
  globalThis.fetch = async () => { throw new Error("offline"); };
  await discoverFaucetActions({ faucet: "/faucet", retry: null,
    onProviders: value => { shown.providers = value; },
    onProvidersError: () => { shown.failed = true; }, onWelcome() {} });
  assert.deepEqual(shown.providers, ["github"]);
  assert.equal(shown.failed, true);
});
