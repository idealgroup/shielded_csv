import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createECDH } from "node:crypto";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { createWithdrawRails } from "../../web/client/src/withdraw.js";
import { checkMode, payoutServer, preflight } from "./payouts.mjs";

const network = {
  chain: "main", sequencing: "validator", validator: "11".repeat(49),
  courier: "https://wallet.example/courier", withdraw: "https://wallet.example/bridge",
};
const policy = {
  network_id: "22".repeat(32), bridge: "33".repeat(32), address: "bc1p" + "q".repeat(58),
  gate_key: createECDH("secp384r1").generateKeys("hex", "compressed"),
  lightning_recipient: "44".repeat(32), lightning_mailbox: "55".repeat(32), lightning_identity: "66".repeat(32),
  bitcoin_budget_sats: 70000, lightning_budget_sats: 80000,
  opens: "2026-12-25", opens_at: "2026-12-25T08:00:00Z", epoch: "mainnet-1",
};

// The SDK checks signatures and request scope. These tests exercise what is
// approved for publication once the installed wallet has made that decision.
function fixture() {
  const standing = {
    address: policy.lightning_recipient, mailbox: policy.lightning_mailbox,
    courier: network.courier, card: false, amount: null, identity: policy.lightning_identity,
  };
  const wallet = {
    network_id: () => policy.network_id,
    usable_bridge_status: text => !!JSON.parse(text).lightning,
    usable_lightning_request: (net, request) => net === network && request.startsWith("signed-"),
    parse_request: () => standing,
  };
  const bridge = {
    network_id: policy.network_id, bridge: policy.bridge, receipt_key: network.validator,
    address: policy.address, payouts: "broadcast", lightning: "https://wallet.example/lightning",
    budget_sats: policy.bitcoin_budget_sats, opens: policy.opens, opens_at: policy.opens_at, depth: 1, min_value: 800, max_value: 20000,
    fees: { p2wpkh: 142, p2wsh: 154, p2tr: 154 }, scripts: ["p2tr", "p2wsh", "p2wpkh"],
    gate: {
      issuer: network.withdraw, epoch: policy.epoch, oembed: "https://publish.x.com/oembed",
      tokens: 8, require: ["@ShieldedCSV"], key: policy.gate_key,
    },
  };
  const lightning = {
    budget_sats: policy.lightning_budget_sats, daily_sats: 500000,
    network: "bitcoin", min_sats: 100, max_sats: 20000, fee_limit_sats: 10, retry_secs: 600,
    courier: network.courier, opens: policy.opens, opens_at: policy.opens_at, request: "signed-standing-request",
  };
  const answers = {
    "9560/health": () => new Response("OK"),
    "9575/health": () => new Response("OK"),
    "9560/status": () => Response.json(bridge),
    "9575/status": () => Response.json(lightning),
  };
  return { bridge, lightning, standing, wallet, answers, calls: [] };
}

async function serve(t, state, pins = policy, now = () => Date.parse(policy.opens_at)) {
  const server = payoutServer(state.wallet, network, pins, async (url, options) => {
    assert.equal(options.redirect, "error");
    assert.ok(options.signal instanceof AbortSignal);
    assert.equal(new URL(url).hostname, "127.0.0.3");
    const which = new URL(url).port + new URL(url).pathname;
    state.calls.push(which);
    return state.answers[which]();
  }, now);
  state.server = server;
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  return (path, options) => fetch(`http://127.0.0.1:${server.address().port}${path}`, options);
}

const deferred = { network_id: policy.network_id, withdrawals: "deferred" };

test("deferral requires explicit agreement, the launch network and no provider settings", async () => {
  const { wallet } = fixture();
  checkMode("deferred", deferred);
  checkMode("providers", policy);
  assert.throws(() => checkMode("providers", deferred));
  assert.throws(() => checkMode("deferred", policy));
  for (const changed of [
    { network_id: "55".repeat(32) }, { withdrawals: "off" }, { withdrawals: null },
    { address: policy.address }, { ...policy },
  ]) assert.throws(() => payoutServer(wallet, network, { ...deferred, ...changed }));
  assert.throws(() => payoutServer(wallet, network, { network_id: policy.network_id }));
  for (const changed of [{ chain: "test" }, { withdraw: "https://other.example/bridge" }]) {
    assert.throws(() => payoutServer(wallet, { ...network, ...changed }, deferred));
  }
  const calls = [];
  for (const mode of ["first", "upgrade"]) {
    await preflight(wallet, network, deferred, mode, url => calls.push(url));
  }
  assert.deepEqual(calls, []);
});

