import assert from "node:assert/strict";
import http from "node:http";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { Readable } from "node:stream";
import { FLAGGED_LEVEL, MAX_LEVEL, SURGE_LEVEL, SURGE_RATE, challengeLimiter, clientPrefix, createAdmissionHandler, createSignInPassHandler } from "../create-handler.js";
import { compile } from "../ip-intel.js";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "../client/src/argon2-key.js";

const CAPTCHA_KEY = "create-test-signing-key";
// A small base counter and memory keep high levels quick to solve here.
const SMALL = 8;

// The app server over a stub faucet listener, which answers like the real
// one: a new payout for a request it has not seen, a pending one after, and
// its backlog as `queued` (`backlog`, else the welcomes it has taken). It
// keeps the level each was sent with. Its `/sign-in-pass` mints a pass, or,
// as `passes` sets, answers that none is needed ("none") or fails ("down").
async function app(t, listener = true, env = {}) {
  let failNext = false, posts = 0, backlog = null, passMode = "mint", minted = 0;
  const seen = new Set(), levels = [];
  const faucet = http.createServer(async (req, res) => {
    let body = ""; for await (const chunk of req) body += chunk;
    if (req.url === "/sign-in-pass") {
      if (passMode === "down") { res.writeHead(503); return res.end(); }
      res.writeHead(200, { "Content-Type": "application/json" });
      return res.end(JSON.stringify({ pass: passMode === "none" ? null : `pass-${++minted}-${"x".repeat(20)}` }));
    }
    const { request, level } = JSON.parse(body);
    posts++; levels.push(level);
    if (failNext) { failNext = false; res.writeHead(503); return res.end(); }
    const status = seen.has(request) ? "pending" : "new";
    seen.add(request);
    res.writeHead(202); res.end(JSON.stringify({ queued: backlog ?? seen.size, payment_status: status, payment_coins: [] }));
  });
  faucet.listen(0, "127.0.0.1"); await once(faucet, "listening");
  const dir = await mkdtemp(path.join(os.tmpdir(), "faucet-create-test-"));
  const child = spawn(process.execPath, [new URL("../server.js", import.meta.url).pathname], {
    cwd: dir, env: { ...process.env, HOST: "127.0.0.1", PORT: "0", CAPTCHA_HMAC_KEY: CAPTCHA_KEY, CAPTCHA_COUNTER: String(SMALL), CAPTCHA_MEMORY: "8", FAUCET_WELCOME_URL: listener ? `http://127.0.0.1:${faucet.address().port}/welcome` : "", ...env },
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
  const post = async (route, request, extra = {}, from, status = 200) => {
    const headers = { "Content-Type": "application/json", ...(from ? { "X-Forwarded-For": from } : {}) };
    const res = await fetch(`${url}${route}`, { method: "POST", headers, body: JSON.stringify({ request, ...extra }) });
    assert.equal(res.status, status);
    return res.json();
  };
  return {
    posts: () => posts,
    levels: () => levels,
    fail: () => { failNext = true; },
    backlog: (queued) => { backlog = queued; },
    passes: (mode) => { passMode = mode; },
    minted: () => minted,
    create: (request, extra, from) => post("/create", request, extra, from),
    // A sign-in pass's exchange; `request` is ignored there.
    signIn: (request, extra, from, status) => post("/sign-in-pass", request, extra, from, status),
    retry: (request, extra, from) => post("/welcome-retry", request, extra, from),
  };
}

async function solved(challenge) {
  return { challenge, solution: await solveChallenge({ challenge, deriveKey, timeout: 0 }) };
}

// Ask `ask` (a server's create or retry) for `request`, solving every
// challenge: the answer and the level of each challenge solved.
async function through(ask, request, from) {
  const levels = [];
  let answer = await ask(request, undefined, from);
  while (answer.challenge) {
    levels.push(answer.challenge.parameters.data.level);
    answer = await ask(request, await solved(answer.challenge), from);
  }
  return { answer, levels };
}

test("server: failed initial welcomes and concurrent retries count nothing", async t => {
  const server = await app(t);
  server.fail();
  assert.equal((await server.create("a")).welcome, false);
  for (let i = 0; i < 4; i++) assert.equal((await server.create("a")).welcome, false);
  assert.equal(server.posts(), 1, "cached failure cannot resubmit without recovery captcha");
  assert.equal((await server.create("b")).welcome, true, "a refused welcome does not use the free one");
  assert.equal((await server.create("c")).challenge.parameters.data.level, 1);
});

test("server: request fields cannot bypass admission without a listener", async t => {
  const server = await app(t, false);
  assert.equal((await server.create("a")).welcome, false);
  assert.equal((await server.create("b")).challenge.parameters.data.level, 1, "a minting admission counts");
  assert.ok((await server.create("a")).challenge, "no welcome retry exemption without a listener");
});

test("server: concurrent initial creates reserve one admission per request", async t => {
  const server = await app(t);
  const answers = await Promise.all(Array.from({ length: 4 }, () => server.create("same-wallet")));
  assert.ok(answers.every(answer => answer.welcome === true));
  assert.equal(server.posts(), 1);
  assert.ok((await server.create("b")).challenge);
});

test("server: concurrent new requests share the one free admission", async t => {
  const server = await app(t);
  const answers = await Promise.all(["a", "b", "c", "d"].map(request => server.create(request)));
  assert.equal(answers.filter(answer => answer.welcome === true).length, 1);
  assert.equal(answers.filter(answer => answer.challenge).length, 3);
});

// Was the red-team "one client is let through for every captcha it solves":
// now each further welcome costs twice the work of the last, and none is
// refused.
test("server: one client's welcomes cost doubling work and are never refused", async t => {
  const server = await app(t);
  assert.equal((await server.create("free")).welcome, true);
  for (let level = 1; level <= 7; level++) {
    const challenge = (await server.create(`w${level}`)).challenge;
    assert.equal(challenge.parameters.data.level, level);
    const { solution } = await solved(challenge);
    const scale = 2 ** (level - 1);
    assert.ok(solution.counter >= SMALL * scale && solution.counter <= 2 * SMALL * scale, `level ${level}: ${solution.counter}`);
    assert.equal((await server.create(`w${level}`, { challenge, solution })).welcome, true);
  }
  assert.equal(server.posts(), 8);
  assert.deepEqual(server.levels(), [0, 1, 2, 3, 4, 5, 6, 7], "the faucet is sent each welcome's level");
});

test("server: a solution made for a level since passed gets a new challenge", async t => {
  const server = await app(t);
  assert.equal((await server.create("a")).welcome, true);
  const stale = await solved((await server.create("b")).challenge);
  assert.deepEqual((await through(server.create, "c")).levels, [1]);
  const answer = await server.create("b", stale);
  assert.equal(answer.challenge.parameters.data.level, 2);
  assert.equal(server.posts(), 2);
});

test("server: prefetched challenges solved together admit one", async t => {
  const server = await app(t);
  assert.equal((await server.create("a")).welcome, true);
  const requests = ["b", "c", "d", "e"];
  const solutions = await Promise.all(requests.map(async request => solved((await server.create(request)).challenge)));
  const answers = await Promise.all(requests.map((request, i) => server.create(request, solutions[i])));
  assert.equal(answers.filter(answer => answer.welcome === true).length, 1);
  assert.ok(answers.filter(answer => answer.challenge).every(answer => answer.challenge.parameters.data.level === 2));
});

test("server: a retry that pays counts like a creation; recovery does not", async t => {
  const server = await app(t);
  assert.equal((await server.create("a")).welcome, true);
  // The faucet has seen "a": the retry is a recovery and costs the base level.
  assert.deepEqual((await through(server.retry, "a")).levels, [1]);
  assert.deepEqual((await through(server.retry, "a")).levels, [1]);
  // A request the faucet has not seen is a new payout: it counts.
  assert.deepEqual((await through(server.retry, "fresh")).levels, [1]);
  assert.deepEqual((await through(server.retry, "fresh-2")).levels, [2]);
  assert.deepEqual((await through(server.create, "b")).levels, [3]);
});

test("server: a network counts as well as each address in it", async t => {
  const server = await app(t, true, { TRUST_PROXY: "loopback" });
  // Eight /64s of one /48 are free, then its level rises every four.
  for (let i = 0; i < 8; i++) assert.equal((await server.create(`v6-${i}`, undefined, `2001:db8:1:${i}::1`)).welcome, true);
  assert.deepEqual((await through(server.create, "v6-8", "2001:db8:1:8::1")).levels, [1]);
  assert.equal((await server.create("other-48", undefined, "2001:db8:2::1")).welcome, true);
  // Likewise addresses of one IPv4 /24.
  for (let i = 1; i <= 8; i++) assert.equal((await server.create(`v4-${i}`, undefined, `192.0.2.${i}`)).welcome, true);
  assert.deepEqual((await through(server.create, "v4-9", "192.0.2.9")).levels, [1]);
  // A /64's second welcome is its own level 1; the /48's thirteenth is level 2.
  assert.deepEqual((await through(server.create, "v6-0-again", "2001:db8:1:0::2")).levels, [1]);
  assert.deepEqual((await through(server.create, "v6-9", "2001:db8:1:9::1")).levels, [1]);
  assert.deepEqual((await through(server.create, "v6-10", "2001:db8:1:a::1")).levels, [1]);
  assert.deepEqual((await through(server.create, "v6-11", "2001:db8:1:b::1")).levels, [2]);
});

test("server: a forwarded address counts only from a trusted proxy", async t => {
  const server = await app(t);
  assert.equal((await server.create("a", undefined, "192.0.2.1")).welcome, true);
  assert.ok((await server.create("b", undefined, "198.51.100.1")).challenge);
});

test("server: a faucet backlog makes even a first welcome cost the surge level", async t => {
  const server = await app(t, true, { TRUST_PROXY: "loopback" });
  server.backlog(150);
  assert.equal((await server.create("a", undefined, "192.0.2.1")).welcome, true, "the backlog is learnt from the faucet's answer");
  assert.deepEqual((await through(server.create, "b", "198.51.100.1")).levels, [SURGE_LEVEL]);
  server.backlog(3);
  assert.deepEqual((await through(server.create, "c", "203.0.113.1")).levels, [SURGE_LEVEL]);
  assert.equal((await server.create("d", undefined, "203.0.114.1")).welcome, true, "once the backlog is short, a first welcome is free again");
});

test("server: concurrent solved retries all accept the admitted request, without replaying for another wallet", async t => {
  const server = await app(t);
  assert.equal((await server.create("a")).welcome, true);
  // A cheap signed challenge covers real verification and nonce replay.
  // The deterministic unit test below controls the verification interleaving.
  const challenge = await createChallenge({
    algorithm: "ARGON2ID", cost: 1, memoryCost: 8, counter: 0, deriveKey, data: { level: 1 },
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
  assert.equal((await through(server.retry, "same-wallet")).answer.welcome, true);
  assert.equal(server.posts(), 2, "only challenged recovery resubmits the paid address");
});

// Real parameters: what each level costs on this machine's core.
test("server: real work per level", async t => {
  const server = await app(t, true, { CAPTCHA_COUNTER: "", CAPTCHA_MEMORY: "" });
  assert.equal((await server.create("free")).welcome, true);
  for (let level = 1; level <= 4; level++) {
    const start = performance.now();
    assert.deepEqual((await through(server.create, `real-${level}`)).levels, [level]);
    t.diagnostic(`level ${level}: ${((performance.now() - start) / 1000).toFixed(2)} s`);
  }
});

// A handler with injected verification, faucet and clock, called directly.
function handler({ solvedOnce = async () => true, now = () => 0, intel, overloaded, answer = { welcome: true, payment_status: "new" } } = {}) {
  let submissions = 0;
  const create = createAdmissionHandler({
    welcomeEnabled: true,
    solvedOnce,
    welcome: async () => { submissions++; return answer; },
    createChallenge: async level => ({ parameters: { data: { level } } }),
    now,
    ...(intel ? { intel } : {}),
    ...(overloaded ? { overloaded } : {}),
  });
  const invoke = async (request, extra = {}, address = "127.0.0.1") => {
    const req = Readable.from([JSON.stringify({ request, ...extra })]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: address };
    const res = {
      writeHead(status) { this.status = status; },
      end(body) { this.body = JSON.parse(body); },
    };
    await create(req, res);
    return res.body;
  };
  return { invoke, submissions: () => submissions };
}

const atLevel = level => ({ challenge: { parameters: { data: { level } } }, solution: {} });

test("server: two verified solutions for one request ask the listener once", async () => {
  // A flagged address stays at its floor after an admission, so the second
  // solution is still enough when its verification ends.
  const verifications = [];
  const { invoke, submissions } = handler({
    solvedOnce: () => new Promise(resolve => verifications.push(resolve)),
    intel: () => ({ flagged: true, asn: 64500 }),
  });
  const calls = [invoke("same-wallet", atLevel(FLAGGED_LEVEL)), invoke("same-wallet", atLevel(FLAGGED_LEVEL))];
  await new Promise(resolve => setImmediate(resolve));
  verifications[0](true);
  await calls[0];
  verifications[1](true);
  const answers = await Promise.all(calls);
  assert.ok(answers.every(answer => answer.welcome === true && answer.payment_status === "new"));
  assert.equal(submissions(), 1);
});

test("server: the faucet is told the level asked, not the level solved", async () => {
  const told = [];
  const create = createAdmissionHandler({
    welcomeEnabled: true, solvedOnce: async () => true,
    welcome: async (request, level) => { told.push(level); return { welcome: true, payment_status: "new" }; },
    createChallenge: async level => ({ parameters: { data: { level } } }), now: () => 0,
    intel: address => ({ flagged: address === "203.0.113.9", asn: 64500 }),
  });
  const ask = async (request, extra, address, retry = false) => {
    const req = Readable.from([JSON.stringify({ request, ...extra })]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: address };
    const res = { writeHead() {}, end(body) { this.body = JSON.parse(body); } };
    await create(req, res, retry);
    return res.body;
  };
  // A first welcome is asked nothing, whatever solution comes with it.
  assert.equal((await ask("a", atLevel(5), "192.0.2.1")).welcome, true);
  assert.equal((await ask("b", atLevel(4), "192.0.2.1")).welcome, true);
  assert.equal((await ask("c", atLevel(2), "192.0.2.1")).welcome, true);
  // A retry is never free, and a flagged address never under its floor.
  assert.equal((await ask("d", atLevel(1), "198.51.100.1", true)).welcome, true);
  assert.equal((await ask("e", atLevel(FLAGGED_LEVEL), "203.0.113.9")).welcome, true);
  assert.deepEqual(told, [0, 1, 2, 1, FLAGGED_LEVEL]);
});

test("server: a recovery's answer does not clear the faucet backlog", async () => {
  let answer = { welcome: true, payment_status: "new", queued: 150 };
  const create = createAdmissionHandler({
    welcomeEnabled: true, solvedOnce: async () => true, welcome: async () => answer,
    createChallenge: async level => ({ parameters: { data: { level } } }), now: () => 0,
  });
  const ask = async (request, extra, address, retry = false) => {
    const req = Readable.from([JSON.stringify({ request, ...extra })]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: address };
    const res = { writeHead() {}, end(body) { this.body = JSON.parse(body); } };
    await create(req, res, retry);
    return res.body;
  };
  assert.equal((await ask("a", {}, "192.0.2.1")).welcome, true);
  answer = { welcome: true, payment_status: "redelivering", queued: 0 };
  assert.equal((await ask("a", atLevel(SURGE_LEVEL), "192.0.2.1", true)).welcome, true);
  assert.equal((await ask("b", {}, "198.51.100.1")).challenge.parameters.data.level, SURGE_LEVEL);
});

test("server: a full recovery queue is not a backlog of new welcomes", async () => {
  const { invoke } = handler({ answer: { welcome: false, error: "full", recovery: true } });
  assert.deepEqual(await invoke("a", {}, "192.0.2.1"), { welcome: false, error: "full" });
  assert.equal((await invoke("b", {}, "198.51.100.1")).challenge, undefined, "a first welcome is still free");
  const full = handler({ answer: { welcome: false, error: "full" } });
  await full.invoke("a", {}, "192.0.2.1");
  assert.equal((await full.invoke("b", {}, "198.51.100.1")).challenge.parameters.data.level, SURGE_LEVEL);
});

test("server: admission is rechecked after concurrent verification without expensive KDF timing", async () => {
  const verifications = [];
  const { invoke, submissions } = handler({ solvedOnce: () => new Promise(resolve => verifications.push(resolve)) });
  await invoke("a");
  const calls = Array.from({ length: 4 }, () => invoke("same-solved-wallet", atLevel(1)));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(verifications.length, 4);
  verifications[0](true);
  await calls[0];
  for (const finish of verifications.slice(1)) finish(false); // nonce already consumed
  const answers = await Promise.all(calls);
  assert.ok(answers.every(answer => answer.welcome === true));
  assert.equal(submissions(), 2, "one free admission plus one shared solved submission");
});

test("server: a client's count falls by one each hour", async () => {
  let time = Date.UTC(2026, 10, 26, 12);
  const { invoke } = handler({ now: () => time });
  assert.equal((await invoke("a")).welcome, true);
  assert.equal((await invoke("b", atLevel(1))).welcome, true);
  assert.equal((await invoke("c")).challenge.parameters.data.level, 2);
  time += 3_600_000;
  assert.equal((await invoke("c")).challenge.parameters.data.level, 1);
  time += 3_600_000;
  assert.equal((await invoke("c")).welcome, true);
});

test("server: sustained new welcomes make even a first welcome cost the surge level", async () => {
  let time = Date.UTC(2026, 10, 26, 12);
  const { invoke } = handler({ now: () => time });
  // Each from its own /24, so no client's own count asks for work.
  const from = i => `10.${i >> 8}.${i & 255}.1`;
  for (let i = 0; i < SURGE_RATE; i++) {
    assert.equal((await invoke(`r${i}`, {}, from(i))).welcome, true, `welcome ${i} is free`);
    time += 1000;
  }
  assert.equal((await invoke("next", {}, from(SURGE_RATE))).challenge.parameters.data.level, SURGE_LEVEL);
  // An hour after the first of them, the rate is under the limit again.
  time = Date.UTC(2026, 10, 26, 13);
  assert.equal((await invoke("next", {}, from(SURGE_RATE))).welcome, true);
});

test("server: a hosting, VPN or Tor address is never free and counts under its operator", async () => {
  // AS 64500 hosts 10.0.0.0/8; everything else is ordinary.
  const intel = address => address.startsWith("10.") ? { flagged: true, asn: 64500 } : { flagged: false, asn: null };
  const { invoke } = handler({ intel });
  assert.equal((await invoke("home", {}, "192.0.2.1")).welcome, true, "an ordinary address's first is free");
  assert.equal((await invoke("server", {}, "10.0.0.1")).challenge.parameters.data.level, FLAGGED_LEVEL);
  // Each from its own /24 at the same provider: the operator's count rises a
  // level per two, past the flagged floor once it reaches it.
  for (let i = 0; i < 12; i++) {
    assert.equal((await invoke(`farm-${i}`, atLevel(FLAGGED_LEVEL), `10.0.${i}.1`)).welcome, true, `server ${i}`);
  }
  assert.equal((await invoke("farm-12", {}, "10.0.12.1")).challenge.parameters.data.level, FLAGGED_LEVEL + 1);
  assert.equal((await invoke("home-2", {}, "198.51.100.1")).welcome, true, "other operators are untouched");
});

test("server: the intelligence file flags addresses through the real server", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "ip-intel-test-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "ip-intel.txt");
  await writeFile(file, compile({ asnTable: "203.0.113.0\t203.0.113.255\t64500\tZZ\tHOSTING", hostingAsns: new Set([64500]), flagged: [] }));
  const server = await app(t, true, { TRUST_PROXY: "loopback", IP_INTEL_FILE: file });
  assert.deepEqual((await through(server.create, "rented", "203.0.113.9")).levels, [FLAGGED_LEVEL]);
  assert.equal((await server.create("home", undefined, "192.0.2.1")).welcome, true);
});

test("server: each address and network is made only so many challenges", () => {
  const wait = challengeLimiter();
  let time = 0;
  for (let i = 0; i < 20; i++) assert.equal(wait("192.0.2.1", time), 0, `challenge ${i}`);
  assert.equal(wait("192.0.2.1", time), 3, "then one every three seconds");
  time += 3000;
  assert.equal(wait("192.0.2.1", time), 0);
  assert.equal(wait("192.0.2.1", time), 3);
  // Its /24 shares sixty, then one a second: 21 taken, 3 refilled, so 42
  // more addresses go ahead.
  for (let i = 2; i < 44; i++) assert.equal(wait(`192.0.2.${i}`, time), 0, `address ${i}`);
  assert.equal(wait("192.0.2.200", time), 1);
  assert.equal(wait("198.51.100.1", time), 0, "another network is untouched");
  // An IPv6 /64 is one address.
  for (let i = 0; i < 20; i++) wait(`2001:db8:1:1::${i + 1}`, time);
  assert.equal(wait("2001:db8:1:1::ffff", time), 3);
  assert.equal(wait("2001:db8:1:2::1", time), 0);
});

test("server: a client asking for challenges too fast is told to wait", async () => {
  const { invoke } = handler();
  assert.equal((await invoke("free")).welcome, true);
  for (let i = 0; i < 20; i++) assert.ok((await invoke(`asks-${i}`)).challenge, `challenge ${i}`);
  assert.deepEqual(await invoke("one-more"), { error: "busy", retry_after: 3 });
  // A solution does not need a challenge, so it is still taken.
  assert.equal((await invoke("solved", atLevel(1))).welcome, true);
});

test("server: with too many challenges waiting to be made, everyone is told to wait", async () => {
  let busyNow = true;
  const { invoke } = handler({ overloaded: () => busyNow });
  assert.equal((await invoke("free")).welcome, true, "a free welcome needs no challenge");
  for (let i = 0; i < 30; i++) assert.deepEqual(await invoke(`asks-${i}`), { error: "busy", retry_after: 2 });
  busyNow = false;
  // Waiting on the server spent none of the client's own challenges.
  for (let i = 0; i < 20; i++) assert.ok((await invoke(`asks-${i}`)).challenge, `challenge ${i}`);
  assert.deepEqual(await invoke("one-more"), { error: "busy", retry_after: 3 });
});

test("server: requests the faucet cannot pay count for their client but not toward a surge", async () => {
  const { invoke } = handler({ answer: { welcome: false, error: "request" } });
  // Each from its own /24: garbage costs its sender the free admission.
  const from = i => `10.${i >> 8}.${i & 255}.1`;
  for (let i = 0; i < SURGE_RATE; i++) await invoke(`garbage-${i}`, {}, from(i));
  assert.equal((await invoke("again", {}, from(0))).challenge.parameters.data.level, 1);
  // A thousand of them paid nothing, so a newcomer is still free.
  assert.equal((await invoke("newcomer", {}, "192.0.2.1")).welcome, false);
  assert.equal((await invoke("newcomer-2", {}, "198.51.100.1")).challenge, undefined);
});

test("server: client prefixes", () => {
  const narrow = { v4: 32, v6: 64 }, wide = { v4: 24, v6: 48 };
  assert.equal(clientPrefix("192.0.2.7", narrow), "192.0.2.7/32");
  assert.equal(clientPrefix("192.0.2.7", wide), "192.0.2.0/24");
  assert.equal(clientPrefix("::ffff:192.0.2.7", wide), "192.0.2.0/24");
  assert.equal(clientPrefix("2001:db8:1:2:3::4", narrow), "2001:db8:1:2::/64");
  assert.equal(clientPrefix("2001:db8:1:2:3::4", wide), "2001:db8:1::/48");
  assert.equal(clientPrefix("2001:db8::1%eth0", wide), "2001:db8:0::/48");
});

// Sign-in passes: the same ladder as wallet creations, with counts of their own.

test("server: sign-in passes climb a ladder of their own, apart from wallet creations", async t => {
  const server = await app(t, true, { TRUST_PROXY: "loopback" });
  // A wallet made first does not raise what a first sign-in costs.
  assert.equal((await server.create("wallet", undefined, "192.0.2.1")).welcome, true);
  const first = await server.signIn(undefined, undefined, "192.0.2.1");
  assert.match(first.pass, /^pass-1-/);
  assert.equal(first.challenge, undefined);
  // Each further one from the address costs a level more, and is given.
  for (let level = 1; level <= 3; level++) {
    const { answer, levels } = await through(server.signIn, undefined, "192.0.2.1");
    assert.deepEqual(levels, [level]);
    assert.match(answer.pass, /^pass-/);
  }
  assert.equal(server.minted(), 4);
  // Nor do sign-ins raise what a wallet costs: the address's second wallet
  // is its level 1.
  assert.deepEqual((await through(server.create, "wallet-2", "192.0.2.1")).levels, [1]);
  // Another network's first sign-in is free.
  assert.ok((await server.signIn(undefined, undefined, "198.51.100.1")).pass);
});

test("server: a solution is spent only on the purpose it was made for", async t => {
  const server = await app(t);
  assert.ok((await server.create("free")).welcome);
  assert.ok((await server.signIn()).pass);
  // A wallet's challenge solved is no sign-in's solution, nor the reverse.
  const forCreate = await solved((await server.create("b")).challenge);
  const forSignIn = await solved((await server.signIn()).challenge);
  assert.equal(forSignIn.challenge.parameters.data.purpose, "sign-in");
  assert.ok((await server.signIn(undefined, forCreate)).challenge, "a creation's solution gets a sign-in challenge");
  assert.ok((await server.create("b", forSignIn)).challenge, "a sign-in's solution gets a creation challenge");
  assert.equal(server.minted(), 1);
  // Each where it belongs, once.
  assert.ok((await server.signIn(undefined, forSignIn)).pass);
  assert.ok((await server.signIn(undefined, forSignIn)).challenge, "a solution is spent once");
  assert.equal((await server.create("b", forCreate)).welcome, true);
});

test("server: no faucet, or one asking for no pass, gives a null pass; an unreachable one an error", async t => {
  const none = await app(t, false);
  for (let i = 0; i < 3; i++) assert.deepEqual(await none.signIn(), { pass: null }, "no faucet: no work, no pass");
  const server = await app(t);
  server.passes("none");
  for (let i = 0; i < 3; i++) assert.deepEqual(await server.signIn(), { pass: null }, "a null pass counts nothing");
  server.passes("down");
  assert.deepEqual(await server.signIn(undefined, undefined, undefined, 503), { error: "unavailable" });
  server.passes("mint");
  assert.ok((await server.signIn()).pass, "a failure counted nothing: the first is still free");
  assert.ok((await server.signIn()).challenge);
});

// The sign-in pass handler with injected verification, faucet and clock.
function passHandler({ solvedOnce = async () => true, now = () => 0, intel, grant = async () => "a-pass" } = {}) {
  const signIn = createSignInPassHandler({
    enabled: true, solvedOnce, grant, now,
    createChallenge: async level => ({ parameters: { data: { level, purpose: "sign-in" } } }),
    ...(intel ? { intel } : {}),
  });
  return async (extra = {}, address = "127.0.0.1") => {
    const req = Readable.from([JSON.stringify(extra)]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: address };
    const res = { writeHead(status) { this.status = status; }, end(body) { this.body = JSON.parse(body); } };
    await signIn(req, res);
    return res.body;
  };
}

test("server: a hosting, VPN or Tor address's sign-ins are never free and count under its operator", async () => {
  const intel = address => address.startsWith("10.") ? { flagged: true, asn: 64500 } : { flagged: false, asn: null };
  const invoke = passHandler({ intel });
  assert.equal((await invoke({}, "192.0.2.1")).pass, "a-pass");
  assert.equal((await invoke({}, "10.0.0.1")).challenge.parameters.data.level, FLAGGED_LEVEL);
  assert.ok((await invoke(atLevel(FLAGGED_LEVEL - 1), "10.0.0.1")).challenge, "less than the floor is not enough");
  for (let i = 0; i < 12; i++) assert.equal((await invoke(atLevel(FLAGGED_LEVEL), `10.0.${i}.1`)).pass, "a-pass", `server ${i}`);
  assert.equal((await invoke({}, "10.0.12.1")).challenge.parameters.data.level, FLAGGED_LEVEL + 1);
});

test("server: a sign-in pass's level stops at the most and falls by one an hour", async () => {
  let time = Date.UTC(2026, 11, 18, 12);
  const invoke = passHandler({ now: () => time });
  assert.equal((await invoke()).pass, "a-pass");
  for (let level = 1; level <= MAX_LEVEL + 2; level++) {
    const asked = (await invoke()).challenge.parameters.data.level;
    assert.equal(asked, Math.min(level, MAX_LEVEL));
    assert.equal((await invoke(atLevel(asked))).pass, "a-pass");
  }
  const before = (await invoke()).challenge.parameters.data.level;
  time += 3_600_000 * 4;
  assert.ok((await invoke()).challenge.parameters.data.level <= before);
  time += 3_600_000 * 20;
  assert.equal((await invoke()).pass, "a-pass");
});
