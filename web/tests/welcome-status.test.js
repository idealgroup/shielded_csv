import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import http from "node:http";
import { once } from "node:events";
import test from "node:test";
import crypto from "node:crypto";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "../client/src/argon2-key.js";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const CAPTCHA_KEY = "welcome-status-test-key";
const STATUS_KEY = crypto.createHmac("sha256", CAPTCHA_KEY).update("welcome-status").digest("hex");
const requestData = request => ({ request: crypto.createHash("sha256").update(request).digest("hex") });

// Use the real signature and proof verifier with cheap test-only work.
async function proof(request, { secret = STATUS_KEY, expiresAt = new Date(Date.now() + 600_000) } = {}) {
  const challenge = await createChallenge({ algorithm: "ARGON2ID", cost: 1, memoryCost: 8, counter: 0,
    deriveKey, data: requestData(request), expiresAt, hmacSignatureSecret: secret });
  const solution = await solveChallenge({ challenge, deriveKey });
  assert.ok(solution);
  return { challenge, solution };
}
const lookup = async (call, request) => call("/welcome-status", { request, ...await proof(request) });

async function app(t, welcomeUrl, { trustProxy = false } = {}) {
  const reserve = http.createServer();
  reserve.listen(0, "127.0.0.1"); await once(reserve, "listening");
  const port = reserve.address().port;
  await new Promise(resolve => reserve.close(resolve));
  const cwd = await mkdtemp(path.join(tmpdir(), "glass-welcome-status-test-"));
  // The request budgets (create-handler.js) are off: these tests send one
  // client more lookups than its admission budget allows, to reach the
  // lookup quota behind it.
  const child = spawn(process.execPath, [fileURLToPath(new URL("../server.js", import.meta.url))], {
    cwd, env: { HOST: "127.0.0.1", PORT: String(port), FAUCET_WELCOME_URL: welcomeUrl ?? "", CAPTCHA_HMAC_KEY: CAPTCHA_KEY, CAPTCHA_MEMORY: "8",
      TRUST_PROXY: trustProxy ? "loopback" : "", REQUEST_LIMITS: "off" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit"); child.kill(); await exited;
    }
    await rm(cwd, { recursive: true, force: true });
  });
  await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("server startup timed out")), 5000);
    child.stdout.on("data", data => {
      if (data.toString().includes("Listening")) { clearTimeout(timeout); resolve(); }
    });
    child.on("error", reject);
    child.on("exit", code => { clearTimeout(timeout); reject(new Error(`server exited ${code}`)); });
  });
  return async (pathname, body, headers = { "Content-Type": "application/json" }) => {
    const response = await fetch(`http://127.0.0.1:${port}${pathname}`, {
      method: "POST", headers, body: typeof body === "string" ? body : JSON.stringify(body),
    });
    return { status: response.status, headers: response.headers, body: await response.json() };
  };
}

async function listener(t, respond) {
  const calls = [];
  const server = http.createServer(async (req, res) => {
    let raw = ""; for await (const chunk of req) raw += chunk;
    calls.push({ path: req.url, body: JSON.parse(raw) });
    const answer = respond();
    res.writeHead(answer.status ?? 200, { "Content-Type": "application/json" });
    res.end(typeof answer.body === "string" ? answer.body : JSON.stringify(answer.body));
  });
  server.listen(0, "127.0.0.1"); await once(server, "listening");
  t.after(async () => { await new Promise(resolve => server.close(resolve)); });
  return { calls, welcomeUrl: `http://127.0.0.1:${server.address().port}/private/welcome/` };
}

