import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { build } from "esbuild";
import { JSDOM, VirtualConsole } from "jsdom";
import init, { destination } from "../client/pkg/glass_faucet.js";
import initWallet, { GlassWallet } from "../client/pkg/glass_wallet.js";

const address = "3c".repeat(32);
const courier = "https://dev-wallet.example/courier";
const faucet = "https://dev-faucet.example/faucet";
const pendingKey = "glass_direct_faucet_signin";

test("direct claim destinations are the network's own signed requests", async () => {
  await init({ module_or_path: await readFile(new URL("../client/pkg/glass_faucet_bg.wasm", import.meta.url)) });
  await initWallet({ module_or_path: await readFile(new URL("../client/pkg/glass_wallet_bg.wasm", import.meta.url)) });
  // A wallet needs a browser store; nothing is fetched.
  globalThis.Window = class { static [Symbol.hasInstance](value) { return value === globalThis; } };
  globalThis.window = globalThis;
  const saved = new Map();
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  globalThis.fetch = async () => { throw new Error("offline"); };
  const network = {
    publisher: "http://publisher.invalid", courier, chain: "local", uniqueness_window: 200, max_anchor_age: 100,
    publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
  };
  const { wallet } = await GlassWallet.create(network);
  try {
    const request = await wallet.new_request();
    assert.match(request, /^rscsv1/);
    assert.equal(destination(request, network), request);
    assert.throws(() => destination(request, { ...network, courier: "https://another.example/courier" }), /different courier/);
    // A bare address is no payment destination, and neither is other text.
    assert.throws(() => destination(address, network), /encoding|checksum/);
    assert.throws(() => destination("unrecognized address", network), /encoding|checksum/);
    assert.throws(() => destination(request, { ...network, marker: "abcd" }), /deployment/);
    // The chain prefix must also match.
    assert.throws(() => destination(request, { ...network, chain: "main" }));
    assert.throws(() => destination(request, { ...network, chain: "signet" }), /chain must be/);
  } finally { wallet.free(); }
});