test("one wallet rediscovers providers after deferral, without a new network or an early opening", async t => {
  const state = fixture();
  const opening = Date.parse(policy.opens_at);
  let time = opening - 120000;
  let get = await serve(t, state, deferred, () => time);
  const rails = createWithdrawRails({
    url: "/bridge", fetch: (...args) => get(...args), usable: state.wallet.usable_bridge_status, clock: () => time,
  });
  await rails.check();
  assert.ok(rails.configured && !rails.available);
  const response = await get("/bridge/status");
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.deepEqual(await response.json(), { withdrawals: "deferred" });
  assert.equal((await get("/lightning/status")).status, 503);
  const stillDeferred = get;

  time = opening - 60000;
  get = await serve(t, fixture(), policy, () => time);
  await rails.recheck();
  assert.ok(!rails.available);
  time = opening;
  await rails.recheck();
  assert.ok(rails.available);
  assert.equal(await rails.lightning(), state.bridge.lightning);
  // Time alone never enables a site that has stayed in deferred mode.
  assert.deepEqual(await (await stillDeferred("/bridge/status")).json(), { withdrawals: "deferred" });
  assert.deepEqual(state.calls, []);
});

test("loopback and public probes require the approved mode even on upgrades", () => {
  const script = fileURLToPath(new URL("./check-discovery.py", import.meta.url));
  const disabled = { withdrawals: "deferred" };
  const scheduled = { bridge: "test", gate: {}, opens_at: policy.opens_at };
  for (const [mode, body, code, expected] of [
    ["deferred", disabled, 503, 0], ["deferred", {}, 503, 1], ["deferred", scheduled, 503, 1],
    ["deferred", { ...disabled, gate: {} }, 503, 1], ["deferred", disabled, 200, 1],
    ["providers", disabled, 503, 1], ["", scheduled, 503, 1], ["unknown", scheduled, 503, 1],
  ]) {
    for (const args of [["true"], ["false", "https://wallet.example/lightning"]]) {
      const [first, ...origin] = args;
      const result = spawnSync("python3", ["-I", script, JSON.stringify(body), String(code), first,
        "2026-12-18T08:00:00+00:00", ...origin], { env: { ...process.env, MAINNET_WITHDRAWALS: mode } });
      assert.equal(result.status, expected, result.stderr.toString());
    }
  }
});

test("the wallet gets recovery only until midnight Pacific, then both withdrawal routes", async t => {
  const state = fixture();
  const opening = Date.parse("2026-12-25T00:00:00-08:00");
  let time = opening - 1;
  const get = await serve(t, state, policy, () => time);
  const { bridge, gate } = state.bridge;
  assert.deepEqual(await (await get("/bridge/status")).json(), { bridge, gate, opens_at: policy.opens_at });
  assert.equal((await get("/lightning/status")).status, 503);
  for (const provider of [state.bridge, state.lightning]) {
    provider.paused = "offline";
    assert.deepEqual(await (await get("/bridge/status")).json(), { bridge, gate });
    assert.equal((await get("/lightning/status")).status, 503);
    delete provider.paused;
  }
  time = opening;
  assert.deepEqual(await (await get("/bridge/status")).json(), state.bridge);
  assert.deepEqual(await (await get("/lightning/status")).json(), state.lightning);
});

test("first-start probes distinguish scheduled closure from outage and premature opening", async t => {
  const state = fixture();
  const opening = Date.parse(policy.opens_at);
  let time = opening - 1;
  const get = await serve(t, state, policy, () => time);
  const probe = async (at, expected, first = true) => {
    const body = await (await get("/bridge/status")).text();
    const code = (await get("/lightning/status")).status;
    const script = fileURLToPath(new URL("./check-discovery.py", import.meta.url));
    const stamp = new Date(at).toISOString().replace("Z", "+00:00");
    for (const args of [[], [state.bridge.lightning]]) {
      const result = spawnSync("python3", ["-I", script, body, String(code), String(first), stamp, ...args],
                               { env: { ...process.env, MAINNET_WITHDRAWALS: "providers" } });
      assert.equal(result.status, expected, result.stderr.toString());
    }
  };
  await probe(time, 0);
  await probe(opening, 1);
  state.lightning.paused = "offline";
  await probe(time, 1);
  await probe(time, 0, false);
  delete state.lightning.paused;
  time = opening;
  await probe(opening - 1, 1);
  await probe(opening, 0);
});

test("only the wallet's two discovery routes are served, with no cached terms", async t => {
  const state = fixture();
  const get = await serve(t, state);
  assert.equal((await get("/bridge/claims")).status, 404);
  assert.equal((await get("/bridge/status?extra")).status, 404);
  assert.equal((await get("/bridge/status", { method: "POST" })).status, 405);
  assert.equal((await get("/lightning/status", { method: "OPTIONS" })).status, 204);
  assert.equal(state.calls.length, 0);
  const response = await get("/bridge/status");
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("access-control-allow-origin"), "*");
  assert.deepEqual(await response.json(), state.bridge);
  state.lightning.request = "signed-again";
  assert.deepEqual(await (await get("/lightning/status")).json(), state.lightning);
});

