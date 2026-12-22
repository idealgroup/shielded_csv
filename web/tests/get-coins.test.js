import { FAUCET_PROVIDERS } from "../client/src/faucet-providers.js";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transformSync } from "esbuild";
import { createGetCoinsAction, createFaucetActions, createTokenStore, dailyClaimsOff, discoverFaucetActions, inspectFaucetPayment, readFaucetStatus, windowOf } from "../client/src/get-coins.js";
import { faucetAskIsUncertain } from "../client/src/faucet-attempts.js";
import * as faucetAsks from "../client/src/faucet-asks.js";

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

test("a lookup told the server is busy waits the time it names and asks again", async ({ mock }) => {
  const coin = "cd".repeat(32);
  let asked = 0;
  mock.method(globalThis, "fetch", async () => {
    asked++;
    return asked === 1
      ? { ok: false, status: 429, json: async () => ({ error: "busy", retry_after: 1 }) }
      : { ok: true, status: 200, json: async () => ({ payment_coins: [coin] }) };
  });
  const started = performance.now();
  assert.deepEqual(await inspectFaucetPayment("saved-request"), [coin]);
  assert.equal(asked, 2);
  assert.ok(performance.now() - started >= 990, "it waited the second it was told");
  // Busy without end gives up rather than asking forever.
  asked = 0;
  mock.method(globalThis, "setTimeout", (resolve) => resolve());
  mock.method(globalThis, "fetch", async () => {
    asked++;
    return { ok: false, status: 429, json: async () => ({ error: "busy", retry_after: 1 }) };
  });
  await assert.rejects(inspectFaucetPayment("saved-request"), /Could not check/);
  assert.equal(asked, 11);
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

test("a status read says whether the welcome is queued, only as the faucet says it", async ({ mock }) => {
  const coin = "ab".repeat(32);
  for (const [value, expected] of [
    [{ payment_coins: [], queued: true }, { payment_coins: [], queued: true }],
    [{ payment_coins: [coin.toUpperCase()], queued: false }, { payment_coins: [coin], queued: false }],
    // An older faucet says nothing of the queue; anything not a boolean is dropped.
    [{ payment_coins: [] }, { payment_coins: [] }],
    [{ payment_coins: [], queued: 1 }, { payment_coins: [] }],
    [{ queued: "true", payment_coins: ["bad"] }, {}],
  ]) {
    mock.method(globalThis, "fetch", async () => ({ ok: true, json: async () => value }));
    assert.deepEqual(await readFaucetStatus("saved-request"), expected);
    mock.restoreAll();
  }
  mock.method(globalThis, "fetch", async () => ({ ok: false, status: 503 }));
  await assert.rejects(readFaucetStatus("saved-request"), /status service/);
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
      if (name.includes("get-coins")) return { dailyClaimsOff, discoverFaucetActions };
      if (name.includes("faucet-providers")) return require("../client/src/faucet-providers.js");
      if (name.includes("faucet-attempts")) return { faucetAskIsUncertain };
      if (name.includes("faucet-asks")) return faucetAsks;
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
// The buttons that can be pressed, and every button with the greyed-out ones.
const allButtons = html => (html.match(/<button[^>]*>[^<]*/g) ?? []).map(b => ({ label: b.replace(/<button[^>]*>/, "").replaceAll("&#x27;", "'"), off: /<button[^>]*\sdisabled/.test(b) }));
const buttons = html => allButtons(html).filter(b => !b.off).map(b => b.label);
// What the view said before each sign-in had a button of its own.
const summary = ({ tokens, covered, renew, daily, ...rest }) => rest;
const greyed = html => allButtons(html).filter(b => b.off).map(b => b.label);

test("every sign-in keeps its button, greyed out when there is nothing to press it for", () => {
  const both = offers({ providers: ["github", "x"], amounts: { welcome: null, claim: 230, first: 800 } });
  const view = extra => ({ claimable: false, first: false, provider: null, enrolled: true, signable: [], tokens: {}, covered: [], ...extra });
  // Both sign-ins have coins: each has its own Claim.
  const two = pane({ offers: both, claims: view({ claimable: true, provider: "github", tokens: { github: "day", x: "first" }, covered: ["github", "x"] }) });
  assert.deepEqual(buttons(two), ["Claim today's GitHub coins", "Claim today's X coins"]);
  assert.deepEqual(greyed(two), []);
  // One claimed already today, the other still to claim.
  const one = pane({ offers: both, claims: view({ claimable: true, provider: "x", tokens: { x: "day" }, covered: ["github", "x"] }) });
  assert.deepEqual(buttons(one), ["Claim today's X coins"]);
  assert.deepEqual(greyed(one), ["GitHub coins claimed today"]);
  // One used, the other open to sign in with.
  const mixed = pane({ offers: both, claims: view({ signable: ["x"], covered: ["github"] }) });
  assert.deepEqual(buttons(mixed), ["Ask with X"]);
  assert.deepEqual(greyed(mixed), ["GitHub coins claimed today"]);
  // The faucet is not taking sign-ins: the buttons stay, and cannot be pressed.
  const closed = pane({ offers: both, claims: view({ enrolled: false }) });
  assert.deepEqual(buttons(closed), []);
  assert.deepEqual(greyed(closed), ["Ask with GitHub", "Ask with X"]);
  // A wallet the faucet has welcomed keeps the welcome's button, greyed out.
  const welcomed = pane({ offers: offers({ welcome: true, providers: ["github"], amounts: { welcome: 5, claim: 230 } }), welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" });
  assert.deepEqual(buttons(welcomed), ["Ask with GitHub"]);
  assert.deepEqual(greyed(welcomed), ["Welcome coins claimed"]);
});

test("with daily claims off the pane offers no day's claim and says the faucet pays once", () => {
  const status = { ...STATUS, daily_claims: false };
  const off = offers({ providers: ["github", "x"], amounts: { welcome: null, claim: null, first: 800 }, status });
  const view = extra => ({ claimable: false, first: false, provider: null, enrolled: true, signable: [], tokens: {}, covered: [], daily: false, ...extra });
  // Both sign-ins used, a day's token kept: nothing to claim, and no
  // "come back tomorrow".
  const claimed = pane({ offers: off, claims: view({ covered: ["github", "x"] }) });
  assert.deepEqual(buttons(claimed), []);
  assert.deepEqual(greyed(claimed), ["GitHub coins claimed", "X coins claimed"]);
  assert.match(claimed, /This wallet&#x27;s coins are claimed. The faucet is not paying daily coins now./);
  assert.doesNotMatch(claimed, /tomorrow/);
  // A sign-in left: the faucet pays each account once.
  const signIn = pane({ offers: off, claims: view({ signable: ["x"], covered: ["github"] }) });
  assert.deepEqual(buttons(signIn), ["Ask with X"]);
  assert.match(signIn, /Sign in to ask: the faucet pays each account once\./);
  assert.match(signIn, /B 800/);
  // Before the kept tokens are read, the status says the same.
  assert.match(pane({ offers: off }), /Sign in to ask: the faucet pays each account once\./);
  // A first token kept.
  const first = pane({ offers: off, claims: view({ claimable: true, first: true, provider: "github", tokens: { github: "first" }, covered: ["github"] }) });
  assert.deepEqual(buttons(first), ["Claim today's GitHub coins"]);
  assert.match(first, /Your coins are ready. No sign-in needed./);
  assert.match(first, /B 800/);
});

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

test("sign-ins each get a button, and a welcomed wallet has no button to recover a proof", () => {
  const signIns = offers({ providers: ["github", "x"], welcome: true, amounts: { welcome: 5, claim: 100 } });
  assert.deepEqual(buttons(pane({ offers: signIns })), ["Ask with GitHub", "Ask with X", "Ask Faucet"]);
  const html = pane({ offers: signIns, welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" });
  assert.deepEqual(buttons(html), ["Ask with GitHub", "Ask with X"]);
  assert.match(html, /B 100/);
  // With nothing else to ask, a welcomed wallet's pane has no button at all.
  const welcomeOnly = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  const done = pane({ offers: welcomeOnly, welcomed: "2026-01-01T00:00:00Z", welcomedAgo: "yesterday" });
  assert.deepEqual(buttons(done), []);
  assert.match(done, /Welcomed yesterday, nothing more to ask/);
  // A recovery under way, or one the wallet began by itself, can be retried.
  const recovering = pane({ offers: welcomeOnly, welcomed: "2026-01-01T00:00:00Z", ask: { state: "recovering", amount: 5, auto: true } });
  assert.deepEqual(buttons(recovering), ["Retry recovery"]);
  assert.match(recovering, /had not arrived, so its proof was asked for again/);
  // So can a recovery that failed, and a failed first ask can be asked again.
  const failed = pane({ offers: welcomeOnly, welcomed: "2026-01-01T00:00:00Z", ask: { state: "failed", recovery: true, amount: 5 } });
  assert.deepEqual(buttons(failed), ["Retry recovery"]);
  assert.deepEqual(buttons(pane({ offers: welcomeOnly, ask: { state: "failed", amount: 5 } })), ["Ask Faucet"]);
});

test("a queued ask whose payment has not arrived says so", () => {
  const welcomeOnly = offers({ welcome: true, amounts: { welcome: 5, claim: null } });
  const fresh = pane({ offers: welcomeOnly, askedAgo: "just now", ask: { state: "queued", amount: 5, created: new Date().toISOString() } });
  assert.match(fresh, /Its payment may still arrive/);
  assert.doesNotMatch(fresh, /arrived yet/);
  const ask = (minutes, attempt) => ({ state: "queued", amount: 5, attempt, request: "pane-request", created: new Date(Date.now() - minutes * 60_000).toISOString() });
  const old = pane({ offers: welcomeOnly, askedAgo: "5 min ago", ask: ask(5, "pane-old") });
  assert.match(old, /The payment hasn(&#x27;|')t arrived yet\. Retry to ask the faucet again\./);
  assert.deepEqual(buttons(old), ["Retry welcome"]);
  // A welcome the faucet says it holds for a batch, or one it is being
  // asked about, is not yet stalled at five minutes; held, it is at twenty.
  for (const check of ["held", "checking"]) {
    const waiting = ask(5, `pane-${check}`);
    faucetAsks.noteFaucetAskCheck(waiting, check);
    const html = pane({ offers: welcomeOnly, askedAgo: "5 min ago", ask: waiting });
    assert.match(html, /Its payment may still arrive/, check);
    assert.doesNotMatch(html, /arrived yet/, check);
  }
  const late = ask(25, "pane-late");
  faucetAsks.noteFaucetAskCheck(late, "held");
  assert.match(pane({ offers: welcomeOnly, askedAgo: "25 min ago", ask: late }), /arrived yet/);
  // After the wallet's own retry nothing more happens by itself, so it says so at once.
  const spent = pane({ offers: welcomeOnly, askedAgo: "just now", ask: { state: "queued", auto: true, amount: 5, created: new Date().toISOString() } });
  assert.match(spent, /arrived yet/);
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

test("a sign-in's first claim shows what it pays, and a later one the day's amount", () => {
  const { claimAmount, tooNew } = components();
  const campaign = offers({ providers: ["github"], amounts: { welcome: null, claim: 230, first: 800 } });
  assert.match(pane({ offers: campaign }), /B 800/);
  const first = { claimable: true, first: true, enrolled: true, signable: [] };
  const daily = { ...first, first: false };
  assert.equal(claimAmount(campaign, first), 800);
  assert.equal(claimAmount(campaign, daily), 230);
  assert.match(pane({ offers: campaign, claims: daily }), /B 230/);
  assert.equal(tooNew("2025-01-01"), "This account is too new: the faucet pays accounts made before 1 January 2025");
  assert.equal(tooNew("soon"), "This account is too new: the faucet pays accounts made before its cutoff date");
  assert.equal(tooNew(null), "This account is too new: the faucet pays accounts made before its cutoff date");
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

  const mixed = offers({ ...welcome, providers: ["github", "x"] });
  const queuedWelcome = { state: "queued", created: "welcome-time", amount: 5 };
  // A refusal that came back from the faucet's sign-in callback.
  const failedClaim = { state: "failed", provider: "github", note: "Sign-in cancelled", refused: true };
  const openClaim = { state: "asked", provider: "x", created: "claim-time" };
  const all = pane({ offers: mixed, asks: [failedClaim, openClaim, queuedWelcome], busy: false,
    askedAgo: created => created === "welcome-time" ? "an hour ago" : "just now" });
  // A sign-in's refusal from its callback is left to its own tab and to
  // Activity.
  assert.doesNotMatch(all, /Not queued|Sign-in cancelled/);
  const alone = pane({ offers: mixed, asks: [{ ...failedClaim, note: "This account is already claiming in another wallet" }], busy: false, askedAgo: "just now" });
  assert.doesNotMatch(alone, /Not queued|already claiming/);
  assert.deepEqual(buttons(alone).slice(0, 2), ["Ask with GitHub", "Ask with X"]);
  // A claim the faucet could not pay has no other place: it stays, under
  // its sign-in's name, with the reason.
  const unpaid = { state: "failed", provider: "x", claim: true, note: "It has too few coins left to pay you. The claim is kept for when it is refilled." };
  const unpaidAlone = pane({ offers: mixed, asks: [unpaid], busy: false, askedAgo: "just now" });
  assert.match(unpaidAlone, /<p class="font-semibold">X<\/p><p class="text-red-600[^"]*">Not queued: It has too few coins left to pay you\./);
  const unpaidMixed = pane({ offers: mixed, asks: [failedClaim, unpaid, queuedWelcome], busy: false, askedAgo: "just now" });
  assert.match(unpaidMixed, /X<[^>]*>.*Not queued: It has too few coins left/);
  assert.doesNotMatch(unpaidMixed, /Sign-in cancelled/);
  // So does a sign-in that failed without its callback.
  const unfinished = pane({ offers: mixed, asks: [{ state: "failed", provider: "github", note: "Sign-in did not finish. Choose a sign-in to try again." }], busy: false, askedAgo: "just now" });
  assert.match(unfinished, /GitHub<[^>]*>.*Not queued: Sign-in did not finish\./);
  // Marked as a callback's refusal, the same entry is not shown.
  assert.doesNotMatch(pane({ offers: mixed, asks: [{ ...unpaid, refused: true }], busy: false, askedAgo: "just now" }), /Not queued|too few coins/);
  // A welcome's refusal has no other place, and names its ask.
  assert.match(pane({ offers: mixed, asks: [{ state: "failed", note: "queue full" }], busy: false, askedAgo: "just now" }), /Welcome<[^>]*>.*Not queued: queue full/);
  assert.match(all, /Welcome<[^>]*>.*Asked an hour ago/);
  assert.match(all, /X<[^>]*>.*Your X sign-in didn&#x27;t finish\. Ask again to continue\./);
  assert.deepEqual(buttons(all), ["Ask with GitHub", "Ask with X", "Retry welcome"],
    "each action follows its own retained ask rather than the latest failure");
  const recovering = pane({ offers: mixed, asks: [failedClaim, { ...queuedWelcome, state: "recovering" }] });
  assert.match(recovering, /Proof recovery requested/);
  assert.deepEqual(buttons(recovering), ["Ask with GitHub", "Ask with X", "Retry recovery"]);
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
  // The same button asks again: there is no second name for it.
  assert.deepEqual(buttons(signIn), ["Ask with GitHub", "Ask Faucet"]);
  assert.match(signIn, /Your GitHub sign-in didn&#x27;t finish\. Ask again to continue\./);
  assert.doesNotMatch(signIn, /Restart|another tab/);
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
    assert.doesNotMatch(html, /may have been interrupted|didn&#x27;t finish/);
  }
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

// A faucet with claim tokens: its status, and a wallet whose requests and
// tokens are plain strings naming what they were made for.
// A campaign in its second day: the first tokens' key, under day 0, and
// those of the days a daily token can be for.
const STATUS = { providers: ["github", "x"], issuer: "https://faucet.test", today: 20771,
  campaign: { start: 20770, days: 3 }, amount: 100, first_amount: 800,
  token_keys: [{ day: 0, key: "k0" }, { day: 20771, key: "k1" }, { day: 20772, key: "k2" }] };
// The window the token store keeps STATUS's sign-ins under.
const WINDOW = { start: 20770, key: "k0" };

function memory() {
  const kept = new Map();
  return { getItem: key => kept.get(key) ?? null, setItem: (key, value) => kept.set(key, value), removeItem: key => kept.delete(key) };
}

// The faucet's HTTP API: `recorded` are the token requests on record, and
// `redeem` answers a redemption.
function faucetApi({ recorded = new Set(), redeem = () => [200, "paid"], status = STATUS } = {}) {
  const calls = [];
  globalThis.fetch = async (url, options) => {
    const body = options?.body && JSON.parse(options.body);
    calls.push({ url, body });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => status };
    if (url.endsWith("/tokens")) {
      return recorded.has(body.tokens)
        ? { ok: true, status: 200, json: async () => ({ start: status.today, tokens: `answer:${body.tokens}` }) }
        : { ok: false, status: 404, json: async () => ({ error: "unknown" }) };
    }
    if (url.endsWith("/redeem")) {
      const [code, outcome] = redeem(body);
      return { ok: code === 200, status: code, json: async () => ({ outcome }) };
    }
    throw new Error(`unexpected ${url}`);
  };
  return calls;
}

function claims(overrides = {}) {
  const results = [], busy = [], destinations = [];
  const store = createTokenStore({ storage: memory() });
  const tokens = {
    owner: async () => "wallet-1",
    requests: async (issuer, provider, keys) => `ask:${provider}:${keys.length}`,
    // Asked with every published day, answered for those of the period.
    finish: async (issuer, provider, keys, responses) => {
      assert.equal(responses, `answer:ask:${provider}:3`);
      return keys.map(({ day }) => ({ day, token: `${provider}-${day}` }));
    },
  };
  const actions = createFaucetActions({ request: async () => "saved+request", faucet: "/faucet/", tokens, store,
    navigate: url => destinations.push(url), onResult: value => results.push(value), onBusy: value => busy.push(value), ...overrides });
  return { actions, results, busy, destinations, store, tokens };
}

test("provider sign-in sends the wallet's token requests, and no payment request, to the chosen provider", async () => {
  const calls = faucetApi();
  let requested = 0;
  const app = claims({ request: async () => { requested++; return "saved"; } });
  for (const provider of ["github", "x"]) await app.actions.signIn(provider);
  // A request for today and each day after it, of those published.
  assert.deepEqual(app.destinations, ["github", "x"].map(p => `/faucet/login/${p}?tokens=ask:${p}:2&first=20771`));
  assert.deepEqual(app.busy, [true, false, true, false]);
  assert.equal(app.results.at(-1).title, "Opening sign-in…");
  assert.equal(requested, 0);
  assert.ok(calls.every(call => call.url === "/faucet/status"));
});

// An X sign-in a wallet launched asks the faucet for a names sign-in with
// its return (`names=1`); a GitHub one, or a visit no wallet launched,
// never does. The flag is read as each sign-in starts.
test("only an X sign-in a wallet launched asks for a names sign-in", async () => {
  faucetApi();
  let launched = false;
  const app = claims({ namesOptIn: () => launched });
  await app.actions.signIn("x");
  launched = true;
  await app.actions.signIn("x");
  await app.actions.signIn("github");
  assert.deepEqual(app.destinations, [
    "/faucet/login/x?tokens=ask:x:2&first=20771",
    "/faucet/login/x?tokens=ask:x:2&first=20771&names=1",
    "/faucet/login/github?tokens=ask:github:2&first=20771",
  ]);
  faucetApi();
  const wallet = claims({ namesOptIn: true });
  await wallet.actions.signIn("x");
  assert.deepEqual(wallet.destinations, ["/faucet/login/x?tokens=ask:x:2&first=20771&names=1"]);
});

test("a token request failure can retry sign-in and cannot leave the controls busy", async () => {
  faucetApi();
  let calls = 0;
  const app = claims();
  const requests = app.tokens.requests;
  app.tokens.requests = async (...args) => { if (++calls === 1) throw new Error("Wallet busy"); return requests(...args); };
  await app.actions.signIn("github");
  assert.equal(app.results.at(-1).title, "Could not start sign-in");
  await app.actions.signIn("github");
  assert.deepEqual(app.destinations, ["/faucet/login/github?tokens=ask:github:2&first=20771"]);
  assert.equal(app.busy.at(-1), false);
});

test("a faucet without claim tokens starts no sign-in", async () => {
  faucetApi({ status: { providers: ["github"] } });
  const app = claims();
  await app.actions.signIn("github");
  assert.deepEqual(app.destinations, []);
  assert.equal(app.results.at(-1).title, "Could not start sign-in");
});

test("back from a sign-in the campaign's tokens are kept and the first is claimed at once", async () => {
  const calls = faucetApi({ recorded: new Set(["ask:github:3"]) });
  const app = claims();
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Coins on the way");
  const redeemed = calls.filter(call => call.url.endsWith("/redeem"));
  assert.deepEqual(redeemed.map(call => call.body), [{ token: "github-0", request: "saved+request" }]);
  // The first is spent, there is none for the day of the sign-in, and
  // tomorrow's waits.
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20771, WINDOW), null);
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20772, WINDOW), { provider: "github", token: "github-20772", day: 20772 });
  assert.deepEqual(summary(await app.actions.view(STATUS, STATUS.providers)), { claimable: false, first: false, provider: null, enrolled: true, signable: ["x"] });
  // The next day: a claim with no sign-in and no token fetch.
  const next = faucetApi({ status: { ...STATUS, today: 20772 } });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(app.destinations, []);
  assert.deepEqual(next.map(call => call.body).filter(Boolean), [{ token: "github-20772", request: "saved+request" }]);
  // The campaign is over: nothing to claim and no sign-in.
  assert.deepEqual(summary(await app.actions.view({ ...STATUS, today: 20773 }, ["github"])), { claimable: false, first: false, provider: null, enrolled: false, signable: [] });
  // A later campaign offers the provider again.
  const later = { ...STATUS, today: 20800, campaign: { start: 20800, days: 3 } };
  assert.deepEqual(summary(await app.actions.view(later, ["github"])), { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"] });
});

test("a first token left from an earlier campaign is not offered in the next", async () => {
  // Signed in, and the faucet could not pay: the first token is kept.
  faucetApi({ recorded: new Set(["ask:github:3"]), redeem: () => [503, "empty"] });
  const app = claims();
  await app.actions.resume("github");
  assert.deepEqual(summary(await app.actions.view(STATUS, ["github"])), { claimable: true, first: true, provider: "github", enrolled: true, signable: [] });
  // The same faucet runs another campaign, with other keys.
  const later = { ...STATUS, today: 20800, campaign: { start: 20800, days: 3 } };
  assert.deepEqual(summary(await app.actions.view(later, ["github"])), { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"] });
  const calls = faucetApi({ status: later });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Nothing to claim today");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")), []);
  // The old campaign's own view is unchanged.
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20771, WINDOW), { provider: "github", token: "github-0", day: 0 });
});

// While the faucet pays no daily claims a day's token is not offered or
// spent, and stays kept for when it pays them again; a first token is.
test("with daily claims off only a first token is claimable, and day tokens stay kept", async () => {
  const OFF = { ...STATUS, daily_claims: false };
  const day = { provider: "github", token: "github-20771", day: 20771 };
  const app = claims();
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 20771, token: "github-20771" }], 20771, WINDOW);
  const off = await app.actions.view(OFF, ["github"]);
  assert.deepEqual(off.tokens, {});
  assert.deepEqual(summary(off), { claimable: false, first: false, provider: null, enrolled: true, signable: [] });
  assert.equal(off.daily, false);
  // A claim makes no request of the faucet and says why.
  let calls = faucetApi({ status: OFF });
  await app.actions.claim("github");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")), []);
  assert.deepEqual(app.results.at(-1), { title: "Nothing to claim", description: "The faucet is not paying daily coins now.", error: true });
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20771, WINDOW), day);
  // Back on, the same token is offered and paid.
  const on = await app.actions.view(STATUS, ["github"]);
  assert.deepEqual(on.tokens, { github: "day" });
  assert.equal(on.daily, true);
  calls = faucetApi();
  await app.actions.claim("github");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-20771"]);
  // A first token is claimable with daily claims off.
  const first = claims();
  first.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }, { day: 20771, token: "github-20771" }], 20771, WINDOW);
  const view = await first.actions.view(OFF, ["github"]);
  assert.deepEqual(view.tokens, { github: "first" });
  assert.deepEqual(summary(view), { claimable: true, first: true, provider: "github", enrolled: true, signable: [] });
  calls = faucetApi({ status: OFF });
  await first.actions.claim("github");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-0"]);
  assert.equal(first.results.at(-1).title, "Coins on the way");
});

// A client whose status said daily claims were on, answered `paused`: the
// token is neither spent nor dropped.
test("a paused claim keeps its token and says daily coins are paused", async () => {
  const app = claims();
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 20771, token: "github-20771" }], 20771, WINDOW);
  const answers = [];
  const calls = faucetApi({ redeem: () => [403, "paused"] });
  const paused = claims({ store: app.store, onAnswer: outcome => answers.push(outcome) });
  await paused.actions.claim("github");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-20771"]);
  assert.deepEqual(answers, ["paused"]);
  assert.deepEqual(paused.results.at(-1), { title: "Daily coins are paused", description: "The faucet is not paying daily coins now. Your claim is kept.", error: true });
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20771, WINDOW), { provider: "github", token: "github-20771", day: 20771 });
});

