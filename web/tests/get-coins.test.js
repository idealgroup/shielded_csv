import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transformSync } from "esbuild";
import { createGetCoinsAction, createFaucetActions, discoverFaucetActions } from "../client/src/get-coins.js";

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
      if (name.includes("captcha")) return { retryWelcome: async () => {}, WELCOME_RETRY: "/welcome-retry" };
      if (name.includes("client-wallet")) return { FAUCET: "/faucet" };
      if (name.includes("get-coins")) return { createFaucetActions, discoverFaucetActions };
      if (name.includes("popover")) return { Popover: ({ trigger, children }) => React.createElement("section", null, trigger, children) };
      if (name.includes("press-depth")) return { PressDepth: ({ children, ...props }) => React.createElement("button", props, children) };
      if (name.includes("shell")) return { GetCoinsAction: props => React.createElement("button", props, "Get coins") };
      throw new Error(`Unexpected dependency ${name}`);
    },
  };
  vm.runInNewContext(transformSync(readFileSync(new URL("../client/src/faucet.jsx", import.meta.url), "utf8"), {
    loader: "jsx", format: "cjs", jsxFactory: "h",
  }).code, context);
  return context.module.exports;
}

test("Get coins is hidden until support is discovered, and unsupported networks have no action", () => {
  const { GetCoins, GetCoinsControls } = components();
  let requests = 0;
  const html = renderToStaticMarkup(React.createElement(GetCoins, {
    request: async () => { requests++; return "saved"; }, onResult() {},
  }));
  assert.equal(requests, 0);
  assert.equal(html, "");
  assert.equal(renderToStaticMarkup(React.createElement(GetCoinsControls, { providers: [], welcome: false })), "");
});

test("welcome-only support renders a direct action without a status or retry control", () => {
  const { GetCoinsControls } = components();
  const html = renderToStaticMarkup(React.createElement(GetCoinsControls, { providers: [], welcome: true }));
  assert.equal((html.match(/<button/g) ?? []).length, 1);
  assert.match(html, />Get coins<\/button>/);
  assert.doesNotMatch(html, /Check faucet status|Retry welcome|Sign in/);
});

test("configured providers retain all three sign-in choices even without welcome support", () => {
  const { GetCoinsControls } = components();
  const html = renderToStaticMarkup(React.createElement(GetCoinsControls, { providers: ["github", "google", "x"], welcome: false }));
  for (const provider of ["GitHub", "Google", "X"]) assert.match(html, new RegExp(`>${provider}<`));
  assert.doesNotMatch(html, /Check faucet status|Retry welcome|Welcome coins/);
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