test("read-only welcome lookup requires fresh request-bound work and leaves create admission untouched", async t => {
  const coin = "ab".repeat(32), other = "cd".repeat(32);
  const upstream = await listener(t, () => ({ body: { payment_coins: [coin, other, coin.toUpperCase()], payment_status: "new", queued: 99 } }));
  const call = await app(t, upstream.welcomeUrl);
  const request = "saved-public-request";
  const challengeOnly = answer => {
    assert.equal(answer.status, 200);
    assert.deepEqual(Object.keys(answer.body), ["challenge"]);
    assert.deepEqual(answer.body.challenge.parameters.data, requestData(request));
    assert.equal(answer.headers.get("cache-control"), "no-store");
  };
  const issued = await call("/welcome-status", { request });
  challengeOnly(issued);
  for (const invalid of [
    { challenge: {}, solution: {} },
    await proof(request, { secret: CAPTCHA_KEY }),
    await proof(request, { expiresAt: new Date(Date.now() - 1000) }),
  ]) challengeOnly(await call("/welcome-status", { request, ...invalid }));
  const bound = await proof(request);
  const mismatch = await call("/welcome-status", { request: "another-request", ...bound });
  assert.deepEqual(Object.keys(mismatch.body), ["challenge"]);
  assert.equal(upstream.calls.length, 0, "missing, invalid, expired or differently scoped work cannot disclose targets");
  const solution = await solveChallenge({ challenge: issued.body.challenge, deriveKey });
  assert.ok(solution);
  assert.deepEqual((await call("/welcome-status", { request, challenge: issued.body.challenge, solution })).body,
    { payment_coins: [coin, other] }, "the issued challenge can be solved and redeemed without test-only signing");
  assert.deepEqual((await call("/welcome-status", { request, ...bound })).body, { payment_coins: [coin, other] });
  challengeOnly(await call("/welcome-status", { request, ...bound }));
  const statusOnly = await proof(request);
  assert.ok((await call("/welcome-retry", { request, ...statusOnly })).body.challenge, "inspection work cannot authorize a payment or redelivery");
  assert.deepEqual((await call("/welcome-status", { request, ...statusOnly })).body, { payment_coins: [coin, other] });
  const shared = await proof(request);
  const concurrent = await Promise.all([call("/welcome-status", { request, ...shared }), call("/welcome-status", { request, ...shared })]);
  assert.equal(concurrent.filter(answer => answer.body.payment_coins).length, 1, "concurrent reuse buys only one lookup");
  challengeOnly(concurrent.find(answer => answer.body.challenge));
  const answer = await lookup(call, request);
  assert.equal(answer.status, 200);
  assert.equal(answer.headers.get("cache-control"), "no-store");
  assert.equal(answer.headers.get("access-control-allow-origin"), null);
  assert.deepEqual(answer.body, { payment_coins: [coin, other] });
  assert.deepEqual(upstream.calls, Array(5).fill({ path: "/private/welcome-status", body: { request: "saved-public-request" } }));
  // Status inspection spends no admission: the first create is still free.
  // One with no request is a welcome the faucet cannot pay, which counts all
  // the same, so the next asks for work.
  assert.equal((await call("/create", {})).body.challenge, undefined, "status inspection cannot spend admissions");
  assert.ok((await call("/create", {})).body.challenge);
  assert.equal(upstream.calls.length, 5, "neither status lookup nor empty creates queue a welcome");

  for (const trustProxy of [false, true]) {
    const limited = trustProxy ? await app(t, upstream.welcomeUrl, { trustProxy }) : call;
    const headers = index => ({ "Content-Type": "application/json",
      "X-Forwarded-For": trustProxy ? "198.51.100.1" : `198.51.100.${index}` });
    for (let i = trustProxy ? 0 : 5; i < 98; i++) {
      const request = `different-request-${i}`;
      const answer = await limited("/welcome-status", { request, ...await proof(request) }, headers(i));
      assert.equal(answer.status, 200, "one client has a bounded quota even across different requests");
    }
    const pending = await Promise.all(Array.from({ length: 4 }, async (_, index) => ({
      request: `concurrent-${index}`, ...await proof(`concurrent-${index}`),
    })));
    const last = await Promise.all(pending.map((body, index) => limited("/welcome-status", body, headers(index))));
    assert.equal(last.filter(answer => answer.status === 200).length, 2, "concurrent proofs cannot exceed the client's quota");
    for (const answer of last.filter(answer => answer.status === 429)) {
      assert.deepEqual(answer.body, { error: "rate_limited" });
      assert.equal(answer.headers.get("retry-after"), "600");
    }
    const before = upstream.calls.length;
    assert.equal((await limited("/welcome-status", { request: "one-more", ...await proof("one-more") }, headers(200))).status, 429,
      "changing requests or untrusted forwarded headers cannot reset the quota");
    assert.equal(upstream.calls.length, before);
    if (trustProxy) {
      const otherClient = await limited("/welcome-status", { request, ...await proof(request) }, {
        "Content-Type": "application/json", "X-Forwarded-For": "198.51.100.1, 198.51.100.2",
      });
      assert.equal(otherClient.status, 200, "the proxy's actual last client address has its own quota");
      assert.deepEqual(otherClient.body, { payment_coins: [coin, other] }, "one exhausted client cannot block other wallets");
    }
  }
});

test("IPv6 clients share one lookup quota per /64 prefix", async t => {
  const upstream = await listener(t, () => ({ body: { payment_coins: [] } }));
  const call = await app(t, upstream.welcomeUrl, { trustProxy: true });
  const lookup = async (request, address) => call("/welcome-status", { request, ...await proof(request) },
    { "Content-Type": "application/json", "X-Forwarded-For": address });
  for (let i = 0; i < 100; i++) {
    // Differently written addresses of one prefix, each used once.
    const address = i % 2 ? `2001:db8:0:1::${(i + 1).toString(16)}` : `2001:0DB8:0000:0001:aaaa:bbbb:cccc:${(i + 1).toString(16)}`;
    assert.equal((await lookup(`rotating-${i}`, address)).status, 200);
  }
  const before = upstream.calls.length;
  const rotated = await lookup("rotated-again", "2001:db8:0:1:ffff:ffff:ffff:ffff");
  assert.equal(rotated.status, 429, "a fresh address in an exhausted /64 has no quota of its own");
  assert.deepEqual(rotated.body, { error: "rate_limited" });
  assert.equal(upstream.calls.length, before);
  assert.equal((await lookup("neighbour", "2001:db8:0:2::1")).status, 200, "another /64 keeps its own quota");
  assert.equal((await lookup("mapped", "::ffff:198.51.100.7")).status, 200, "a mapped IPv4 address counts by address");
});