// A repeating campaign: the window under way ends, and the next begins the
// day after its last, with keys of its own.
test("a repeating campaign's next window offers sign-in again and drops the last window's tokens", async () => {
  const repeating = { ...STATUS, campaign: { ...STATUS.campaign, repeat: true } };
  faucetApi({ recorded: new Set(["ask:github:3"]), redeem: () => [503, "empty"], status: repeating });
  const app = claims();
  await app.actions.resume("github");
  // Its first token is kept unspent, and tomorrow's.
  assert.deepEqual(summary(await app.actions.view(repeating, ["github"])), { claimable: true, first: true, provider: "github", enrolled: true, signable: [] });
  // The next window, on the day after the last: no token of the last is
  // offered, and the provider can sign in again.
  const next = { ...repeating, today: 20773, campaign: { start: 20773, days: 3, repeat: true },
    token_keys: [{ day: 0, key: "n0" }, { day: 20774, key: "n1" }, { day: 20775, key: "n2" }] };
  const each = await app.actions.view(next, ["github"]);
  assert.deepEqual(summary(each), { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"] });
  assert.deepEqual(each.tokens, {});
  const calls = faucetApi({ status: next });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Nothing to claim today");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")), []);
  // A sign-in asks for the new window's tokens.
  await app.actions.signIn("github");
  assert.deepEqual(app.destinations, ["/faucet/login/github?tokens=ask:github:3&first=20773"]);
  // A restored wallet asks the faucet again in the new window.
  const asked = faucetApi({ status: next, recorded: new Set(["ask:github:3"]) });
  await app.actions.restore(next, ["github"], { force: true });
  assert.deepEqual(asked.map(call => call.body?.tokens).filter(Boolean), ["ask:github:3"]);
  assert.deepEqual(summary(await app.actions.view(next, ["github"])), { claimable: true, first: true, provider: "github", enrolled: true, signable: [] });
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20773, windowOf(next)), { provider: "github", token: "github-0", day: 0 });
  // The last window's tokens are gone with it.
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20772, WINDOW), null);
});

