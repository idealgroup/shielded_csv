import assert from "node:assert/strict";
import http from "node:http";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { Readable } from "node:stream";
import { createAdmissionHandler } from "../create-handler.js";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "altcha-lib/algorithms/pbkdf2";

const CAPTCHA_KEY = "create-test-signing-key";

async function app(t, listener = true) {
  let failNext = false, posts = 0;
  const faucet = http.createServer(async (req, res) => {
    let body = ""; for await (const chunk of req) body += chunk;
    JSON.parse(body);
    posts++;
    if (failNext) { failNext = false; res.writeHead(503); return res.end(); }
    res.writeHead(202); res.end("{}");
  });
  faucet.listen(0, "127.0.0.1"); await once(faucet, "listening");
  const dir = await mkdtemp(path.join(os.tmpdir(), "faucet-create-test-"));
  const child = spawn(process.execPath, [new URL("../server.js", import.meta.url).pathname], {
    cwd: dir, env: { ...process.env, HOST: "127.0.0.1", PORT: "0", CAPTCHA_HMAC_KEY: CAPTCHA_KEY, FAUCET_WELCOME_URL: listener ? `http://127.0.0.1:${faucet.address().port}/welcome` : "" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit"); child.kill(); await exited;
    }
    faucet.closeAllConnections();
    await new Promise(resolve => faucet.close(resolve));
    await rm(dir, { recursive: true, force: true });
  });
  const url = await new Promise((resolve, reject) => {
    let output = ""; child.stdout.on("data", chunk => { output += chunk; const match = output.match(/localhost:(\d+)/); if (match) resolve(`http://127.0.0.1:${match[1]}`); });
    child.once("exit", code => reject(new Error(`server exited ${code}`))); child.stderr.on("data", () => {});
  });
  const post = async (route, request, extra = {}) => {
    const res = await fetch(`${url}${route}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ request, ...extra }) });
    assert.equal(res.status, 200);
    return res.json();
  };
  return {
    posts: () => posts,
    fail: () => { failNext = true; },
    create: (request, extra) => post("/create", request, extra),
    retry: (request, extra) => post("/welcome-retry", request, extra),
  };
}

test("server: failed initial welcomes and concurrent retries count one create", async t => {
  const server = await app(t);
  server.fail();
  assert.equal((await server.create("a")).welcome, false);
  for (let i = 0; i < 4; i++) assert.equal((await server.create("a")).welcome, false);
  assert.equal(server.posts(), 1, "cached failure cannot resubmit without recovery captcha");
  assert.equal((await server.create("b")).welcome, true);
  assert.equal((await server.create("c")).welcome, true);
  assert.ok((await server.create("d")).challenge);
});

test("server: request fields cannot bypass admission without a listener", async t => {
  const server = await app(t, false);
  for (const request of ["a", "b", "c"]) assert.equal((await server.create(request)).welcome, false);
  assert.ok((await server.create("d")).challenge);
  assert.ok((await server.create("a")).challenge, "no welcome retry exemption without a listener");
});

test("server: concurrent initial creates reserve one admission per request", async t => {
  const server = await app(t);
  const answers = await Promise.all(Array.from({ length: 4 }, () => server.create("same-wallet")));
  assert.ok(answers.every(answer => answer.welcome === true));
  assert.equal((await server.create("b")).welcome, true);
  assert.equal((await server.create("c")).welcome, true);
  assert.ok((await server.create("d")).challenge);
});

test("server: concurrent new requests share the three-create allowance", async t => {
  const server = await app(t);
  const answers = await Promise.all(["a", "b", "c", "d"].map(request => server.create(request)));
  assert.equal(answers.filter(answer => answer.welcome === true).length, 3);
  assert.equal(answers.filter(answer => answer.challenge).length, 1);
});

test("server: concurrent solved retries all accept the admitted request, without replaying for another wallet", async t => {
  const server = await app(t);
  for (const request of ["a", "b", "c"]) assert.equal((await server.create(request)).welcome, true);
  // A cheap signed challenge covers real verification and nonce replay.
  // The deterministic unit test below controls the verification interleaving.
  const challenge = await createChallenge({
    algorithm: "PBKDF2/SHA-256", cost: 1, counter: 0, deriveKey,
    hmacSignatureSecret: CAPTCHA_KEY, expiresAt: new Date(Date.now() + 60000),
  });
  const solution = await solveChallenge({ challenge, deriveKey });
  assert.ok(solution);
  const answers = await Promise.all(Array.from({ length: 4 }, () => server.create("solved-wallet", { challenge, solution })));
  assert.ok(answers.every(answer => answer.welcome === true), "an admitted request must not receive another challenge");
  assert.equal((await server.create("solved-wallet")).welcome, true);
  assert.ok((await server.create("different-wallet", { challenge, solution })).challenge, "the consumed nonce cannot admit a different wallet");
});

test("server: remembered initial admission cannot bypass explicit recovery captcha", async t => {
  const server = await app(t);
  assert.equal((await server.create("same-wallet")).welcome, true);
  for (let i = 0; i < 4; i++) assert.equal((await server.create("same-wallet")).welcome, true);
  assert.equal(server.posts(), 1, "repeated /create cannot schedule paid proof re-delivery");
  for (let i = 0; i < 3; i++) assert.ok((await server.retry("same-wallet")).challenge);
  assert.equal(server.posts(), 1, "unchallenged recovery never reaches the listener");
  const challenge = await createChallenge({ algorithm: "PBKDF2/SHA-256", cost: 1, counter: 0, deriveKey, hmacSignatureSecret: CAPTCHA_KEY });
  const solution = await solveChallenge({ challenge, deriveKey });
  assert.equal((await server.retry("same-wallet", { challenge, solution })).welcome, true);
  assert.equal(server.posts(), 2, "only challenged recovery resubmits the paid address");
  assert.equal((await server.create("b")).welcome, true);
  assert.equal((await server.create("c")).welcome, true);
  assert.ok((await server.create("d")).challenge);
});

test("server: admission is rechecked after concurrent verification without expensive KDF timing", async () => {
  const verifications = [];
  let submissions = 0;
  const create = createAdmissionHandler({
    welcomeEnabled: true,
    solvedOnce: () => new Promise(resolve => verifications.push(resolve)),
    welcome: async () => { submissions++; return { welcome: true }; },
    createChallenge: async () => { throw new Error("admitted request must not receive another challenge"); },
  });
  const invoke = async request => {
    const req = Readable.from([JSON.stringify({ request })]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: "127.0.0.1" };
    const res = {
      writeHead(status) { this.status = status; },
      end(body) { this.body = JSON.parse(body); },
    };
    await create(req, res);
    return res;
  };
  for (const request of ["a", "b", "c"]) await invoke(request);
  const calls = Array.from({ length: 4 }, () => invoke("same-solved-wallet"));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(verifications.length, 4);
  verifications[0](true);
  await calls[0];
  for (const finish of verifications.slice(1)) finish(false); // nonce already consumed
  const answers = await Promise.all(calls);
  assert.ok(answers.every(answer => answer.body.welcome === true));
  assert.equal(submissions, 4, "three free creates plus one shared solved submission");
});
