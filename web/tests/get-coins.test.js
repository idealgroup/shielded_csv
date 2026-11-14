import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transformSync } from "esbuild";
import { createGetCoinsAction, createFaucetActions, createTokenStore, discoverFaucetActions } from "../client/src/get-coins.js";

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
      if (name.includes("get-coins")) return { createFaucetActions, createTokenStore, discoverFaucetActions };
      if (name.includes("private-info")) return { PrivateSignInInfo: () => null };
      if (name.includes("private-prover")) return { proveSignIn: async () => { throw new Error("no prover"); }, verifySignIn: async () => false };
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

// A faucet with claim tokens: its status, and a wallet whose requests and
// tokens are plain strings naming what they were made for.
const STATUS = { providers: ["github", "google", "x"], issuer: "https://faucet.test", today: 20771,
  token_keys: [{ day: 20770, key: "k0" }, { day: 20771, key: "k1" }, { day: 20772, key: "k2" }] };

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
  for (const provider of ["github", "google", "x"]) await app.actions.signIn(provider);
  // A request for today and each day after it, of those published.
  assert.deepEqual(app.destinations, ["github", "google", "x"].map(p => `/faucet/login/${p}?tokens=ask:${p}:2&first=20771`));
  assert.deepEqual(app.busy, [true, false, true, false, true, false]);
  assert.equal(app.results.at(-1).title, "Opening sign-in…");
  assert.equal(requested, 0);
  assert.ok(calls.every(call => call.url === "/faucet/status"));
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

test("the private Google sign-in is offered only by a faucet that has it", async () => {
  const plain = await discover({ status: { providers: ["github"] } });
  assert.deepEqual(plain.providers, ["github"]);
  const both = await discover({ status: { providers: ["google"], private_google: { client_id: "client" } } });
  assert.deepEqual(both.providers, ["google", "google-private"]);
  const only = await discover({ status: { providers: [], private_google: { client_id: "client" } } });
  assert.deepEqual(only.providers, ["google-private"]);
});

test("a private sign-in takes a nonce for the wallet's requests and goes to Google, not the faucet", async () => {
  const google = { client_id: "client-1", auth_url: "https://accounts.test/auth", keys_url: "https://accounts.test/certs" };
  const calls = [];
  globalThis.fetch = async (url, options) => {
    calls.push({ url, body: options?.body && JSON.parse(options.body) });
    if (url.endsWith("/status")) return { ok: true, status: 200, json: async () => ({ ...STATUS, private_google: google }) };
    if (url.endsWith("/private/google/nonce")) return { ok: true, status: 200, json: async () => ({ nonce: "nonce-1", expiry: 1234 }) };
    throw new Error(`unexpected ${url}`);
  };
  const session = memory();
  const app = claims({ session, origin: "https://wallet.test" });
  await app.actions.signIn("google-private");
  assert.deepEqual(calls.at(-1), { url: "/faucet/private/google/nonce", body: { tokens: "ask:google:2", first: 20771 } });
  const to = new URL(app.destinations[0]);
  assert.equal(to.origin + to.pathname, "https://accounts.test/auth");
  assert.deepEqual(Object.fromEntries(to.searchParams), { client_id: "client-1", response_type: "id_token", scope: "openid",
    redirect_uri: "https://wallet.test/private/", nonce: "nonce-1", prompt: "select_account" });
  // What the proving page needs, and nothing of the wallet's but its
  // blinded requests.
  assert.deepEqual(JSON.parse(session.getItem("glass_private_login")),
    { keys: "https://accounts.test/certs", tokens: "ask:google:2", first: 20771, nonce: "nonce-1", expiry: 1234 });
  assert.equal(app.busy.at(-1), false);

  // A faucet without it, or one that refuses the nonce, starts nothing.
  faucetApi();
  const without = claims({ session: memory(), origin: "https://wallet.test" });
  await without.actions.signIn("google-private");
  assert.deepEqual(without.destinations, []);
  assert.equal(without.results.at(-1).title, "Could not start sign-in");
});

// A tab back from Google: what /private/ and the sign-in's start left in
// its session, a prover, and a faucet answering the join.
function returned({ fragment = "id_token=the.signed.token&authuser=0", pending = { keys: "https://accounts.test/certs", tokens: "ask:google:2", first: 20771, nonce: "nonce-1", expiry: 1234 }, join = [200, { outcome: "issued" }], prove } = {}) {
  const session = memory();
  if (fragment !== null) session.setItem("glass_private_return", fragment);
  if (pending) session.setItem("glass_private_login", JSON.stringify(pending));
  const proved = [], joined = [];
  const calls = faucetApi({ recorded: new Set(["ask:google:3"]) });
  const api = globalThis.fetch;
  globalThis.fetch = async (url, options) => {
    if (!url.endsWith("/private/google/join")) return api(url, options);
    joined.push(JSON.parse(options.body));
    return { ok: join[0] === 200, status: join[0], json: async () => join[1] };
  };
  const app = claims({ session, prove: prove ?? (async asked => { proved.push(asked); return { proof: "cHJvb2Y=", public_inputs: ["0x01"] }; }) });
  return { app, session, proved, joined, calls };
}