// The faucet's `campaign_days` changed with the window's first day the same:
// it made new keys and enrolments, so a sign-in kept for the old keys, even
// one claimed today, is not this window's.
test("a window with the same first day and a new first-token key offers sign-in again", async () => {
  faucetApi({ recorded: new Set(["ask:github:3"]) });
  const app = claims();
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(summary(await app.actions.view(STATUS, ["github"])), { claimable: false, first: false, provider: null, enrolled: true, signable: [] });
  const rekeyed = { ...STATUS, campaign: { start: 20770, days: 5, repeat: true },
    token_keys: [{ day: 0, key: "m0" }, { day: 20771, key: "m1" }, { day: 20772, key: "m2" }] };
  const each = await app.actions.view(rekeyed, ["github"]);
  assert.deepEqual(summary(each), { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"] });
  assert.deepEqual(each.tokens, {});
  // The old key's tokens are not claimed with.
  const calls = faucetApi({ status: { ...rekeyed, today: 20772 } });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Nothing to claim today");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")), []);
  // A sign-in under the new keys, asked for later the same day, is kept,
  // and its first token claimed.
  await new Promise(resolve => setTimeout(resolve, 2));
  const again = faucetApi({ status: rekeyed, recorded: new Set(["ask:github:3"]) });
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(again.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-0"]);
  assert.deepEqual(summary(await app.actions.view(rekeyed, ["github"])), { claimable: false, first: false, provider: null, enrolled: true, signable: [] });
  assert.ok(!app.store.covers("wallet-1", STATUS.issuer, "github", WINDOW));
});