test("the installed network and independently approved policy must agree", () => {
  const { wallet } = fixture();
  for (const pins of [
    { opens_at: undefined }, { opens_at: "2026-12-25T00:00:00Z" },
    { opens: "2026-12-24" }, { epoch: "staging-4" }, { network_id: "55".repeat(32) },
    { closes: "2026-12-24" }, { closes: "2026-02-30" }, { address: "tb1q" + "a".repeat(38) },
    { bitcoin_budget_sats: 0 }, { lightning_budget_sats: undefined },
    { bridge: network.validator }, { gate_key: undefined }, { lightning_recipient: undefined }, { lightning_mailbox: undefined },
    { lightning_identity: undefined }, { lightning_identity: "6".repeat(63) },
  ]) assert.throws(() => payoutServer(wallet, network, { ...policy, ...pins }));
  for (const changed of [{ chain: "test" }, { withdraw: "https://other.example/bridge" }]) {
    assert.throws(() => payoutServer(wallet, { ...network, ...changed }, policy));
  }
});

test("a wrong bridge key, network or stand-in gate closes both rails and recovery", async t => {
  const state = fixture();
  const get = await serve(t, state);
  const original = structuredClone(state.bridge);
  for (const changed of [
    { bridge: network.validator }, { network_id: undefined }, { gate: undefined },
    ...[{ oembed: "http://127.0.0.1:9570/oembed" }, { epoch: "staging" }, { require: [] },
      { issuer: "https://other.example/bridge" }, { tokens: 1 }, { key: "02" + "ff".repeat(48) },
      { key: createECDH("secp384r1").generateKeys("hex", "compressed") }]
      .map(change => ({ gate: { ...original.gate, ...change } })),
  ]) {
    Object.assign(state.bridge, original, changed);
    assert.deepEqual(await (await get("/bridge/status")).json(), {});
    assert.equal((await get("/lightning/status")).status, 503);
  }
});

test("a paused, recording or changed bridge keeps claim recovery under its pinned key and gate", async t => {
  const state = fixture();
  const get = await serve(t, state);
  const original = structuredClone(state.bridge);
  const recovery = { bridge: original.bridge, gate: original.gate };
  for (const changed of [
    { paused: "holding payouts" }, { min_value: 1000 }, { budget_sats: 90000 }, { payouts: "recorded" },
    { address: undefined }, { receipt_key: policy.bridge }, { depth: 0 }, { max_value: 21000 },
    { opens_at: "2026-12-25T00:00:00Z" }, { opens_at: undefined },
    { scripts: ["p2tr"] }, { fees: {} }, { opens: undefined }, { closes: "2027-01-01" },
    { lightning: "https://other.example/lightning" },
  ]) {
    Object.assign(state.bridge, original, changed);
    assert.deepEqual(await (await get("/bridge/status")).json(), recovery);
    assert.equal((await get("/lightning/status")).status, 503);
  }
  Object.assign(state.bridge, original);
  state.wallet.usable_bridge_status = () => false;
  assert.deepEqual(await (await get("/bridge/status")).json(), recovery);
  state.wallet.usable_bridge_status = text => !!JSON.parse(text).lightning;
  // An unhealthy bridge with a matching status still serves recovery only.
  state.answers["9560/health"] = () => new Response("holding", { status: 503 });
  assert.deepEqual(await (await get("/bridge/status")).json(), recovery);
  assert.equal((await get("/lightning/status")).status, 503);
});

test("a held or mismatched Lightning service preserves token recovery only", async t => {
  const state = fixture();
  const get = await serve(t, state);
  const original = { ...state.lightning, paused: undefined, closes: undefined };
  for (const changed of [
    { opens_at: "2026-12-25T00:00:00Z" }, { opens_at: undefined },
    { budget_sats: 90000 }, { daily_sats: undefined }, { paused: "holding payouts" }, { network: "signet" }, { request: "unsigned" },
    { courier: "https://other.example/courier" }, { min_sats: 0 }, { max_sats: 100000 },
    { retry_secs: 1 }, { fee_limit_sats: 99 }, { closes: "2027-01-01" },
  ]) {
    Object.assign(state.lightning, original, changed);
    const { bridge, gate } = state.bridge;
    assert.deepEqual(await (await get("/bridge/status")).json(), { bridge, gate });
    assert.equal((await get("/lightning/status")).status, 503);
  }
  Object.assign(state.lightning, original);
  const standing = { ...state.standing };
  for (const changed of [
    { amount: 1 }, { card: true }, { courier: null }, { address: "55".repeat(32) }, { mailbox: "66".repeat(32) },
    // A provider re-signing the request under another account identity
    // keeps the address and mailbox, but its payout coins pay elsewhere.
    { identity: "77".repeat(32) }, { identity: null },
  ]) {
    Object.assign(state.standing, standing, changed);
    assert.equal((await get("/lightning/status")).status, 503);
  }
});