test("lookup challenges are made to one client only so fast", async t => {
  const upstream = await listener(t, () => ({ body: { payment_coins: [] } }));
  const call = await app(t, upstream.welcomeUrl, { trustProxy: true });
  const ask = (request, address) => call("/welcome-status", { request },
    { "Content-Type": "application/json", "X-Forwarded-For": address });
  for (let i = 0; i < 20; i++) assert.ok((await ask(`ask-${i}`, "192.0.2.1")).body.challenge, `challenge ${i}`);
  const refused = await ask("one-more", "192.0.2.1");
  assert.equal(refused.status, 429);
  assert.deepEqual(refused.body, { error: "busy", retry_after: 3 });
  assert.equal(refused.headers.get("retry-after"), "3");
  assert.ok((await ask("elsewhere", "198.51.100.1")).body.challenge, "another client still gets one");
  assert.equal(upstream.calls.length, 0);
});

test("welcome lookup rejects invalid or oversized input before contacting the faucet", async t => {
  const upstream = await listener(t, () => ({ body: { payment_coins: [] } }));
  const call = await app(t, upstream.welcomeUrl);
  for (const body of ["not JSON", {}, [], null, { request: 1 }, { request: "x".repeat(8192) }, { request: "💰".repeat(2100) }]) {
    const answer = await call("/welcome-status", body);
    assert.equal(answer.status, 400);
    assert.equal(answer.headers.get("cache-control"), "no-store");
    assert.deepEqual(answer.body, { error: "request" });
  }
  const wrongType = await call("/welcome-status", "request=saved", { "Content-Type": "application/x-www-form-urlencoded" });
  assert.equal(wrongType.status, 415);
  assert.equal(upstream.calls.length, 0);
});

test("welcome lookup preserves empty versus unknown complete targets and sanitizes legacy failures", async t => {
  const coin = "ab".repeat(32);
  let response;
  const upstream = await listener(t, () => response);
  const call = await app(t, upstream.welcomeUrl);
  for (const [payment_coins, expected] of [
    [[], { payment_coins: [] }], [undefined, {}], [null, {}], ["not a list", {}], [[coin, "invalid"], {}],
    [Array(10_001).fill(coin), {}],
  ]) {
    response = { body: { payment_coins } };
    const answer = await lookup(call, "saved-public-request");
    assert.equal(answer.status, 200);
    assert.deepEqual(answer.body, expected);
  }
  // `queued` passes only as a boolean; an older faucet gives none.
  for (const [queued, expected] of [
    [true, { payment_coins: [], queued: true }], [false, { payment_coins: [], queued: false }],
    [undefined, { payment_coins: [] }], [1, { payment_coins: [] }], ["true", { payment_coins: [] }],
  ]) {
    response = { body: { payment_coins: [], queued, extra: "dropped" } };
    const answer = await lookup(call, "saved-public-request");
    assert.equal(answer.status, 200);
    assert.deepEqual(answer.body, expected);
  }
  for (response of [
    { status: 404, body: "old faucet" }, { status: 500, body: { error: "private text" } },
    { status: 400, body: { error: "unknown" } },
  ]) {
    const answer = await lookup(call, "saved-public-request");
    assert.equal(answer.status, 503);
    assert.deepEqual(answer.body, { error: "unavailable" });
  }
  response = { status: 400, body: { error: "request" } };
  const refused = await lookup(call, "saved-public-request");
  assert.equal(refused.status, 400);
  assert.deepEqual(refused.body, { error: "request" });
  assert.ok(upstream.calls.every(call => call.path === "/private/welcome-status"), "a missing status endpoint must never fall back to admission");
});

test("unconfigured welcome lookup is unavailable without spending free creates", async t => {
  const call = await app(t);
  const answer = await call("/welcome-status", { request: "saved-public-request" });
  assert.equal(answer.status, 503);
  assert.equal(answer.headers.get("cache-control"), "no-store");
  assert.deepEqual(answer.body, { error: "disabled" });
  assert.equal((await call("/create", {})).body.challenge, undefined);
  assert.ok((await call("/create", {})).body.challenge, "only the first minting create is free");
});