// A token answer asked for before the window turned, that comes after
// another tab kept the next window's, leaves those alone.
test("a late token answer leaves a later window's sign-in alone", async () => {
  const store = createTokenStore({ storage: memory() });
  const next = { start: 30, key: "n0" };
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "n0" }], 30, next, 2_000);
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "t0" }], 29, { start: 4, key: "k0" }, 1_000);
  assert.deepEqual(store.today("wallet-1", "faucet-a", 30, next), { provider: "github", token: "n0", day: 0 });
  // Two windows with the same first day: the answer asked for earlier is
  // the older window's, and one asked for later replaces it.
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "o0" }], 30, { start: 30, key: "o0" }, 1_500);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", next));
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "p0" }], 30, { start: 30, key: "p0" }, 2_500);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", { start: 30, key: "p0" }));

  // Through the actions: a restore asked in the last window, answered
  // after another tab kept the next window's tokens.
  let answer;
  const pending = new Promise(resolve => { answer = resolve; });
  globalThis.fetch = async (url) => {
    if (url.endsWith("/tokens")) { await pending; return { ok: true, status: 200, json: async () => ({ start: 20771, tokens: "answer:ask:github:3" }) }; }
    throw new Error(`unexpected ${url}`);
  };
  const app = claims();
  const restoring = app.actions.restore(STATUS, ["github"], { force: true });
  await tick();
  const following = { start: 20773, key: "f0" };
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "f-0" }], 20773, following, Date.now() + 1_000);
  answer();
  // Not kept, so not done: it is asked again with the next status.
  assert.equal(await restoring, false);
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20773, following), { provider: "github", token: "f-0", day: 0 });
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20771, WINDOW), null);
});

// 28-day windows from day 0 become 42-day ones on day 40: the window under
// way now began on day 0, before the last one's day 28. Its tokens, asked
// for later, are kept all the same and claimed with.
test("a window whose first day is earlier than the last one's keeps its tokens when asked for later", async () => {
  const app = claims();
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "old-0" }], 40, { start: 28, key: "k0" }, Date.now() - 1_000);
  const longer = { ...STATUS, today: 40, campaign: { start: 0, days: 42, repeat: true },
    token_keys: [{ day: 0, key: "l0" }, { day: 41, key: "l1" }, { day: 42, key: "l2" }] };
  const calls = faucetApi({ status: longer, recorded: new Set(["ask:github:3"]) });
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-0"]);
  assert.ok(app.store.covers("wallet-1", STATUS.issuer, "github", windowOf(longer)));
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 41, windowOf(longer)), { provider: "github", token: "github-41", day: 41 });
});

