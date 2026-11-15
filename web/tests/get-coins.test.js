import { FAUCET_PROVIDERS } from "../client/src/faucet-providers.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transformSync } from "esbuild";
import { createGetCoinsAction, createFaucetActions, discoverFaucetActions, inspectFaucetPayment } from "../client/src/get-coins.js";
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

const tick = () => new Promise(resolve => setImmediate(resolve));

test("payment inspection solves its lookup challenge without submitting a payment", async ({ mock }) => {
  const calls = [], coin = "ab".repeat(32);
  const challenge = { parameters: { nonce: "status-only" } }, solution = { counter: 1 };
  let challenged = false, rejected = false, solved = 0;
  mock.method(globalThis, "fetch", async (url, options) => {
    calls.push({ url, options });
    const body = JSON.parse(options.body);
    return { ok: true, json: async () => challenged && (!body.solution || rejected)
      ? { challenge } : { payment_coins: [coin.toUpperCase(), coin] } };
  });
  // Keep compatibility with an older proxy that returns targets directly.
  assert.deepEqual(await inspectFaucetPayment("saved-request"), [coin]);
  assert.equal(calls.length, 1);
  assert.deepEqual(JSON.parse(calls[0].options.body), { request: "saved-request" });
  challenged = true;
  calls.length = 0;
  const solve = async (value) => {
    solved++;
    assert.deepEqual(value, challenge);
    return { challenge: value, solution };
  };
  assert.deepEqual(await inspectFaucetPayment("saved-request", "/welcome-status", solve), [coin]);
  assert.equal(calls.length, 2);
  assert.equal(solved, 1);
  assert.deepEqual(JSON.parse(calls[1].options.body), { request: "saved-request", challenge, solution });
  assert.ok(calls.every(call => call.url === "/welcome-status" && call.options.cache === "no-store"),
    "both requests stay on the read-only, uncached status route");
  calls.length = 0;
  await assert.rejects(inspectFaucetPayment("saved-request"), /verify.*challenge/);
  assert.equal(calls.length, 1, "an unavailable solver cannot bypass the challenge");
  rejected = true;
  calls.length = 0;
  await assert.rejects(inspectFaucetPayment("saved-request", "/welcome-status", solve), /verify.*challenge/);
  assert.equal(calls.length, 2, "a rejected proof cannot start an unbounded challenge loop");
});

test("payment inspection follows the configured welcome API prefix", async ({ mock }) => {
  const code = transformSync(readFileSync(new URL("../client/src/captcha.js", import.meta.url), "utf8"), { format: "cjs" }).code;
  const calls = [], coin = "ab".repeat(32);
  mock.method(globalThis, "fetch", async url => {
    calls.push(url);
    return { ok: true, json: async () => ({ payment_coins: [coin] }) };
  });
  for (const [captcha, status, retry] of [
    [null, "/welcome-status", null],
    ["/create", "https://wallet.test/welcome-status", "https://wallet.test/welcome-retry"],
    ["/wallet-api/create", "https://wallet.test/wallet-api/welcome-status", "https://wallet.test/wallet-api/welcome-retry"],
  ]) {
    const context = { module: { exports: {} }, URL, location: { href: "https://wallet.test/" },
      document: { getElementById: () => ({ textContent: JSON.stringify({ captcha }) }) },
      require: () => ({}),
    };
    vm.runInNewContext(code, context);
    assert.equal(context.module.exports.WELCOME_RETRY, retry);
    assert.equal(context.module.exports.WELCOME_STATUS, status);
    assert.deepEqual(await inspectFaucetPayment("saved-request", context.module.exports.WELCOME_STATUS), [coin]);
    assert.equal(calls.at(-1), status, "lookup must use the same configured API base as welcome retry");
  }
});

test("payment inspection refuses incomplete targets and unavailable legacy endpoints", async ({ mock }) => {
  for (const value of [{}, { payment_coins: [] }, { payment_coins: ["bad"] }, { payment_coins: Array(10_001).fill("ab".repeat(32)) }]) {
    mock.method(globalThis, "fetch", async () => ({ ok: true, json: async () => value }));
    await assert.rejects(inspectFaucetPayment("saved-request"), /did not identify/);
    mock.restoreAll();
  }
  mock.method(globalThis, "fetch", async () => ({ ok: false, status: 404 }));
  await assert.rejects(inspectFaucetPayment("saved-request"), /status service/);
});
function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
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
  await tick();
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

