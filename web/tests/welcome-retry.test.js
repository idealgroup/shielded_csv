import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import http from "node:http";
import { once } from "node:events";
import test from "node:test";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "../client/src/argon2-key.js";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

async function app(t, welcomeUrl) {
  const reserve = http.createServer();
  reserve.listen(0, "127.0.0.1");
  await once(reserve, "listening");
  const port = reserve.address().port;
  await new Promise(resolve => reserve.close(resolve));
  const cwd = await mkdtemp(path.join(tmpdir(), "shielded-csv-welcome-test-"));
  const child = spawn(process.execPath, [fileURLToPath(new URL("../server.js", import.meta.url))], {
    cwd,
    env: { HOST: "127.0.0.1", PORT: String(port), FAUCET_WELCOME_URL: welcomeUrl ?? "", CAPTCHA_HMAC_KEY: "welcome-test-key", CAPTCHA_MEMORY: "8" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill();
      await exited;
    }
    await rm(cwd, { recursive: true, force: true });
  });
  await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("server startup timed out")), 5000);
    child.stdout.on("data", data => {
      if (data.toString().includes("Listening")) { clearTimeout(timeout); resolve(); }
    });
    child.on("error", reject);
  });
  const url = `http://127.0.0.1:${port}`;
  return async (path, body) => (await fetch(url + path, body === undefined ? {} : {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  })).json();
}

test("unconfigured welcomes disable retries without spending creates", async t => {
  const call = await app(t);
  assert.deepEqual(await call("/welcome-retry"), { enabled: false });
  assert.deepEqual(await call("/welcome-retry", { request: "saved" }), { welcome: false, error: "disabled" });
  assert.equal((await call("/create", {})).challenge, undefined);
  assert.ok((await call("/create", {})).challenge);
});

test("retry challenges leave the free create available", async t => {
  const call = await app(t, "http://127.0.0.1:1/welcome");
  assert.deepEqual(await call("/welcome-retry"), { enabled: true });
  for (let i = 0; i < 5; i++) assert.ok((await call("/welcome-retry", { request: "saved" })).challenge);
  assert.equal((await call("/create", { request: "first" })).challenge, undefined);
  // That create's welcome was refused (no listener), so it paid nothing and
  // did not count: another wallet's is free too.
  assert.equal((await call("/create", { request: "second" })).challenge, undefined);
  // One with no request at all is a welcome the faucet cannot pay: it
  // counts, so sending garbage costs work.
  assert.equal((await call("/create", {})).challenge, undefined);
  assert.ok((await call("/create", {})).challenge);
});


test("invalid retry bodies are refused before asking for proof of work", async t => {
  const call = await app(t, "http://127.0.0.1:1/welcome");
  assert.deepEqual(await call("/welcome-retry", {}), { welcome: false, error: "request" });
});


// A cheap challenge signed with this test app's key exercises real verification
// and nonce accounting without spending production-scale proof-of-work in tests.
// It is signed for the top level, so it meets whatever level is required.
async function solved() {
  const challenge = await createChallenge({ algorithm: "ARGON2ID", cost: 1, memoryCost: 8,
    counter: 0, deriveKey, data: { level: 10 }, hmacSignatureSecret: "welcome-test-key" });
  const solution = await solveChallenge({ challenge, deriveKey });
  assert.ok(solution);
  return { challenge, solution };
}

test("listener refusal classes survive the real challenged app-server exchange", async t => {
  let reason = "empty", posts = 0;
  const listener = http.createServer(async (req, res) => {
    let body = ""; for await (const chunk of req) body += chunk;
    assert.equal(JSON.parse(body).request, "saved-address");
    posts++;
    res.setHeader("Content-Type", "application/json");
    res.writeHead(reason === "paid" ? 202 : reason === "request" ? 400 : 503);
    res.end(JSON.stringify(reason === "paid" ? { queued: 0, payment_status: "redelivering" } : { error: reason }));
  });
  listener.listen(0, "127.0.0.1"); await once(listener, "listening");
  t.after(async () => { await new Promise(resolve => listener.close(resolve)); });
  const call = await app(t, `http://127.0.0.1:${listener.address().port}/welcome`);
  assert.ok((await call("/welcome-retry", { request: "saved-address" })).challenge);
  assert.equal(posts, 0, "inspection must not queue without a solved challenge");
  for (reason of ["empty", "full", "request"]) {
    assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
      { welcome: false, error: reason });
  }
  reason = "paid";
  assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
    { welcome: true, payment_status: "redelivering" }, "a paid address still reaches the listener without a balance precheck");
  reason = "private listener text";
  assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
    { welcome: false, error: "unavailable" });
});

test("only known payment statuses are forwarded from an accepted welcome", async t => {
  let body;
  const listener = http.createServer(async (req, res) => {
    for await (const _ of req);
    res.writeHead(202, { "Content-Type": "application/json" });
    res.end(body);
  });
  listener.listen(0, "127.0.0.1"); await once(listener, "listening");
  t.after(async () => { await new Promise(resolve => listener.close(resolve)); });
  const call = await app(t, `http://127.0.0.1:${listener.address().port}/welcome`);
  for (const payment_status of ["new", "pending", "redelivering"]) {
    body = JSON.stringify({ queued: 1, payment_status });
    assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
      { welcome: true, payment_status });
  }
  for (body of [JSON.stringify({ queued: 1, payment_status: "credited" }), JSON.stringify({ queued: 1, payment_status: 7 }),
    JSON.stringify({ queued: 1 }), "not json"]) {
    assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
      { welcome: true }, `dropped for ${body}`);
  }
});

test("exact recovery targets survive the challenged proxy while malformed targets remain unknown", async t => {
  let payment_coins;
  const listener = http.createServer(async (req, res) => {
    for await (const _ of req);
    res.writeHead(202, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ queued: 0, payment_status: "redelivering", payment_coins }));
  });
  listener.listen(0, "127.0.0.1"); await once(listener, "listening");
  t.after(async () => { await new Promise(resolve => listener.close(resolve)); });
  const call = await app(t, `http://127.0.0.1:${listener.address().port}/welcome`);
  const welcomeCoin = "ab".repeat(32), claimCoin = "cd".repeat(32);
  for (const [targets, expected] of [
    [[welcomeCoin, claimCoin, welcomeCoin.toUpperCase()], { payment_coins: [welcomeCoin, claimCoin] }],
    [[], { payment_coins: [] }],
    [undefined, {}], [null, {}], ["not a list", {}], [[welcomeCoin, "invalid"], {}],
    [Array(10_001).fill(welcomeCoin), {}],
  ]) {
    payment_coins = targets;
    assert.deepEqual(await call("/welcome-retry", { request: "saved-address", ...await solved() }),
      { welcome: true, payment_status: "redelivering", ...expected });
  }
});