// Two token answers asked in the same millisecond either side of midnight,
// for the last window and the next: the one asked on the later day is
// kept, whichever is saved last. On the same day and millisecond they
// cannot be ordered, and the one kept stays.
test("token answers asked in the same millisecond are ordered by the faucet's day", () => {
  const at = 5_000;
  const last = { start: 4, key: "k0" }, next = { start: 6, key: "n0" };
  for (const order of [["last", "next"], ["next", "last"]]) {
    const store = createTokenStore({ storage: memory() });
    const save = which => (which === "last"
      ? store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "t0" }], 5, last, at)
      : store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "n0" }], 6, next, at));
    order.forEach(save);
    assert.ok(store.covers("wallet-1", "faucet-a", "github", next), order.join(" then "));
    assert.deepEqual(store.today("wallet-1", "faucet-a", 6, next), { provider: "github", token: "n0", day: 0 });
  }
  // The same day and millisecond, new keys from the same first day: the
  // one kept stays.
  const store = createTokenStore({ storage: memory() });
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "a0" }], 6, { start: 6, key: "a0" }, at);
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "b0" }], 6, { start: 6, key: "b0" }, at);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", { start: 6, key: "a0" }));
});

// A claim's answer that comes after another tab kept the next window's
// tokens touches only the window the claim was made in.
test("a late claim answer leaves the next window's tokens alone", async () => {
  const following = { start: 20773, key: "f0" };
  for (const outcome of ["paid", "spent", "token"]) {
    let answer;
    const pending = new Promise(resolve => { answer = resolve; });
    globalThis.fetch = async (url) => {
      if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => STATUS };
      if (url.endsWith("/redeem")) { await pending; return { ok: outcome === "paid", status: outcome === "paid" ? 200 : 409, json: async () => ({ outcome }) }; }
      throw new Error(`unexpected ${url}`);
    };
    const app = claims();
    app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }], STATUS.today, WINDOW, Date.now() - 1_000);
    const claiming = app.actions.claim("github");
    await tick();
    app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "f-0" }, { day: 20774, token: "f-20774" }], 20773, following);
    answer();
    await claiming;
    assert.ok(app.store.covers("wallet-1", STATUS.issuer, "github", following), outcome);
    assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20773, following), { provider: "github", token: "f-0", day: 0 }, outcome);
  }
  // Answers for the window kept still apply.
  const store = createTokenStore({ storage: memory() });
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "f-0" }], 20773, following);
  store.spend("wallet-1", "faucet-a", "github", 0, 20773, WINDOW);
  store.drop("wallet-1", "faucet-a", "github", WINDOW);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", following));
  store.spend("wallet-1", "faucet-a", "github", 0, 20773, following);
  assert.equal(store.today("wallet-1", "faucet-a", 20773, following), null);
  store.drop("wallet-1", "faucet-a", "github", following);
  assert.ok(!store.covers("wallet-1", "faucet-a", "github", following));
});

test("the pane says when a repeating campaign's next window starts", () => {
  const signIn = { providers: ["github"], amounts: { welcome: null, claim: 230, first: 800 } };
  const view = { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"], tokens: {}, covered: [] };
  const status = { today: 20771, campaign: { start: 20770, days: 3, repeat: true } };
  // Before any sign-in, nothing about signing in "again".
  const before = pane({ offers: offers({ ...signIn, status }), claims: view });
  assert.match(before, /Sign in to claim coins\./);
  assert.doesNotMatch(before, /Next reward|again/);
  // Signed in for this window: told when the next takes a sign-in.
  const enrolled = { ...view, enrolled: true, signable: [], covered: ["github"] };
  assert.match(pane({ offers: offers({ ...signIn, status }), claims: enrolled }), /Come back tomorrow\. Next reward on 16 November\./);
  assert.match(pane({ offers: offers({ ...signIn, status }), claims: { ...enrolled, claimable: true, provider: "github" } }),
    /No sign-in needed\. Next reward on 16 November\./);
  // A campaign that does not repeat, or none known, ends.
  for (const status of [{ today: 20771, campaign: { start: 20770, days: 3 } }, null]) {
    assert.match(pane({ offers: offers({ ...signIn, status }), claims: view }), /once a day while its campaign runs/);
  }
  const renewsOn = components().renewsOn;
  assert.equal(renewsOn({ today: 20772, campaign: { start: 20770, days: 3, repeat: true } }), "16 November");
  assert.equal(renewsOn({ today: 20773, campaign: { start: 20770, days: 3, repeat: true } }), null);
});

test("no sign-in is offered outside the campaign or when today's places are taken", async () => {
  faucetApi();
  const app = claims();
  const none = { claimable: false, first: false, provider: null, enrolled: false, signable: [] };
  assert.deepEqual(summary(await app.actions.view({ ...STATUS, today: 20769 }, ["github"])), none);
  assert.deepEqual(summary(await app.actions.view({ ...STATUS, campaign: null }, ["github"])), none);
  assert.deepEqual(summary(await app.actions.view({ ...STATUS, places: 0 }, ["github"])), none);
  assert.deepEqual(summary(await app.actions.view({ ...STATUS, places: 4 }, ["github"])), { ...none, signable: ["github"] });
  // Nor does one start: the faucet would turn it away.
  faucetApi({ status: { ...STATUS, today: 20773 } });
  await app.actions.signIn("github");
  assert.deepEqual(app.destinations, []);
  assert.match(app.results.at(-1).description, /not taking sign-ins/);
});

test("a sign-in the faucet has no record of reports the failure and keeps nothing", async () => {
  faucetApi();
  const app = claims();
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Could not get coins");
  assert.match(app.results.at(-1).description, /did not complete/);
  assert.deepEqual(summary(await app.actions.view(STATUS, ["github"])), { claimable: false, first: false, provider: null, enrolled: false, signable: ["github"] });
});

test("a claim the faucet could not pay keeps its token, and one it does not know is dropped", async () => {
  let answer = [503, "empty"];
  faucetApi({ recorded: new Set(["ask:x:3"]), redeem: () => answer });
  const app = claims();
  await app.actions.resume("x");
  assert.equal(app.results.at(-1).title, "The faucet is empty");
  // The first token is still there to claim, and says so.
  assert.deepEqual(summary(await app.actions.view(STATUS, ["x"])), { claimable: true, first: true, provider: "x", enrolled: true, signable: [] });
  answer = [409, "spent"];
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Already claimed");
  assert.deepEqual(summary(await app.actions.view(STATUS, ["x"])), { claimable: false, first: false, provider: null, enrolled: true, signable: [] });
  // The faucet started afresh: tomorrow's token is no longer its own.
  const tomorrow = { ...STATUS, today: 20772 };
  answer = [400, "token"];
  faucetApi({ status: tomorrow, redeem: () => answer });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Could not get coins");
  assert.deepEqual(summary(await app.actions.view(tomorrow, ["x"])), { claimable: false, first: false, provider: null, enrolled: false, signable: ["x"] });
  assert.equal(app.busy.at(-1), false);
});

test("a restored wallet quietly fetches the tokens its earlier sign-ins got", async () => {
  const calls = faucetApi({ recorded: new Set(["ask:x:3"]) });
  const app = claims();
  await app.actions.restore(STATUS, ["github", "x"]);
  assert.deepEqual(app.results, []);
  assert.deepEqual(app.busy, []);
  assert.deepEqual(calls.map(call => call.body), [{ tokens: "ask:github:3" }, { tokens: "ask:x:3" }]);
  assert.deepEqual(summary(await app.actions.view(STATUS, ["github", "x"])), { claimable: true, first: true, provider: "x", enrolled: true, signable: ["github"] });
  // Each sign-in's own claim and use, for its own button.
  const each = await app.actions.view(STATUS, ["github", "x"]);
  assert.deepEqual(each.tokens, { x: "first" });
  assert.deepEqual(each.covered, ["x"]);
  // A covered provider is not asked again, nor one already asked today.
  calls.length = 0;
  await app.actions.restore(STATUS, ["github", "x"]);
  assert.deepEqual(calls, []);
  // The next day the one still without tokens is asked once more.
  await app.actions.restore({ ...STATUS, today: 20772 }, ["github", "x"]);
  assert.deepEqual(calls.map(call => call.body.tokens), ["ask:github:3"]);
  // Once the campaign is over nothing is asked.
  calls.length = 0;
  await app.actions.restore({ ...STATUS, today: 20773 }, ["github", "x"]);
  assert.deepEqual(calls, []);
});

test("a claim the faucet is still paying keeps its token", async () => {
  // The first try's answer was lost; the faucet holds the token while it
  // pays, and says so to the retry.
  let answer = [409, "pending"];
  faucetApi({ recorded: new Set(["ask:x:3"]), redeem: () => answer });
  const app = claims();
  await app.actions.resume("x");
  assert.equal(app.results.at(-1).title, "Claim under way");
  assert.deepEqual(summary(await app.actions.view(STATUS, ["x"])), { claimable: true, first: true, provider: "x", enrolled: true, signable: [] });
  // The first try paid nothing after all and released it: it is claimed.
  answer = [200, "paid"];
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(summary(await app.actions.view(STATUS, ["x"])), { claimable: false, first: false, provider: null, enrolled: true, signable: [] });
});

// The faucet answered "none" under one key set and changed keys the same
// day: the lookup under the new keys is made all the same, and once
// answered, not made again that day.
test("a token lookup answered under other keys is made again under the new ones", async () => {
  const app = claims();
  const before = faucetApi();
  assert.equal(await app.actions.restore(STATUS, ["github"]), true);
  assert.equal(before.filter(call => call.url.endsWith("/tokens")).length, 1);
  assert.ok(app.store.asked("wallet-1", STATUS.issuer, "github", STATUS.today, WINDOW));
  const rekeyed = { ...STATUS, campaign: { start: 20770, days: 5, repeat: true },
    token_keys: [{ day: 0, key: "m0" }, { day: 20771, key: "m1" }, { day: 20772, key: "m2" }] };
  assert.equal(app.store.asked("wallet-1", STATUS.issuer, "github", STATUS.today, windowOf(rekeyed)), false);
  const after = faucetApi({ status: rekeyed, recorded: new Set(["ask:github:3"]) });
  assert.equal(await app.actions.restore(rekeyed, ["github"]), true);
  assert.deepEqual(after.filter(call => call.url.endsWith("/tokens")).map(call => call.body.tokens), ["ask:github:3"]);
  assert.ok(app.store.covers("wallet-1", STATUS.issuer, "github", windowOf(rekeyed)));
  // An answer of none under the new keys is kept for the day.
  const other = claims();
  const none = faucetApi({ status: rekeyed });
  await other.actions.restore(rekeyed, ["x"]);
  await other.actions.restore(rekeyed, ["x"]);
  assert.equal(none.filter(call => call.url.endsWith("/tokens")).length, 1);
});

// Another tab kept a window's tokens asked in the same millisecond on the
// same day: the answer is not kept, and the lookup is left to be made again,
// which keeps the tokens once it is asked later.
test("a token answer that could not be kept leaves the lookup to be made again", async () => {
  const realNow = Date.now;
  let clock = 1_000;
  Date.now = () => clock;
  try {
    const app = claims();
    app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "other-0" }], STATUS.today, { start: 20770, key: "o0" }, 1_000);
    const calls = faucetApi({ recorded: new Set(["ask:github:3"]) });
    assert.equal(await app.actions.restore(STATUS, ["github"]), false);
    assert.equal(app.store.asked("wallet-1", STATUS.issuer, "github", STATUS.today, WINDOW), false);
    assert.ok(!app.store.covers("wallet-1", STATUS.issuer, "github", WINDOW));
    clock = 1_001;
    assert.equal(await app.actions.restore(STATUS, ["github"]), true);
    assert.equal(calls.filter(call => call.url.endsWith("/tokens")).length, 2);
    assert.ok(app.store.covers("wallet-1", STATUS.issuer, "github", WINDOW));
  } finally { Date.now = realNow; }
});