test("an accepted status keeps the action busy until its durable save finishes", async () => {
  const saving = deferred(), heard = [];
  const app = action({ submit: async request => { app.submitted.push(request); return "new"; },
    onStatus: async status => { heard.push(status); await saving.promise; } });
  let finished = false;
  const first = app.click().then(() => { finished = true; });
  await tick();
  assert.deepEqual(heard, ["new"]);
  assert.equal(finished, false);
  assert.deepEqual(app.busy, [true]);
  assert.deepEqual(app.results, [null]);
  await app.click();
  assert.equal(app.submitted.length, 1);
  saving.resolve();
  await first;
  assert.equal(app.results.at(-1).title, "Welcome payment queued");
  assert.deepEqual(app.busy, [true, false]);
});

test("an accepted status save rejection propagates without calling it a refused payment", async () => {
  const failure = new Error("Could not save the accepted request");
  const app = action({ submit: async () => "new", onStatus: async () => { throw failure; } });
  await assert.rejects(app.click(), error => error === failure);
  assert.deepEqual(app.results, [null]);
  assert.deepEqual(app.busy, [true, false]);
});

test("result callbacks finish before submission and before the guard releases", async () => {
  const clearing = deferred(), saving = deferred(), results = [], busy = [], submitted = [];
  const click = createGetCoinsAction({ request: async () => "saved", submit: async request => { submitted.push(request); return "new"; },
    onBusy: state => busy.push(state), onResult: async result => {
      results.push(result);
      await (result === null ? clearing.promise : saving.promise);
    } });
  let finished = false;
  const pending = click().then(() => { finished = true; });
  await tick();
  assert.deepEqual(submitted, []);
  assert.deepEqual(results, [null]);
  clearing.resolve();
  await tick();
  assert.deepEqual(submitted, ["saved"]);
  assert.equal(results.at(-1).title, "Welcome payment queued");
  assert.equal(finished, false);
  assert.deepEqual(busy, [true]);
  saving.resolve();
  await pending;
  assert.deepEqual(busy, [true, false]);
});

test("a failed result save rejects once and releases the guard", async () => {
  const failure = new Error("Could not save the result"), results = [];
  const app = action({ submit: async () => "new", onResult: async result => {
    results.push(result);
    if (result) throw failure;
  } });
  await assert.rejects(app.click(), error => error === failure);
  assert.equal(results.length, 2);
  assert.equal(results.at(-1).error, undefined);
  assert.deepEqual(app.busy, [true, false]);
});