test("back from Google a private sign-in is proved in the background, then claimed as after a login", async () => {
  const { app, session, proved, joined, calls } = returned();
  await app.actions.provePrivate();
  // The prover gets the token, the nonce it must carry and the key list.
  assert.deepEqual(proved, [{ jwt: "the.signed.token", nonce: "nonce-1", keys: "https://accounts.test/certs" }]);
  // The faucet gets the proof and the token requests, and never the token.
  assert.deepEqual(joined, [{ tokens: "ask:google:2", first: 20771, expiry: 1234, proof: "cHJvb2Y=", public_inputs: ["0x01"] }]);
  assert.ok(!JSON.stringify(calls.map(call => call.body)).includes("the.signed.token"));
  assert.deepEqual(app.results.map(result => result.title), ["Proving your sign-in…", "Getting coins…", "Coins on the way"]);
  // Each notice of a private sign-in is marked for Find out more, and the
  // proof is handed over once made.
  assert.ok(app.results.every(result => result.private === true));
  assert.deepEqual(calls.filter(call => call.url.endsWith("/redeem")).map(call => call.body.token), ["google-20771"]);
  // One Google account either way: the ordinary Google login is no longer
  // offered once the private one has this period's tokens.
  assert.deepEqual(await app.actions.view(STATUS, ["github", "google", "google-private"]), { claimable: false, signable: ["github"] });
  // Nothing of the sign-in is left in the tab.
  assert.equal(session.getItem("glass_private_return"), null);
  assert.equal(session.getItem("glass_private_login"), null);
  assert.deepEqual(app.busy, [true, false]);
  assert.deepEqual(app.destinations, []);
});

test("a private sign-in that cannot be proved or is refused says why and keeps nothing", async () => {
  const failing = reason => async () => { throw Object.assign(new Error(reason), { reason }); };
  for (const [options, title, description] of [
    [{ fragment: "error=access_denied" }, "Sign-in cancelled"],
    [{ fragment: null }, "The sign-in expired"],
    [{ pending: null }, "The sign-in expired"],
    [{ prove: failing("expired") }, "The sign-in expired"],
    [{ prove: failing("timeout") }, "Could not sign in", /too long/],
    [{ prove: failing("error") }, "Could not sign in", /Try again/],
    [{ join: [403, { outcome: "proof" }] }, "Could not sign in", /did not accept the proof/],
    [{ join: [403, { outcome: "key" }] }, "Could not sign in", /key the faucet knows/],
    [{ join: [400, { outcome: "expired" }] }, "The sign-in expired"],
    [{ join: [409, { outcome: "claimed", next: Date.now() / 1000 + 3 * 86400 }] }, "This account is claiming in another wallet", /in 3 days/],
    [{ join: [502, null] }, "Could not sign in"],
  ]) {
    const { app, session, calls } = returned(options);
    await app.actions.provePrivate();
    const result = app.results.at(-1);
    assert.equal(result.title, title, JSON.stringify(options));
    assert.equal(result.error, true);
    if (description) assert.match(result.description, description);
    assert.equal(calls.filter(call => call.url.endsWith("/redeem")).length, 0);
    assert.equal(session.getItem("glass_private_return"), null);
    assert.equal(app.busy.at(-1), false);
  }
});

test("back from a sign-in the month's tokens are kept and today's is claimed at once", async () => {
  const calls = faucetApi({ recorded: new Set(["ask:github:3"]) });
  const app = claims();
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Coins on the way");
  const redeemed = calls.filter(call => call.url.endsWith("/redeem"));
  assert.deepEqual(redeemed.map(call => call.body), [{ token: "github-20771", request: "saved+request" }]);
  // Today's is spent, yesterday's was never kept, tomorrow's waits.
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20771), null);
  assert.equal(app.store.today("wallet-1", STATUS.issuer, 20770), null);
  assert.deepEqual(app.store.today("wallet-1", STATUS.issuer, 20772), { provider: "github", token: "github-20772" });
  assert.deepEqual(await app.actions.view(STATUS, STATUS.providers), { claimable: false, signable: ["google", "x"] });
  // The next day: a claim with no sign-in and no token fetch.
  calls.length = 0;
  faucetApi({ status: { ...STATUS, today: 20772 } });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Coins on the way");
  assert.deepEqual(app.destinations, []);
  // The period is over: the provider is offered again.
  assert.deepEqual(await app.actions.view({ ...STATUS, today: 20773 }, ["github"]), { claimable: false, signable: ["github"] });
});

test("a sign-in the faucet has no record of reports the failure and keeps nothing", async () => {
  faucetApi();
  const app = claims();
  await app.actions.resume("github");
  assert.equal(app.results.at(-1).title, "Could not get coins");
  assert.match(app.results.at(-1).description, /did not complete/);
  assert.deepEqual(await app.actions.view(STATUS, ["github"]), { claimable: false, signable: ["github"] });
});