test("a token fetch that never got an answer is tried again the same day", async () => {
  const app = claims();
  globalThis.fetch = async () => { throw new Error("offline"); };
  assert.equal(await app.actions.restore(STATUS, ["x"]), false);
  assert.equal(app.store.asked("wallet-1", STATUS.issuer, "x", STATUS.today), false);
  globalThis.fetch = async () => ({ ok: false, status: 502, json: async () => ({}) });
  assert.equal(await app.actions.restore(STATUS, ["x"]), false);
  // Reconnected: the faucet is asked, and has the tokens.
  const calls = faucetApi({ recorded: new Set(["ask:x:3"]) });
  assert.equal(await app.actions.restore(STATUS, ["x"]), true);
  assert.deepEqual(calls.map(call => call.body.tokens), ["ask:x:3"]);
  assert.deepEqual(summary(await app.actions.view(STATUS, ["x"])), { claimable: true, first: true, provider: "x", enrolled: true, signable: [] });
  // A wallet that is not open yet restores nothing and notes nothing.
  const closed = claims();
  closed.tokens.owner = async () => { throw new Error("no wallet"); };
  assert.equal(await closed.actions.restore(STATUS, ["x"]), false);
});

test("a late answer for a wallet that was replaced leaves the new wallet's tokens alone", async () => {
  const store = createTokenStore({ storage: memory() });
  // Wallet B has taken the browser over and restored its tokens.
  const theirs = [{ day: 0, token: "b0" }, { day: 6, token: "b6" }];
  store.save("wallet-b", "faucet-a", "github", theirs, 5, 4);
  // The faucet's answers to wallet A's redemption arrive only now.
  store.drop("wallet-a", "faucet-a", "github", 4);
  store.spend("wallet-a", "faucet-a", "github", 0, 5, 4);
  store.drop("wallet-b", "faucet-b", "github", 4);
  assert.deepEqual(store.today("wallet-b", "faucet-a", 5, 4), { provider: "github", token: "b0", day: 0 });
  assert.ok(store.covers("wallet-b", "faucet-a", "github", 4));
  // Its own answers still apply.
  store.spend("wallet-b", "faucet-a", "github", 0, 5, 4);
  assert.equal(store.today("wallet-b", "faucet-a", 5, 4), null);
  store.drop("wallet-b", "faucet-a", "github", 4);
  assert.ok(!store.covers("wallet-b", "faucet-a", "github", 4));

  // The same through the actions: wallet A's claim is refused as `token`
  // after wallet B's tokens are in place.
  let answer;
  const pending = new Promise((resolve) => { answer = resolve; });
  globalThis.fetch = async (url) => {
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => STATUS };
    if (url.endsWith("/redeem")) { await pending; return { ok: false, status: 400, json: async () => ({ outcome: "token" }) }; }
    throw new Error(`unexpected ${url}`);
  };
  const app = claims();
  app.store.save("wallet-1", STATUS.issuer, "x", [{ day: 0, token: "a0" }], STATUS.today, WINDOW);
  const claiming = app.actions.claim("x");
  await tick();
  app.store.save("wallet-2", STATUS.issuer, "x", [{ day: 0, token: "b0" }], STATUS.today, WINDOW);
  answer();
  await claiming;
  assert.deepEqual(app.store.today("wallet-2", STATUS.issuer, STATUS.today, WINDOW), { provider: "x", token: "b0", day: 0 });
});

test("tokens a sign-in has just put on record are fetched though the faucet had none earlier today", async () => {
  // The page load asked, before any sign-in: the faucet had nothing.
  let calls = faucetApi();
  const app = claims();
  assert.equal(await app.actions.restore(STATUS, ["github"]), true);
  assert.equal(calls.filter(call => call.url.endsWith("/tokens")).length, 1);
  // The account signs in. An ordinary restore still waits for tomorrow,
  calls = faucetApi({ recorded: new Set(["ask:github:3"]) });
  await app.actions.restore(STATUS, ["github"]);
  assert.deepEqual(calls.filter(call => call.url.endsWith("/tokens")), []);
  // but the one a returned sign-in asks for does not.
  assert.equal(await app.actions.restore(STATUS, ["github"], { force: true }), true);
  assert.deepEqual(calls.filter(call => call.url.endsWith("/tokens")).map(call => call.body.tokens), ["ask:github:3"]);
  assert.deepEqual(summary(await app.actions.view(STATUS, ["github"])), { claimable: true, first: true, provider: "github", enrolled: true, signable: [] });
});

