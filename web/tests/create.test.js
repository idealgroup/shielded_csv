import assert from "node:assert/strict";
import http from "node:http";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { Readable } from "node:stream";
import { CAPS, FLAGGED_LEVEL, MAX_LEVEL, SURGE_LEVEL, SURGE_RATE, challengeLimiter, clientPrefix, createAdmissionHandler } from "../create-handler.js";
import { compile } from "../ip-intel.js";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "../client/src/argon2-key.js";

const CAPTCHA_KEY = "create-test-signing-key";
// A small base counter and memory keep high levels quick to solve here.
const SMALL = 8;

// The app server over a stub faucet listener, which answers like the real
// one: a new payout for a request it has not seen, a pending one after, and
// its backlog as `queued` (`backlog`, else the welcomes it has taken). It
// keeps the level each was sent with. A request marked `pay`d is one it paid
// before (redelivering), which its `/welcome-status` names a coin for; one
// marked `queue`d it holds unpaid in its queue, which it says is `queued`.
async function app(t, listener = true, env = {}) {
  let failNext = false, posts = 0, backlog = null, lookups = 0;
  const seen = new Set(), levels = [], paidBefore = new Set(), queuedBefore = new Set();
  const faucet = http.createServer(async (req, res) => {
    let body = ""; for await (const chunk of req) body += chunk;
    const { request, level } = JSON.parse(body);
    if (req.url === "/welcome-status") {
      lookups++;
      res.writeHead(200); return res.end(JSON.stringify({ payment_coins: paidBefore.has(request) ? ["ab".repeat(32)] : [], queued: queuedBefore.has(request) }));
    }
    posts++; levels.push(level);
    if (failNext) { failNext = false; res.writeHead(503); return res.end(); }
    if (paidBefore.has(request)) { res.writeHead(202); return res.end(JSON.stringify({ queued: 0, payment_status: "redelivering", payment_coins: ["ab".repeat(32)] })); }
    if (queuedBefore.has(request)) { res.writeHead(202); return res.end(JSON.stringify({ queued: 1, payment_status: "pending", payment_coins: [] })); }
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
  const post = async (route, request, extra = {}, from) => {
    const headers = { "Content-Type": "application/json", ...(from ? { "X-Forwarded-For": from } : {}) };
    const res = await fetch(`${url}${route}`, { method: "POST", headers, body: JSON.stringify({ request, ...extra }) });
    assert.equal(res.status, 200);
    return res.json();
  };
  return {
    url,
    posts: () => posts,
    lookups: () => lookups,
    pay: (request) => { paidBefore.add(request); },
    queue: (request) => { queuedBefore.add(request); },
    levels: () => levels,
    fail: () => { failNext = true; },
    backlog: (queued) => { backlog = queued; },
    create: (request, extra, from) => post("/create", request, extra, from),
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
// now each further welcome costs twice the work of the last, up to the
// address's hourly cap, past which it is refused without a challenge.
test("server: one client's welcomes cost doubling work up to its hourly cap", async t => {
  const server = await app(t);
  assert.equal((await server.create("free")).welcome, true);
  for (let level = 1; level < CAPS.address.hour; level++) {
    const challenge = (await server.create(`w${level}`)).challenge;
    assert.equal(challenge.parameters.data.level, level);
    const { solution } = await solved(challenge);
    const scale = 2 ** (level - 1);
    assert.ok(solution.counter >= SMALL * scale && solution.counter <= 2 * SMALL * scale, `level ${level}: ${solution.counter}`);
    assert.equal((await server.create(`w${level}`, { challenge, solution })).welcome, true);
  }
  assert.deepEqual(await server.create("one-more"), { welcome: false, error: "limit" });
  assert.equal(server.posts(), CAPS.address.hour);
  assert.deepEqual(server.levels(), [0, 1, 2], "the faucet is sent each welcome's level");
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
  // That is the address's third new welcome this hour: it is at its cap.
  assert.deepEqual(await server.create("b"), { welcome: false, error: "limit" });
  // A retry is challenged first, then refused as the new payout it would be.
  const posts = server.posts();
  assert.deepEqual((await through(server.retry, "fresh-3")).answer, { welcome: false, error: "limit" });
  assert.equal(server.posts(), posts);
  // A welcome this server had the faucet take is still recovered, unasked.
  const lookups = server.lookups();
  assert.equal((await through(server.retry, "a")).answer.payment_status, "pending");
  assert.equal(server.lookups(), lookups, "a request known here needs no lookup");
  // So is one the faucet paid before (before a restart, say), once it says so.
  server.pay("paid-before");
  const recovered = await through(server.retry, "paid-before");
  assert.deepEqual(recovered.levels, [3]);
  assert.equal(recovered.answer.payment_status, "redelivering");
  assert.ok(server.lookups() > lookups);
  // And one the faucet still has queued, unpaid (taken before a restart of
  // this server, say): a recovery too, not a new payout refused.
  server.queue("queued-before");
  const waiting = await through(server.retry, "queued-before");
  assert.deepEqual(waiting.levels, [3]);
  assert.equal(waiting.answer.payment_status, "pending");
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
  // A /64's second welcome is its own level 1; the /48's tenth is its
  // hourly cap, so an eleventh, from a /64 not seen before, is refused.
  assert.deepEqual((await through(server.create, "v6-0-again", "2001:db8:1:0::2")).levels, [1]);
  assert.equal(CAPS.network.hour, 10);
  assert.deepEqual(await server.create("v6-9", undefined, "2001:db8:1:9::1"), { welcome: false, error: "limit" });
  assert.equal((await server.create("other-48-again", undefined, "2001:db8:3::1")).welcome, true);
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
  // An address's hourly cap is as many levels as one address reaches.
  for (let level = 1; level < CAPS.address.hour; level++) {
    const start = performance.now();
    assert.deepEqual((await through(server.create, `real-${level}`)).levels, [level]);
    t.diagnostic(`level ${level}: ${((performance.now() - start) / 1000).toFixed(2)} s`);
  }
});

// A handler with injected verification, faucet and clock, called directly.
// `answer` is the faucet's answer, or a function of the request giving it.
function handler({ welcomeEnabled = true, solvedOnce = async () => true, now = () => 0, intel, overloaded, welcomeKnown, welcome, answer = { welcome: true, payment_status: "new" } } = {}) {
  let submissions = 0, challenges = 0;
  const create = createAdmissionHandler({
    welcomeEnabled,
    solvedOnce,
    welcome: welcome ?? (async request => { submissions++; return typeof answer === "function" ? answer(request) : answer; }),
    createChallenge: async level => { challenges++; return { parameters: { data: { level } } }; },
    now,
    ...(intel ? { intel } : {}),
    ...(overloaded ? { overloaded } : {}),
    ...(welcomeKnown ? { welcomeKnown } : {}),
  });
  const invoke = async (request, extra = {}, address = "127.0.0.1", retry = false) => {
    const req = Readable.from([JSON.stringify({ request, ...extra })]);
    req.headers = { "content-type": "application/json" };
    req.socket = { remoteAddress: address };
    const res = {
      writeHead(status) { this.status = status; },
      end(body) { this.body = JSON.parse(body); },
    };
    await create(req, res, retry);
    return res.body;
  };
  return { invoke, submissions: () => submissions, challenges: () => challenges, stats: () => create.stats() };
}

const LIMIT = { welcome: false, error: "limit" };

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
  let time = Date.UTC(2026, 10, 26, 12);
  const { invoke } = handler({ intel, now: () => time });
  assert.equal((await invoke("home", {}, "192.0.2.1")).welcome, true, "an ordinary address's first is free");
  assert.equal((await invoke("server", {}, "10.0.0.1")).challenge.parameters.data.level, FLAGGED_LEVEL);
  // Each from its own /24 at the same provider: the operator's count rises a
  // level per two, past the flagged floor once it reaches twelve, which its
  // hourly cap of five lets it reach in the third hour (five, then 4 + 5,
  // then 8 + 4).
  let n = 0;
  for (const [hour, welcomes] of [[0, 5], [1, 5], [2, 4]]) {
    time = Date.UTC(2026, 10, 26, 12 + hour);
    for (let i = 0; i < welcomes; i++, n++) {
      assert.equal((await invoke(`farm-${n}`, atLevel(FLAGGED_LEVEL), `10.0.${n}.1`)).welcome, true, `server ${n}`);
    }
  }
  assert.equal((await invoke("farm-next", {}, `10.0.${n}.1`)).challenge.parameters.data.level, FLAGGED_LEVEL + 1);
  assert.equal((await invoke("home-2", {}, "198.51.100.1")).welcome, true, "other operators are untouched");
});

test("server: the intelligence file flags addresses through the real server", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "ip-intel-test-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "ip-intel.txt");
  await writeFile(file, compile({ asnTable: "203.0.113.0\t203.0.113.255\t64500\tZZ\tHOSTING", hostingAsns: new Set([64500]), flagged: [] }));
  const server = await app(t, true, { TRUST_PROXY: "loopback", IP_INTEL_FILE: file });
  // Its work at that level doubles as at the levels below it.
  const challenge = (await server.create("rented", undefined, "203.0.113.9")).challenge;
  assert.equal(challenge.parameters.data.level, FLAGGED_LEVEL);
  const { solution } = await solved(challenge);
  const scale = 2 ** (FLAGGED_LEVEL - 1);
  assert.ok(solution.counter >= SMALL * scale && solution.counter <= 2 * SMALL * scale, `level ${FLAGGED_LEVEL}: ${solution.counter}`);
  assert.equal((await server.create("rented", { challenge, solution }, "203.0.113.9")).welcome, true);
  // A flagged address's hourly cap is one.
  assert.deepEqual(await server.create("rented-2", undefined, "203.0.113.9"), { welcome: false, error: "limit" });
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

// A solution signed for the top level meets whatever level is asked, so
// these tests see the caps alone.
const top = atLevel(MAX_LEVEL);
const START = Date.UTC(2026, 10, 26, 12);
const HOURS = h => START + h * 3_600_000;

test("server: an address is paid at most its hourly and daily caps, each window starting again once it ends", async () => {
  assert.deepEqual(CAPS.address, { hour: 3, day: 10 });
  let time = START;
  const { invoke, submissions } = handler({ now: () => time });
  let n = 0;
  const next = () => invoke(`w${n++}`, top, "192.0.2.1");
  // Three an hour, for three hours, and a tenth in the fourth: the day's cap.
  for (const [hour, welcomes] of [[0, 3], [1, 3], [2, 3], [3, 1]]) {
    time = HOURS(hour);
    for (let i = 0; i < welcomes; i++) assert.equal((await next()).payment_status, "new", `hour ${hour}, welcome ${i}`);
    assert.deepEqual(await next(), LIMIT, `hour ${hour}`);
  }
  time = HOURS(23) + 3_599_999;
  assert.deepEqual(await next(), LIMIT, "the day's cap holds to the end of its day");
  assert.equal(submissions(), 10);
  // A day after its first welcome, the address counts from zero again.
  time = HOURS(24);
  assert.equal((await next()).payment_status, "new");
  assert.equal((await invoke("other", top, "192.0.2.2")).payment_status, "new", "another address of the /24 has caps of its own");
});

test("server: the addresses of one /24 or /48 share their network's caps", async () => {
  assert.deepEqual(CAPS.network, { hour: 10, day: 30 });
  let time = START;
  const { invoke } = handler({ now: () => time });
  let n = 0;
  // One welcome an hour from each of ten addresses of 192.0.2.0/24.
  for (const hour of [0, 1, 2]) {
    time = HOURS(hour);
    for (let i = 1; i <= 10; i++) assert.equal((await invoke(`v4-${n++}`, top, `192.0.2.${i}`)).payment_status, "new", `hour ${hour}, address ${i}`);
    assert.deepEqual(await invoke(`v4-${n++}`, top, "192.0.2.11"), LIMIT, `an eleventh address in hour ${hour}`);
  }
  time = HOURS(3);
  assert.deepEqual(await invoke(`v4-${n++}`, top, "192.0.2.12"), LIMIT, "thirty in a day");
  assert.equal((await invoke("next-24", top, "192.0.3.1")).payment_status, "new", "the next /24 is untouched");
  // The /64s of one /48 likewise.
  for (let i = 0; i < 10; i++) assert.equal((await invoke(`v6-${i}`, top, `2001:db8:1:${i}::1`)).payment_status, "new");
  assert.deepEqual(await invoke("v6-10", top, "2001:db8:1:a::1"), LIMIT);
});

test("server: a flagged address and its operator have caps of their own", async () => {
  assert.deepEqual(CAPS.flaggedAddress, { hour: 1, day: 2 });
  assert.deepEqual(CAPS.operator, { hour: 5, day: 20 });
  // AS 64500 hosts 10.0.0.0/8.
  const intel = address => address.startsWith("10.") ? { flagged: true, asn: 64500 } : { flagged: false, asn: null };
  let time = START;
  const { invoke } = handler({ intel, now: () => time });
  // One address: one an hour, two a day.
  assert.equal((await invoke("vps-0", top, "10.1.0.1")).payment_status, "new");
  assert.deepEqual(await invoke("vps-1", top, "10.1.0.1"), LIMIT);
  time = HOURS(1);
  assert.equal((await invoke("vps-1", top, "10.1.0.1")).payment_status, "new");
  time = HOURS(2);
  assert.deepEqual(await invoke("vps-2", top, "10.1.0.1"), LIMIT, "two a day");
  // The operator, across addresses of their own /24s: five an hour, and
  // twenty a day, two of them taken above.
  let n = 0;
  const farm = () => invoke(`farm-${n}`, top, `10.2.${n++}.1`);
  for (const [hour, welcomes] of [[2, 5], [3, 5], [4, 5], [5, 3]]) {
    time = HOURS(hour);
    for (let i = 0; i < welcomes; i++) assert.equal((await farm()).payment_status, "new", `hour ${hour}, server ${i}`);
    assert.deepEqual(await farm(), LIMIT, `hour ${hour}`);
  }
  assert.equal((await invoke("home", top, "192.0.2.1")).payment_status, "new", "an ordinary address is untouched");
});

test("server: a capped client's create is refused before a challenge is made or a solution checked", async () => {
  let checked = 0;
  const { invoke, challenges } = handler({ solvedOnce: async () => { checked++; return true; } });
  for (let i = 0; i < CAPS.address.hour; i++) assert.equal((await invoke(`w${i}`, top)).welcome, true);
  const before = { checked, challenges: challenges() };
  assert.deepEqual(await invoke("asks"), LIMIT);
  assert.deepEqual(await invoke("solved", top), LIMIT);
  assert.deepEqual({ checked, challenges: challenges() }, before);
  // A retry is challenged first, and refused once solved if it would be a
  // new payout (the default lookup knows of no payment).
  assert.ok((await invoke("retried", {}, "127.0.0.1", true)).challenge);
  assert.deepEqual(await invoke("retried", top, "127.0.0.1", true), LIMIT);
});

test("server: refused and non-new welcomes leave the caps as they were; garbage counts", async () => {
  const answer = request => request.startsWith("empty") ? { welcome: false, error: "empty" }
    : request.startsWith("full") ? { welcome: false, error: "full" }
    : request.startsWith("pending") ? { welcome: true, payment_status: "pending" }
    : request.startsWith("again") ? { welcome: true, payment_status: "redelivering" }
    : request.startsWith("garbage") ? { welcome: false, error: "request" }
    : { welcome: true, payment_status: "new" };
  const { invoke } = handler({ answer });
  for (const kind of ["empty", "full", "pending", "again"]) {
    for (let i = 0; i < 5; i++) assert.notDeepEqual(await invoke(`${kind}-${i}`, top), LIMIT);
  }
  for (let i = 0; i < CAPS.address.hour; i++) assert.equal((await invoke(`new-${i}`, top)).payment_status, "new", `new ${i}`);
  assert.deepEqual(await invoke("new-last", top), LIMIT);
  // A request the faucet cannot pay counts, as it does for the levels.
  const other = "198.51.100.1";
  for (let i = 0; i < CAPS.address.hour; i++) assert.deepEqual(await invoke(`garbage-${i}`, top, other), { welcome: false, error: "request" });
  assert.deepEqual(await invoke("new-other", top, other), LIMIT);
});

test("server: concurrent solved requests cannot pass a cap", async () => {
  const verifications = [];
  let deferred = false;
  const { invoke, submissions } = handler({
    solvedOnce: () => deferred ? new Promise(resolve => verifications.push(resolve)) : Promise.resolve(true),
  });
  for (let i = 0; i < CAPS.address.hour - 1; i++) assert.equal((await invoke(`w${i}`, top)).welcome, true);
  // One welcome left under the cap, and eight solutions checked at once.
  deferred = true;
  const calls = Array.from({ length: 8 }, (_, i) => invoke(`racing-${i}`, top));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(verifications.length, 8);
  for (const finish of verifications) finish(true);
  const answers = await Promise.all(calls);
  assert.equal(answers.filter(answer => answer.payment_status === "new").length, 1);
  assert.equal(answers.filter(answer => answer.error === "limit").length, 7);
  assert.equal(submissions(), CAPS.address.hour);
});

test("server: a capped client's retry recovers a welcome already taken, and only that", async () => {
  const lookedUp = [];
  let faucet = request => request === "paid-before";
  const seen = new Set();
  const answer = request => request === "paid-before" ? { welcome: true, payment_status: "redelivering" }
    : seen.has(request) ? { welcome: true, payment_status: "pending" }
    : (seen.add(request), { welcome: true, payment_status: "new" });
  const { invoke, submissions, challenges } = handler({
    answer, welcomeKnown: async request => { lookedUp.push(request); return faucet(request); },
  });
  const retry = (request, extra = {}) => invoke(request, extra, "127.0.0.1", true);
  for (let i = 0; i < CAPS.address.hour; i++) assert.equal((await invoke(`w${i}`, top)).payment_status, "new");
  // A welcome the faucet took through this server: no lookup, the captcha as
  // for any retry, and its recovery never counts.
  assert.ok((await retry("w0")).challenge);
  assert.equal((await retry("w0", top)).payment_status, "pending");
  assert.deepEqual(lookedUp, []);
  // One the server does not know is looked up only once its challenge is
  // solved. One the faucet says it paid (before a restart, say) recovers.
  assert.ok((await retry("paid-before")).challenge);
  assert.deepEqual(lookedUp, []);
  assert.equal((await retry("paid-before", top)).payment_status, "redelivering");
  assert.deepEqual(lookedUp, ["paid-before"]);
  // One it has not paid would be a new payout: refused, and never sent on.
  const sent = submissions();
  assert.ok((await retry("never-seen")).challenge);
  assert.deepEqual(await retry("never-seen", top), LIMIT);
  assert.deepEqual(lookedUp, ["paid-before", "never-seen"]);
  assert.equal(submissions(), sent);
  // An initial request is never looked up: a capped client's is refused.
  assert.deepEqual(await invoke("paid-before", top), LIMIT);
  // A faucet that cannot be asked leaves the retry unanswered, not refused.
  faucet = () => { throw new Error("down"); };
  assert.deepEqual(await retry("unknown", top), { welcome: false, error: "unavailable" });
  assert.equal(submissions(), sent);
  assert.equal(lookedUp.length, 3);
});

test("server: a repeated initial request from a client now capped gets its first answer", async () => {
  const { invoke, submissions } = handler();
  const first = await invoke("w0", top);
  for (let i = 1; i < CAPS.address.hour; i++) await invoke(`w${i}`, top);
  assert.deepEqual(await invoke("w3", top), LIMIT);
  assert.deepEqual(await invoke("w0"), first);
  assert.equal(submissions(), CAPS.address.hour);
});

test("server: with no faucet there are no caps, only proof of work", async () => {
  const { invoke, submissions } = handler({ welcomeEnabled: false, answer: { welcome: false, error: "disabled" } });
  for (let i = 0; i < CAPS.address.day + 2; i++) assert.notDeepEqual(await invoke(`mint-${i}`, top), LIMIT);
  assert.equal(submissions(), CAPS.address.day + 2);
});

// Every string in `value`, with the key it is under.
const strings = (value, key = null) => typeof value === "string" ? [[key, value]]
  : value && typeof value === "object" ? Object.entries(value).flatMap(([k, v]) => strings(v, k)) : [];

const ISO = time => new Date(time).toISOString();
const ZERO = { requests: 0, welcomed: 0, refused: 0, challenged: 0, top_network_share: 0 };

test("server: admission stats count each kind in the hour", async () => {
  let time = START + 30 * 60_000;
  const { invoke, stats } = handler({ now: () => time });
  assert.equal((await invoke("a")).welcome, true);
  assert.ok((await invoke("b")).challenge);
  assert.equal((await invoke("b", top)).welcome, true);
  assert.equal((await invoke("c", top)).welcome, true);
  assert.deepEqual(await invoke("d"), LIMIT);
  // A replayed initial request is not counted again; nor is a bad body.
  assert.equal((await invoke("a")).welcome, true);
  assert.deepEqual(stats(), {
    hour: ISO(START),
    current: { since: ISO(time), requests: 5, welcomed: 3, refused: 1, challenged: 1, top_network_share: 1 },
    // Started within this hour: none of the previous hour was counted.
    previous: { since: ISO(time), ...ZERO },
  });
});

test("server: admission stats roll over each hour", async () => {
  let time = START + 30 * 60_000;
  const started = time;
  const { invoke, stats } = handler({ now: () => time });
  await invoke("a");
  await invoke("b");
  time = HOURS(1) + 60_000;
  assert.deepEqual(stats(), {
    hour: ISO(HOURS(1)),
    current: { since: ISO(HOURS(1)), ...ZERO },
    previous: { since: ISO(started), requests: 2, welcomed: 1, refused: 0, challenged: 1, top_network_share: 1 },
  });
  await invoke("c", {}, "198.51.100.1");
  time = HOURS(2);
  assert.deepEqual(stats().previous, { since: ISO(HOURS(1)), requests: 1, welcomed: 1, refused: 0, challenged: 0, top_network_share: 1 });
  // An hour with nothing in it is an empty previous hour, counted whole.
  time = HOURS(4);
  assert.deepEqual(stats(), { hour: ISO(HOURS(4)), current: { since: ISO(HOURS(4)), ...ZERO }, previous: { since: ISO(HOURS(3)), ...ZERO } });
});

test("server: admission stats give the busiest network's share, and nothing that names it", async () => {
  let time = START;
  const { invoke, stats } = handler({ now: () => time });
  // Six requests from addresses of one /24, four from four others.
  for (let i = 1; i <= 6; i++) await invoke(`farm-${i}`, top, `192.0.2.${i}`);
  for (let i = 1; i <= 4; i++) await invoke(`home-${i}`, top, `198.51.${100 + i}.1`);
  const answer = stats();
  assert.equal(answer.current.requests, 10);
  assert.equal(answer.current.top_network_share, 0.6);
  // Only the hour and the two `since` are strings: no key, hash, prefix or address.
  assert.deepEqual(strings(answer).map(([key]) => key).sort(), ["hour", "since", "since"]);
  assert.ok(!JSON.stringify(answer).includes("192.0.2"));
  // Rounded to two decimals.
  const thirds = handler({ now: () => time });
  for (const from of ["192.0.2.1", "198.51.100.1", "203.0.113.1"]) await thirds.invoke(from, top, from);
  assert.equal(thirds.stats().current.top_network_share, 0.33);
});

test("server: GET /metrics/admission serves the counts beside /metrics", async t => {
  const server = await app(t);
  assert.equal((await server.create("a")).welcome, true);
  assert.ok((await server.create("b")).challenge);
  const res = await fetch(`${server.url}/metrics/admission`);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get("cache-control"), "no-store");
  const answer = await res.json();
  assert.deepEqual(Object.keys(answer).sort(), ["current", "hour", "previous"]);
  assert.equal(answer.hour, ISO(Math.floor(Date.parse(answer.current.since) / 3_600_000) * 3_600_000));
  assert.deepEqual({ ...answer.current, since: undefined }, { since: undefined, requests: 2, welcomed: 1, refused: 0, challenged: 1, top_network_share: 1 });
  // The milestone routes are as they were.
  assert.deepEqual(await (await fetch(`${server.url}/metrics`)).json(), {});
  assert.equal((await fetch(`${server.url}/metrics/admission`, { method: "POST" })).status, 404);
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