test("direct sign-in preserves the destination and retries redemption after the OAuth return", async () => {
  const bundle = await build({
    entryPoints: [new URL("../client/src/faucet-page.jsx", import.meta.url).pathname],
    bundle: true, write: false, jsx: "automatic", format: "iife",
    define: { "process.env.NODE_ENV": '"production"' },
    logOverride: { "module-level-directive": "silent" },
    plugins: [{
      name: "mock-claim-crypto",
      setup(builder) {
        builder.onResolve({ filter: /glass_faucet(_bg\.wasm|\.js)$/ }, ({ path }) => ({ path, namespace: "claim" }));
        builder.onLoad({ filter: /.*/, namespace: "claim" }, ({ path }) => ({
          contents: path.endsWith(".wasm") ? "export default ''" : `
            export default () => {};
            export const destination = (value, { chain }) => {
              if (value !== "${address}" || chain !== "test") throw Error("Invalid address");
              return value;
            };
            export const token_requests = (key, _issuer, provider) => "blinded-" + provider + "-" + Array.from(key.slice(0, 2), byte => byte.toString(16).padStart(2, "0")).join("");
            export const finish_tokens = () => [{ day: 0, token: "claim-token" }, { day: 101, token: "day-token" }];
          `,
        }));
      },
    }],
  });

  const network = {
    faucet, courier, chain: "test", faucet_wallet_origin: new URL(courier).origin,
  };
  const status = {
    issuer: faucet, campaign: { start: 100, days: 14 }, today: 100, providers: ["github", "x"],
    token_keys: [{ day: 0, key: "day-key" }], first_amount: 800, amount: 230,
  };
  // What the mocked claim crypto asks the faucet for with a claim key, and
  // where that key's tokens are kept under the status's signing key.
  const blinded = (provider, key) => `blinded-${provider}-${key.slice(0, 4)}`;
  const kept = (key, signing = "day-key") => `glass_direct_faucet_tokens_${signing}.${key.slice(0, 16)}`;
  const waitFor = async find => {
    for (let i = 0; i < 100; i++) {
      const value = find();
      if (value) return value;
      await delay(10);
    }
    assert.fail("Expected faucet UI state did not appear");
  };
  const assertPayout = (window, amount) => {
    const heading = window.document.querySelector("h1");
    assert.equal(heading.textContent, "Shielded CSV Faucet");
    const payout = heading.nextElementSibling;
    assert.equal(payout.textContent, `₿ ${amount}`);
    assert.ok(payout.nextElementSibling.querySelector("input"));
  };
  const button = (window, label) => Array.from(window.document.querySelectorAll("button"))
    .find(element => element.textContent === label && !element.disabled);
  const open = (query, fetch, saved) => {
    const dom = new JSDOM(`<div id="root"></div><script id="network" type="application/json">${JSON.stringify(network)}</script>`, {
      url: `https://dev-faucet.example/${query}`, runScripts: "outside-only", virtualConsole: new VirtualConsole(),
      pretendToBeVisual: true,
    });
    const { window } = dom;
    window.navigator.locks = { request: async (_name, action) => action() };
    window.fetch = fetch;
    if (saved) {
      window.localStorage.setItem("glass_direct_faucet_keys", JSON.stringify([{ key: saved.key, provider: "github", at: 1 }, ...(saved.stray ?? [])]));
      if (saved.pending) window.sessionStorage.setItem(pendingKey, saved.pending);
      if (saved.tokens) window.localStorage.setItem(kept(saved.key), JSON.stringify({ ...saved.tokens, owner: `day-key.${saved.key.slice(0, 16)}` }));
    }
    window.eval(bundle.outputFiles[0].text);
    return dom;
  };

  let offered = status, held = null;
  const first = open("", async url => {
    if (url === `${faucet}/tokens`) return new Response(null, { status: 404 });
    assert.equal(url, `${faucet}/status`);
    const answer = offered;
    await held;
    return Response.json(answer);
  });
  let saved;
  try {
    const { window } = first;
    const input = await waitFor(() => window.document.querySelector("input"));
    Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, address);
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    const signIn = await waitFor(() => button(window, "Sign in with GitHub"));
    assertPayout(window, 800);
    signIn.click();
    saved = { pending: await waitFor(() => window.sessionStorage.getItem(pendingKey)) };
    saved.key = JSON.parse(saved.pending).key;
    assert.match(saved.key, /^[0-9a-f]{64}$/);
    assert.deepEqual(JSON.parse(saved.pending), { provider: "github", request: address, key: saved.key });
    // The sign-in's key is kept before the page leaves with it.
    const keys = () => JSON.parse(window.localStorage.getItem("glass_direct_faucet_keys")).map(({ key, provider }) => ({ key, provider }));
    assert.deepEqual(keys(), [{ key: saved.key, provider: "github" }]);

    // Back from the provider restores the page it left, which is free again.
    assert.equal(button(window, "Sign in with GitHub"), undefined, "the page leaving for a sign-in is busy");
    window.dispatchEvent(new window.PageTransitionEvent("pageshow", { persisted: true }));
    await waitFor(() => button(window, "Sign in with GitHub"));

    // A tab shown again reads the faucet's status again.
    offered = { ...status, providers: ["x"], first_amount: 900 };
    window.document.dispatchEvent(new window.Event("visibilitychange"));
    await waitFor(() => !button(window, "Sign in with GitHub"));
    assert.ok(button(window, "Sign in with X"));
    assertPayout(window, 900);

    // A slow answer does not land on top of a later one.
    let release;
    held = new Promise(resolve => { release = resolve; });
    offered = status;
    window.document.dispatchEvent(new window.Event("visibilitychange"));
    await delay(20);
    held = null;
    offered = { ...status, providers: ["x"] };
    window.document.dispatchEvent(new window.Event("visibilitychange"));
    await delay(50);
    release();
    await delay(100);
    assert.ok(button(window, "Sign in with X"));
    assert.equal(button(window, "Sign in with GitHub"), undefined);
    // The faucet knows nothing of the sign-in yet, but its key is young: it
    // may still be at the provider, and is kept.
    assert.deepEqual(keys(), [{ key: saved.key, provider: "github" }]);
  } finally {
    first.window.close();
  }

  const redemptions = [];
  const second = open("?faucet=issued&provider=github", async (url, options) => {
    if (url === `${faucet}/status`) return Response.json(status);
    if (url === `${faucet}/tokens`) {
      assert.deepEqual(JSON.parse(options.body), { tokens: blinded("github", saved.key) });
      return Response.json({ start: 100, tokens: "signed" });
    }
    assert.equal(url, `${faucet}/redeem`);
    redemptions.push(JSON.parse(options.body));
    return Response.json({ outcome: redemptions.length === 1 ? "busy" : "paid" });
  }, saved);
  try {
    const { window } = second;
    const retry = await waitFor(() => redemptions.length && button(window, "Retry claim"));
    assertPayout(window, 800);
    assert.equal(window.document.querySelector("input").value, address);
    assert.equal(window.location.search, "");
    retry.click();
    await waitFor(() => window.document.querySelector("strong")?.textContent === "Coins on the way");
    assert.equal(window.sessionStorage.getItem(pendingKey), null);
    assert.deepEqual(redemptions, Array(2).fill({ token: "claim-token", request: address }));
  } finally {
    second.window.close();
  }

  const issue = (url, options, extra = { places: 0 }) => {
    if (url === `${faucet}/status`) return Response.json({ ...status, ...extra });
    if (url !== `${faucet}/tokens`) return null;
    return JSON.parse(options.body).tokens.startsWith("blinded-github")
      ? Response.json({ start: 100, tokens: "signed" }) : new Response(null, { status: 404 });
  };

  // A sign-in the faucet recorded, whose tab closed before it came back, is
  // recovered with that sign-in's key, with no place left for a new one.
  // A lookup the faucet did not answer is made again when the tab is shown.
  let down = true, lookups = 0, rotated = false;
  const third = open("", async (url, options) => {
    if (url === `${faucet}/tokens` && (lookups++, down)) return new Response(null, { status: 503 });
    if (url === `${faucet}/status` && rotated) return Response.json({ ...status, places: 0, token_keys: [{ day: 0, key: "next-key" }] });
    return issue(url, options) ?? assert.fail(url);
  }, { key: saved.key, stray: [{ key: "ab".repeat(32), provider: "x", at: 1 }] });
  try {
    const labels = () => Array.from(third.window.document.querySelectorAll("button"), element => element.textContent);
    // Both sign-ins keep their buttons, never greyed, also with no place
    // left: the faucet turns a sign-in away itself.
    await waitFor(() => lookups && labels().length === 2);
    assert.deepEqual(labels(), ["Sign in with GitHub", "Sign in with X"]);
    const field = third.window.document.querySelector("input");
    Object.getOwnPropertyDescriptor(third.window.HTMLInputElement.prototype, "value").set.call(field, address);
    field.dispatchEvent(new third.window.Event("input", { bubbles: true }));
    await waitFor(() => button(third.window, "Sign in with GitHub") && button(third.window, "Sign in with X"));
    down = false;
    third.window.document.dispatchEvent(new third.window.Event("visibilitychange"));
    await waitFor(() => labels().includes("Claim with GitHub"));
    assert.deepEqual(labels(), ["Claim with GitHub", "Sign in with X"]);
    // An old key the faucet has nothing for is dropped; one with tokens stays.
    await waitFor(() => JSON.parse(third.window.localStorage.getItem("glass_direct_faucet_keys")).length === 1);
    assert.equal(JSON.parse(third.window.localStorage.getItem("glass_direct_faucet_keys"))[0].key, saved.key);

    // An answered lookup is not made again, until the signing key changes:
    // then the new key's tokens are kept apart from the old key's.
    const answered = lookups;
    third.window.document.dispatchEvent(new third.window.Event("visibilitychange"));
    await delay(50);
    assert.equal(lookups, answered);
    rotated = true;
    third.window.document.dispatchEvent(new third.window.Event("visibilitychange"));
    await waitFor(() => third.window.localStorage.getItem(kept(saved.key, "next-key")));
    assert.equal(JSON.parse(third.window.localStorage.getItem(kept(saved.key))).owner, `day-key.${saved.key.slice(0, 16)}`);
  } finally {
    third.window.close();
  }

  // Back from a sign-in whose token another destination has had, nothing
  // was paid here and nothing is left to retry.
  const refused = [];
  const fourth = open("?faucet=issued&provider=github", async (url, options) => {
    const answer = issue(url, options, {});
    if (answer) return answer;
    refused.push(JSON.parse(options.body));
    return Response.json({ outcome: "spent" });
  }, saved);
  try {
    const { window } = fourth;
    await waitFor(() => window.document.querySelector("strong")?.textContent === "Already claimed");
    assert.equal(window.sessionStorage.getItem(pendingKey), null);
    assert.equal(button(window, "Retry claim"), undefined);
    assert.equal(refused.length, 1);
    // The claimed sign-in keeps its button, live: another account, with a
    // claim key of its own, brings its own claims.
    const again = await waitFor(() => button(window, "Sign in with GitHub"));
    assert.ok(button(window, "Sign in with X"));
    again.click();
    const next = JSON.parse(await waitFor(() => window.sessionStorage.getItem(pendingKey)));
    assert.match(next.key, /^[0-9a-f]{64}$/);
    assert.notEqual(next.key, saved.key);
    assert.deepEqual(JSON.parse(window.localStorage.getItem("glass_direct_faucet_keys")).map(entry => entry.key), [saved.key, next.key]);
  } finally {
    fourth.window.close();
  }

  // Back late from a sign-in whose first token is spent, on a later day: the
  // day's token is not spent on the address saved for the first claim.
  const fifth = open("?faucet=issued&provider=github", async (url, options) => {
    if (url === `${faucet}/status`) return Response.json({ ...status, today: 101 });
    return issue(url, options) ?? assert.fail(url);
  }, { ...saved, tokens: { issuer: faucet, held: { github: { campaign: 100, key: "day-key", tokens: [], first: true } } } });
  try {
    const { window } = fifth;
    await waitFor(() => window.document.querySelector("strong")?.textContent === "Already claimed");
    // Each method is a button of its own under the field, with no drop-down.
    await waitFor(() => button(window, "Claim with GitHub"));
    assert.ok(button(window, "Sign in with X"));
    assertPayout(window, 230);
    assert.equal(window.document.querySelector("select"), null);
    assert.equal(window.sessionStorage.getItem(pendingKey), null);
  } finally {
    fifth.window.close();
  }

  // With daily claims off the same key, holding only that day's token,
  // offers a sign-in, not a claim, and shows what a first claim pays; the
  // day's token stays kept for when daily claims come back.
  const paused = open("", async (url, options) => {
    if (url === `${faucet}/status`) return Response.json({ ...status, today: 101, daily_claims: false });
    return issue(url, options) ?? assert.fail(url);
  }, { ...saved, tokens: { issuer: faucet, held: { github: { campaign: 100, key: "day-key", day: 100, tokens: [{ day: 101, token: "day-token" }], first: true } } } });
  try {
    const { window } = paused;
    await waitFor(() => button(window, "Sign in with GitHub"));
    await delay(50);
    assert.equal(button(window, "Claim with GitHub"), undefined);
    assert.ok(button(window, "Sign in with X"));
    assertPayout(window, 800);
    assert.match(window.localStorage.getItem(kept(saved.key)), /day-token/);
  } finally {
    paused.window.close();
  }

  // On a repeating campaign the next window's date shows once signed in for
  // the window under way, and stays after the day's claim, while later
  // days' tokens are still kept; not before any sign-in.
  const repeating = { ...status, campaign: { start: 100, days: 14, repeat: true } };
  const renewal = window => Array.from(window.document.querySelectorAll("p"))
    .find(element => element.textContent.startsWith("Next reward on"))?.textContent;
  const sixth = open("", async url => {
    if (url === `${faucet}/status`) return Response.json(repeating);
    return new Response(null, { status: 404 });
  });
  try {
    const { window } = sixth;
    await waitFor(() => Array.from(window.document.querySelectorAll("button"))
      .some(element => element.textContent === "Sign in with GitHub"));
    await delay(50);
    assert.equal(renewal(window), undefined);
  } finally {
    sixth.window.close();
  }
  const seventh = open("?faucet=issued&provider=github", async (url, options) => {
    if (url === `${faucet}/status`) return Response.json(repeating);
    if (url === `${faucet}/tokens`) return Response.json({ start: 100, tokens: "signed" });
    assert.equal(url, `${faucet}/redeem`);
    assert.deepEqual(JSON.parse(options.body), { token: "claim-token", request: address });
    return Response.json({ outcome: "paid" });
  }, saved);
  try {
    const { window } = seventh;
    await waitFor(() => window.document.querySelector("strong")?.textContent === "Coins on the way");
    assert.equal(await waitFor(() => renewal(window)), "Next reward on 25 April.");
    // Nothing is left to claim today.
    assert.equal(button(window, "Claim with GitHub"), undefined);
  } finally {
    seventh.window.close();
  }
});