test("a sign-in taken up again counts a claim its first try made as made", async () => {
  // The page went away while the first try was claiming. The faucet has
  // paid that token, or is paying it still.
  for (const answer of [[409, "spent"], [409, "pending"]]) {
    faucetApi({ recorded: new Set(["ask:github:3"]), redeem: () => answer });
    let paid = 0;
    const app = claims({ onPaid: () => { paid++; } });
    await app.actions.resume("github", { again: true });
    assert.equal(app.results.at(-1).title, "Coins on the way", answer[1]);
    assert.equal(paid, 1, answer[1]);
    // Taken up by hand it is still reported as it is.
    const plain = claims();
    await plain.actions.resume("github");
    assert.equal(plain.results.at(-1).error, true, answer[1]);
  }
  // The first try had got as far as noting its token spent.
  faucetApi({ recorded: new Set(["ask:github:3"]), redeem: () => { throw new Error("nothing is left to redeem"); } });
  let paid = 0;
  const app = claims({ onPaid: () => { paid++; } });
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }], STATUS.today, WINDOW);
  app.store.spend("wallet-1", STATUS.issuer, "github", 0, STATUS.today, WINDOW);
  await app.actions.resume("github", { again: true });
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.equal(paid, 1);
  // Taken up on a later day, with that day's token kept: the first claim
  // was made, and the day's token is left for the user to claim.
  const tomorrow = { ...STATUS, today: 20772 };
  // The faucet answers with the day of the sign-in, which was yesterday.
  const next = [];
  globalThis.fetch = async (url, options) => {
    next.push({ url, body: options?.body && JSON.parse(options.body) });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => tomorrow };
    if (url.endsWith("/tokens")) return { ok: true, status: 200, json: async () => ({ start: 20771, tokens: "answer:ask:github:3" }) };
    throw new Error(`no token is redeemed by itself: ${url}`);
  };
  paid = 0;
  const later = claims({ onPaid: () => { paid++; } });
  later.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }, { day: 20772, token: "github-20772" }], STATUS.today, WINDOW);
  later.store.spend("wallet-1", STATUS.issuer, "github", 0, STATUS.today, WINDOW);
  await later.actions.resume("github", { again: true });
  assert.equal(later.results.at(-1).title, "Coins on the way");
  assert.equal(paid, 1);
  assert.deepEqual(next.filter(call => call.url.endsWith("/redeem")), []);
  assert.deepEqual(later.store.today("wallet-1", STATUS.issuer, 20772, WINDOW), { provider: "github", token: "github-20772", day: 20772 });
  // A real refusal is still a refusal.
  faucetApi({ recorded: new Set(["ask:github:3"]), redeem: () => [503, "empty"] });
  const refused = claims();
  await refused.actions.resume("github", { again: true });
  assert.equal(refused.results.at(-1).title, "The faucet is empty");
});

test("kept tokens belong to one wallet, one faucet and one campaign", () => {
  const store = createTokenStore({ storage: memory() });
  const mine = [{ day: 0, token: "t0" }, { day: 6, token: "t6" }];
  store.save("wallet-1", "faucet-a", "github", mine, 5, 4);
  // The first token is claimed before a day's own.
  assert.deepEqual(store.today("wallet-1", "faucet-a", 5, 4), { provider: "github", token: "t0", day: 0 });
  assert.deepEqual(store.today("wallet-1", "faucet-a", 6, 4), { provider: "github", token: "t0", day: 0 });
  assert.equal(store.today("wallet-2", "faucet-a", 5, 4), null);
  assert.equal(store.today("wallet-1", "faucet-b", 5, 4), null);
  // Fetching the same tokens again does not bring back a spent one.
  store.spend("wallet-1", "faucet-a", "github", 0, 5, 4);
  store.save("wallet-1", "faucet-a", "github", mine, 5, 4);
  assert.equal(store.today("wallet-1", "faucet-a", 5, 4), null);
  assert.deepEqual(store.today("wallet-1", "faucet-a", 6, 4), { provider: "github", token: "t6", day: 6 });
  store.spend("wallet-1", "faucet-a", "github", 6, 6, 4);
  store.save("wallet-1", "faucet-a", "github", mine, 6, 4);
  assert.equal(store.today("wallet-1", "faucet-a", 6, 4), null);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", 4));
  assert.ok(!store.covers("wallet-1", "faucet-a", "github", 30));
  // Another campaign's sign-in starts again with its own first token.
  store.save("wallet-1", "faucet-a", "github", [{ day: 0, token: "n0" }], 30, 30);
  assert.deepEqual(store.today("wallet-1", "faucet-a", 30, 30), { provider: "github", token: "n0", day: 0 });
  // Another wallet's sign-in replaces what is kept.
  store.save("wallet-2", "faucet-a", "x", [{ day: 6, token: "u6" }], 6, 4);
  assert.equal(store.today("wallet-1", "faucet-a", 30, 30), null);
});

test("provider navigation waits for its result callback and failed saves cannot redirect", async () => {
  faucetApi();
  const saving = deferred(), busy = [], destinations = [];
  let requested = 0;
  const tokens = { owner: async () => "wallet-1", requests: async (issuer, provider, keys) => { requested++; return `ask:${provider}:${keys.length}`; } };
  const store = createTokenStore({ storage: memory() });
  const actions = createFaucetActions({ request: async () => "saved", faucet: "/faucet", tokens, store,
    navigate: url => destinations.push(url), onBusy: value => busy.push(value), onResult: async () => saving.promise });
  const pending = actions.signIn("github");
  await tick();
  assert.equal(requested, 0);
  assert.deepEqual(destinations, []);
  assert.deepEqual(busy, [true]);
  await actions.signIn("x");
  saving.resolve();
  await pending;
  assert.deepEqual(destinations, ["/faucet/login/github?tokens=ask:github:2&first=20771"]);
  assert.deepEqual(busy, [true, false]);

  const failure = new Error("Could not save sign-in"), failedBusy = [];
  const failed = createFaucetActions({ request: async () => "saved", faucet: "/faucet", tokens, store,
    navigate: url => destinations.push(url), onBusy: value => failedBusy.push(value), onResult: async () => { throw failure; } });
  await assert.rejects(failed.signIn("github"), error => error === failure);
  assert.equal(requested, 1);
  assert.equal(destinations.length, 1);
  assert.deepEqual(failedBusy, [true, false]);
});

test("every supported sign-in has a labelled button", () => {
  const providers = Object.keys(FAUCET_PROVIDERS);
  assert.deepEqual(buttons(pane({ offers: offers({ providers }) })), providers.map(p => `Ask with ${FAUCET_PROVIDERS[p]}`));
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
  globalThis.fetch = async url => ({ ok: true, json: async () => url.endsWith("/status") ? { providers: [], amount: 230, first_amount: 800 } : { enabled: true } });
  await discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry", onProviders() {}, onWelcome() {}, onAmounts: value => amounts.push(value) });
  assert.deepEqual(amounts, [{ welcome: 5, claim: 100, first: null }, { welcome: null, claim: null, first: null }, { welcome: null, claim: 230, first: 800 }]);
});

test("a faucet paying no daily claims reports no daily amount", async () => {
  const amounts = [];
  for (const daily_claims of [false, true, undefined]) {
    globalThis.fetch = async url => ({ ok: true, json: async () => url.endsWith("/status") ? { providers: [], amount: 230, first_amount: 800, daily_claims } : { enabled: true } });
    await discoverFaucetActions({ faucet: "/faucet", retry: "/welcome-retry", onProviders() {}, onWelcome() {}, onAmounts: value => amounts.push(value) });
  }
  assert.deepEqual(amounts, [{ welcome: null, claim: null, first: 800 }, { welcome: null, claim: 230, first: 800 }, { welcome: null, claim: 230, first: 800 }]);
});