test("oversize, invalid or unavailable replies hide new withdrawals from the web app", async t => {
  const state = fixture();
  const get = await serve(t, state);
  const rails = createWithdrawRails({ url: "/bridge", fetch: get, usable: state.wallet.usable_bridge_status });
  await rails.check();
  assert.ok(rails.available);
  for (const reply of [
    () => new Response("OK", { status: 503 }),
    () => new Response("unexpected"),
    () => { throw new Error("offline"); },
  ]) {
    state.answers["9560/health"] = reply;
    await rails.check();
    assert.equal(rails.available, false);
    assert.ok(rails.configured);
  }
  state.answers["9560/health"] = () => new Response("OK");
  for (const reply of [
    () => new Response("broken JSON"),
    () => new Response(JSON.stringify(state.bridge) + " ".repeat(65536)),
    () => new Response(null, { status: 302 }),
  ]) {
    state.answers["9560/status"] = reply;
    assert.deepEqual(await (await get("/bridge/status")).json(), {});
  }
});

test("concurrent readers share one check and a later caller sees an outage", async t => {
  const state = fixture();
  const pending = Promise.withResolvers();
  state.answers["9575/health"] = () => pending.promise;
  const get = await serve(t, state);
  const entered = Promise.withResolvers();
  let count = 0;
  state.server.on("request", () => { if (++count === 2) entered.resolve(); });
  const reads = Promise.all([get("/bridge/status"), get("/lightning/status")]);
  await entered.promise;
  pending.resolve(new Response("OK"));
  assert.deepEqual((await reads).map(response => response.status), [200, 200]);
  assert.equal(state.calls.length, 4);
  state.answers["9575/health"] = () => new Response("holding", { status: 503 });
  assert.equal((await get("/lightning/status")).status, 503);
  assert.equal(state.calls.length, 8);
});

test("first start requires both providers, a routine upgrade only reports closed rails", async () => {
  const state = fixture();
  const fetch = async url => state.answers[new URL(url).port + new URL(url).pathname]();
  const check = mode => preflight(state.wallet, network, policy, mode, fetch);
  assert.deepEqual(await check("first"), []);
  assert.deepEqual(await check("upgrade"), []);
  await assert.rejects(check(undefined), /Usage/);
  await assert.rejects(preflight(state.wallet, { ...network, chain: "test" }, policy, "upgrade", fetch));

  for (const provider of [state.bridge, state.lightning]) {
    delete provider.opens_at;
    await assert.rejects(check("first"), /outside the launch policy/);
    provider.opens_at = policy.opens_at;
  }
  state.bridge.paused = "holding payouts";
  await assert.rejects(check("first"), /Bitcoin bridge/);
  assert.deepEqual(await check("upgrade"), [
    "Bitcoin bridge unavailable or outside the launch policy: new withdrawals are closed.",
    "Claim recovery remains available from the bridge.",
  ]);
  delete state.bridge.paused;
  state.answers["9575/health"] = () => { throw new Error("offline"); };
  await assert.rejects(check("first"), /Lightning service/);
  assert.equal((await check("upgrade")).length, 2);
  state.answers["9560/status"] = () => new Response("down", { status: 503 });
  assert.deepEqual(await check("upgrade"), [
    "Bitcoin bridge unavailable or outside the launch policy: new withdrawals are closed.",
    "Lightning service unavailable or outside the launch policy: new withdrawals are closed.",
    "The bridge offers no claim recovery now.",
  ]);
});

const wasm = new URL("../../web/client/pkg/glass_wallet_bg.wasm", import.meta.url);
test("the compiled wallet accepts the adapter's gate and rejects an incomplete status",
  { skip: !existsSync(wasm) && "build web/client/pkg to exercise the wallet" }, async () => {
    const { default: init, GlassWallet } = await import("../../web/client/pkg/glass_wallet.js");
    await init({ module_or_path: await readFile(wasm) });
    assert.equal(GlassWallet.usable_bridge_status('{"withdrawals":"deferred"}'), false);
    const { bridge } = fixture();
    bridge.bridge = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
    assert.equal(GlassWallet.usable_bridge_status(JSON.stringify(bridge)), true);
    delete bridge.lightning;
    assert.equal(GlassWallet.usable_bridge_status(JSON.stringify(bridge)), false);
    assert.equal(typeof GlassWallet.usable_lightning_request, "function");
  });