test("a claim the faucet could not pay keeps its token, and one it does not know is dropped", async () => {
  let answer = [503, "empty"];
  faucetApi({ recorded: new Set(["ask:x:3"]), redeem: () => answer });
  const app = claims();
  await app.actions.resume("x");
  assert.equal(app.results.at(-1).title, "The faucet is empty");
  assert.deepEqual(await app.actions.view(STATUS, ["x"]), { claimable: true, signable: [] });
  answer = [409, "spent"];
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Already claimed today");
  assert.deepEqual(await app.actions.view(STATUS, ["x"]), { claimable: false, signable: [] });
  // The faucet started afresh: tomorrow's token is no longer its own.
  const tomorrow = { ...STATUS, today: 20772 };
  answer = [400, "token"];
  faucetApi({ status: tomorrow, redeem: () => answer });
  await app.actions.claim();
  assert.equal(app.results.at(-1).title, "Sign in again");
  assert.deepEqual(await app.actions.view(tomorrow, ["x"]), { claimable: false, signable: ["x"] });
  assert.equal(app.busy.at(-1), false);
});

test("a restored wallet quietly fetches the tokens its earlier sign-ins got", async () => {
  const calls = faucetApi({ recorded: new Set(["ask:google:3"]) });
  const app = claims();
  await app.actions.restore(STATUS, ["github", "google"]);
  assert.deepEqual(app.results, []);
  assert.deepEqual(app.busy, []);
  assert.deepEqual(calls.map(call => call.body), [{ tokens: "ask:github:3", first: 20770 }, { tokens: "ask:google:3", first: 20770 }]);
  assert.deepEqual(await app.actions.view(STATUS, ["github", "google"]), { claimable: true, signable: ["github"] });
  // A covered provider is not asked again, nor one already asked today.
  calls.length = 0;
  await app.actions.restore(STATUS, ["github", "google"]);
  assert.deepEqual(calls, []);
  // The next day the one still without tokens is asked once more.
  await app.actions.restore({ ...STATUS, today: 20772 }, ["github", "google"]);
  assert.deepEqual(calls.map(call => call.body.tokens), ["ask:github:3"]);
});

test("the two Google sign-ins share one set of tokens, fetched once", async () => {
  const calls = faucetApi({ recorded: new Set(["ask:google:3"]) });
  const app = claims();
  // Signed in with the ordinary Google login: the private one adds nothing.
  await app.actions.resume("google");
  assert.deepEqual(await app.actions.view(STATUS, ["google", "google-private", "x"]), { claimable: false, signable: ["x"] });
  // A restored wallet asks once for Google, not once for each sign-in.
  calls.length = 0;
  const other = claims();
  await other.actions.restore(STATUS, ["google", "google-private"]);
  assert.deepEqual(calls.map(call => call.body.tokens), ["ask:google:3"]);
});

test("kept tokens belong to one wallet and one faucet", () => {
  const store = createTokenStore({ storage: memory() });
  store.save("wallet-1", "faucet-a", "github", [{ day: 5, token: "t5" }, { day: 6, token: "t6" }], 5);
  assert.deepEqual(store.today("wallet-1", "faucet-a", 5), { provider: "github", token: "t5" });
  assert.equal(store.today("wallet-2", "faucet-a", 5), null);
  assert.equal(store.today("wallet-1", "faucet-b", 5), null);
  // Fetching the same tokens again does not bring back a spent day.
  store.spend("wallet-1", "faucet-a", "github", 5);
  store.save("wallet-1", "faucet-a", "github", [{ day: 5, token: "t5" }, { day: 6, token: "t6" }], 5);
  assert.equal(store.today("wallet-1", "faucet-a", 5), null);
  assert.ok(store.covers("wallet-1", "faucet-a", "github", 6));
  assert.ok(!store.covers("wallet-1", "faucet-a", "github", 7));
  // Another wallet's sign-in replaces what is kept.
  store.save("wallet-2", "faucet-a", "x", [{ day: 6, token: "u6" }], 6);
  assert.equal(store.today("wallet-1", "faucet-a", 6), null);
});

test("with today's token kept the chooser offers Claim coins and only the providers not yet used", () => {
  const { GetCoinsControls } = components();
  const html = renderToStaticMarkup(React.createElement(GetCoinsControls, { providers: ["github", "google"], signable: ["google"], claimable: true, welcome: false }));
  assert.match(html, />Claim coins</);
  assert.match(html, />Google</);
  assert.doesNotMatch(html, />GitHub</);
  const done = renderToStaticMarkup(React.createElement(GetCoinsControls, { providers: ["github"], signable: [], claimable: false, welcome: false }));
  assert.match(done, /Come back tomorrow/);
  assert.doesNotMatch(done, />Claim coins<|>GitHub</);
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