test("no captcha hides welcome but preserves configured provider claims", async () => {
  const result = await discover({ retry: null, status: { providers: ["github", "x"] } });
  assert.deepEqual(result.calls, ["/faucet/status"]);
  assert.equal(result.welcome, false);
  assert.deepEqual(result.providers, ["github", "x"]);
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

// A faucet that raised its day-key epoch voided the day tokens it issued,
// and kept its enrolments and first key. A sign-in kept from before is not
// one for the new epoch: sign-in is offered again, its day tokens are never
// offered, and its unspent first token, still good, stays claimable and is
// carried over by the new epoch's answer, which brings no first token.
test("a sign-in kept from an earlier day-key epoch is offered again and keeps only its first token", () => {
  const storage = memory();
  const store = createTokenStore({ storage });
  const RAISED = { ...WINDOW, epoch: 1 };
  store.save("w", STATUS.issuer, "github", [{ day: 0, token: "f" }, { day: 20772, token: "d2" }], 20771, WINDOW);
  // Kept as before epochs: no epoch is written at 0.
  assert.equal("epoch" in JSON.parse(storage.getItem("glass_faucet_tokens")).held.github, false);
  assert.equal(store.covers("w", STATUS.issuer, "github", WINDOW), true);
  assert.equal(store.covers("w", STATUS.issuer, "github", RAISED), false);
  assert.equal(store.stale("w", STATUS.issuer, "github", RAISED), true);
  assert.equal(store.stale("w", STATUS.issuer, "github", WINDOW), false);
  // The first token is claimable at the new epoch; the old day's is not.
  assert.deepEqual(store.today("w", STATUS.issuer, 20772, RAISED), { provider: "github", token: "f", day: 0 });
  const spentFirst = createTokenStore({ storage: memory() });
  spentFirst.save("w", STATUS.issuer, "github", [{ day: 0, token: "f" }, { day: 20772, token: "d2" }], 20771, WINDOW);
  spentFirst.spend("w", STATUS.issuer, "github", 0, 20771, RAISED);
  assert.equal(spentFirst.today("w", STATUS.issuer, 20772, RAISED), null);
  assert.deepEqual(spentFirst.today("w", STATUS.issuer, 20772, WINDOW), { provider: "github", token: "d2", day: 20772 });

  // The renewed answer, of day tokens alone: the first token is carried
  // over, unspent, and the day tokens are the new epoch's.
  assert.equal(store.save("w", STATUS.issuer, "github", [{ day: 20772, token: "n2" }], 20771, RAISED), true);
  assert.equal(store.covers("w", STATUS.issuer, "github", RAISED), true);
  assert.equal(store.stale("w", STATUS.issuer, "github", RAISED), false);
  assert.deepEqual(store.today("w", STATUS.issuer, 20771, RAISED), { provider: "github", token: "f", day: 0 });
  store.spend("w", STATUS.issuer, "github", 0, 20771, RAISED);
  assert.deepEqual(store.today("w", STATUS.issuer, 20772, RAISED), { provider: "github", token: "n2", day: 20772 });
  // The answer fetched again keeps the first spent.
  store.save("w", STATUS.issuer, "github", [{ day: 20772, token: "n2" }], 20771, RAISED);
  assert.deepEqual(store.today("w", STATUS.issuer, 20771, RAISED), null);
  // A spent first stays spent across the renewal, and an answer of an
  // earlier epoch than the one kept is not kept.
  spentFirst.save("w", STATUS.issuer, "github", [{ day: 20772, token: "n2" }], 20771, RAISED);
  assert.equal(spentFirst.today("w", STATUS.issuer, 20771, RAISED), null);
  assert.equal(spentFirst.save("w", STATUS.issuer, "github", [{ day: 0, token: "f" }, { day: 20772, token: "d2" }], 20771, WINDOW), false);
  assert.deepEqual(spentFirst.today("w", STATUS.issuer, 20772, RAISED), { provider: "github", token: "n2", day: 20772 });
});

test("back from a renewed sign-in the day tokens alone are finished and the kept first token is claimed", async () => {
  const RAISED = { ...STATUS, day_key_epoch: 1, token_keys: [{ day: 0, key: "k0" }, { day: 20771, key: "e1" }, { day: 20772, key: "e2" }] };
  const finished = [];
  const app = claims({});
  app.tokens.finish = async (issuer, provider, keys, responses) => {
    finished.push(keys.map(key => key.day));
    return keys.map(({ day }) => ({ day, token: `${provider}-${day}-e1` }));
  };
  // Signed in before the epoch was raised; the first claim did not go
  // through, so its token is kept.
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }, { day: 20772, token: "github-20772" }], 20771, WINDOW);
  const before = await app.actions.view(RAISED, ["github"]);
  assert.deepEqual({ renew: before.renew, signable: before.signable, enrolled: before.enrolled, first: before.first, claimable: before.claimable },
    { renew: ["github"], signable: ["github"], enrolled: false, first: true, claimable: true });
  // With every place taken: it holds one, and is offered sign-in all the
  // same; a provider not used before is not.
  const full = await app.actions.view({ ...RAISED, places: 0 }, ["github", "x"]);
  assert.deepEqual(full.signable, ["github"]);
  const calls = [];
  globalThis.fetch = async (url, options) => {
    const body = options?.body && JSON.parse(options.body);
    calls.push({ url, body });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => RAISED };
    if (url.endsWith("/tokens")) return { ok: true, status: 200, json: async () => ({ start: 20771, tokens: "answer", first: false }) };
    if (url.endsWith("/redeem")) return { ok: true, status: 200, json: async () => ({ outcome: "paid" }) };
    throw new Error(`unexpected ${url}`);
  };
  await app.actions.resume("github");
  assert.deepEqual(finished, [[20772]]);
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-0"]);
  const after = await app.actions.view({ ...RAISED, today: 20772 }, ["github"]);
  assert.deepEqual({ renew: after.renew, signable: after.signable, enrolled: after.enrolled, tokens: after.tokens },
    { renew: [], signable: [], enrolled: true, tokens: { github: "day" } });
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20772, windowOf({ ...RAISED, today: 20772 })), { provider: "github", token: "github-20772-e1", day: 20772 });
});

test("back from a renewed sign-in on the campaign's last day the empty answer is kept with the first token", async () => {
  // The campaign's last day: a sign-in has no day tokens.
  const RAISED = { ...STATUS, today: 20772, day_key_epoch: 1, token_keys: [{ day: 0, key: "k0" }, { day: 20771, key: "e1" }, { day: 20772, key: "e2" }] };
  const raised = windowOf(RAISED);
  let answer = { start: 20772, tokens: "junk", first: false };
  const finished = [];
  const app = claims({});
  app.tokens.finish = async (issuer, provider, keys) => {
    finished.push(keys.map(key => key.day));
    throw new Error("no keys to finish with");
  };
  app.store.save("wallet-1", STATUS.issuer, "github", [{ day: 0, token: "github-0" }, { day: 20772, token: "github-20772" }], 20771, WINDOW);
  const calls = [];
  globalThis.fetch = async (url, options) => {
    const body = options?.body && JSON.parse(options.body);
    calls.push({ url, body });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => RAISED };
    if (url.endsWith("/tokens")) return { ok: true, status: 200, json: async () => answer };
    if (url.endsWith("/redeem")) return { ok: true, status: 200, json: async () => ({ outcome: "paid" }) };
    throw new Error(`unexpected ${url}`);
  };
  // An answer that holds responses where there can be none is not read,
  // and nothing is kept or claimed.
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Could not get coins");
  assert.equal(app.store.stale("wallet-1", STATUS.issuer, "github", raised), true);
  assert.equal(calls.filter(call => call.url.endsWith("/redeem")).length, 0);

  // The empty answer moves what is kept to the new epoch and claims the
  // kept first token; nothing is finished.
  answer = { start: 20772, tokens: "", first: false };
  await app.actions.resume("github");
  assert.deepEqual(finished, []);
  assert.equal(app.store.covers("wallet-1", STATUS.issuer, "github", raised), true);
  assert.equal(app.store.stale("wallet-1", STATUS.issuer, "github", raised), false);
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["github-0"]);
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20772, raised), null);
});

test("the pane asks a wallet signed in before a raised day-key epoch to sign in again", () => {
  const view = extra => ({ claimable: false, first: false, provider: null, enrolled: false, signable: ["github"], tokens: {}, covered: [], renew: ["github"], ...extra });
  const html = pane({ offers: offers({ providers: ["github"], amounts: { welcome: null, claim: 230, first: 800 } }), claims: view() });
  assert.deepEqual(buttons(html), ["Ask with GitHub"]);
  assert.match(html, /Sign in again to keep getting daily coins\./);
  // Without an old sign-in the usual words.
  assert.doesNotMatch(pane({ offers: offers({ providers: ["github"] }), claims: view({ renew: [] }) }), /Sign in again/);
});