test("a failed refusal-result save propagates with the busy guard released", async () => {
  const failure = new Error("Could not save the refusal");
  const app = action({ submit: async () => { throw new Error("Faucet offline"); }, onResult: async result => {
    if (result) throw failure;
  } });
  await assert.rejects(app.click(), error => error === failure);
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
      if (name.includes("faucet-providers")) return require("../client/src/faucet-providers.js");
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

test("a live ask hides actions, a queued ask keeps its guarded retry, and failures explain why", () => {
  const welcome = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  assert.deepEqual(buttons(pane({ offers: welcome, ask: { state: "asked", amount: 5 }, busy: true })), []);
  const queued = pane({ offers: welcome, ask: { state: "queued", amount: 5 }, askedAgo: "just now" });
  assert.match(queued, /Asked just now/);
  assert.deepEqual(buttons(queued), ["Retry welcome"]);
  const busy = pane({ offers: welcome, ask: { state: "queued", amount: 5 }, busy: true });
  assert.match(busy, /<button[^>]*disabled=""[^>]*>Retry welcome/);
  const failed = pane({ offers: welcome, ask: { state: "failed", note: "The faucet queue is full.", amount: 5 } });
  assert.match(failed, /Not queued: The faucet queue is full\./);
  assert.deepEqual(buttons(failed), ["Ask Faucet"]);

  const mixed = offers({ ...welcome, providers: ["github", "google"] });
  const queuedWelcome = { state: "queued", created: "welcome-time", amount: 5 };
  const failedClaim = { state: "failed", provider: "github", note: "Sign-in cancelled" };
  const openClaim = { state: "asked", provider: "google", created: "claim-time" };
  const all = pane({ offers: mixed, asks: [failedClaim, openClaim, queuedWelcome], busy: false,
    askedAgo: created => created === "welcome-time" ? "an hour ago" : "just now" });
  assert.match(all, /Not queued: Sign-in cancelled/);
  assert.match(all, /Welcome<[^>]*>.*Asked an hour ago/);
  assert.match(all, /Google<[^>]*>.*Sign-in may still be open/);
  assert.deepEqual(buttons(all), ["Ask with GitHub", "Restart with Google", "Retry welcome"],
    "each action follows its own retained ask rather than the latest failure");
  const recovering = pane({ offers: mixed, asks: [failedClaim, { ...queuedWelcome, state: "recovering" }] });
  assert.match(recovering, /Proof recovery requested/);
  assert.deepEqual(buttons(recovering), ["Ask with GitHub", "Ask with Google", "Retry recovery"]);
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
  for (const ask of [null, { state: "asked" }, { state: "interrupted" }, { state: "queued" },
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
  const providers = Object.keys(FAUCET_PROVIDERS);
  for (const provider of providers) await actions.signIn(provider);
  assert.deepEqual(destinations, providers.map(p => `/faucet/login/${p}?request=saved%2Brequest`));
  assert.deepEqual(busy, providers.flatMap(() => [true, false]));
  assert.deepEqual(buttons(pane({ offers: offers({ providers }) })), providers.map(p => `Ask with ${FAUCET_PROVIDERS[p]}`),
    "every supported sign-in has both a labelled button and a working action");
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

test("provider navigation waits for its result callback and failed saves cannot redirect", async () => {
  const saving = deferred(), busy = [], destinations = [];
  let requested = 0;
  const actions = createFaucetActions({ request: async () => { requested++; return "saved"; }, faucet: "/faucet",
    navigate: url => destinations.push(url), onBusy: value => busy.push(value), onResult: async () => saving.promise });
  const pending = actions.signIn("github");
  await tick();
  assert.equal(requested, 0);
  assert.deepEqual(destinations, []);
  assert.deepEqual(busy, [true]);
  await actions.signIn("google");
  saving.resolve();
  await pending;
  assert.deepEqual(destinations, ["/faucet/login/github?request=saved"]);
  assert.deepEqual(busy, [true, false]);

  const failure = new Error("Could not save sign-in"), failedBusy = [];
  const failed = createFaucetActions({ request: async () => { requested++; return "saved"; }, faucet: "/faucet",
    navigate: url => destinations.push(url), onBusy: value => failedBusy.push(value), onResult: async () => { throw failure; } });
  await assert.rejects(failed.signIn("github"), error => error === failure);
  assert.equal(requested, 1);
  assert.equal(destinations.length, 1);
  assert.deepEqual(failedBusy, [true, false]);
});

test("hard welcome refusals suppress that action without discarding the notice", async () => {
  const reasons = [];
  const app = action({ submit: async () => { const e = new Error("Fix network settings"); e.reason = "request"; e.permanent = true; throw e; },
    onUnavailable: reason => reasons.push(reason) });
  await app.click();
  assert.deepEqual(reasons, ["request"]);
  assert.equal(app.results.at(-1).description, "Fix network settings");
});

test("permanent refusal persistence finishes before its notice and guard release", async () => {
  const saving = deferred(), reasons = [];
  const refusal = Object.assign(new Error("Fix network settings"), { permanent: true, reason: "request" });
  const app = action({ submit: async () => { throw refusal; }, onUnavailable: async reason => { reasons.push(reason); await saving.promise; } });
  const pending = app.click();
  await tick();
  assert.deepEqual(reasons, ["request"]);
  assert.deepEqual(app.results, [null]);
  assert.deepEqual(app.busy, [true]);
  saving.resolve();
  await pending;
  assert.equal(app.results.at(-1).description, refusal.message);
  assert.deepEqual(app.busy, [true, false]);
});

test("a permanent refusal save failure still reports the refusal and propagates", async () => {
  const failure = new Error("Could not save faucet availability");
  const app = action({ submit: async () => { throw Object.assign(new Error("Fix network settings"), { permanent: true, reason: "request" }); },
    onUnavailable: async () => { throw failure; } });
  await assert.rejects(app.click(), error => error === failure);
  assert.equal(app.results.at(-1).description, "Fix network settings");
  assert.deepEqual(app.busy, [true, false]);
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
