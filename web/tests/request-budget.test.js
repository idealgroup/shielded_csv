import assert from "node:assert/strict";
import test from "node:test";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { bucketLimiter, busyAnswer, requestBudget, takeAll } from "../create-handler.js";

// A budget check with an injected clock; `ask(method, path, address)` sends
// a request from `address` (the connection's peer, or with `forwarded` the
// X-Forwarded-For it carries) and returns the seconds to wait, 0 when it fits.
function budget(options = {}) {
  let time = 1_000_000;
  const wait = requestBudget({ now: () => time, ...options });
  const ask = (method, pathname, address, forwarded) =>
    wait({ method, socket: { remoteAddress: address }, headers: forwarded ? { "x-forwarded-for": forwarded } : {} }, pathname);
  return { ask, advance: (ms) => { time += ms; } };
}

// Sends `n` requests that must all fit.
function fits(ask, n, ...args) {
  for (let i = 0; i < n; i++) assert.equal(ask(...args), 0, `request ${i}`);
}

test("budget: general, 600 at once per address then 2 a second", () => {
  const { ask, advance } = budget();
  fits(ask, 600, "GET", "/index.html", "192.0.2.1");
  assert.equal(ask("GET", "/index.html", "192.0.2.1"), 1);
  advance(500);
  assert.equal(ask("GET", "/", "192.0.2.1"), 0);
  assert.equal(ask("GET", "/", "192.0.2.1"), 1);
  assert.equal(ask("GET", "/", "192.0.2.2"), 0, "another address of the network goes ahead");
});

test("budget: admission, 60 at once per address then 60 a minute", () => {
  const { ask, advance } = budget();
  const routes = ["/create", "/welcome-retry", "/welcome-status", "/report", "/report/challenge"];
  for (let i = 0; i < 60; i++) assert.equal(ask("POST", routes[i % routes.length], "192.0.2.1"), 0, `request ${i}`);
  for (const route of routes) assert.equal(ask("POST", route, "192.0.2.1"), 1, route);
  assert.equal(ask("GET", "/welcome-retry", "192.0.2.1"), 0, "a GET is not an admission");
  assert.equal(ask("GET", "/report", "192.0.2.1"), 0);
  advance(1000);
  assert.equal(ask("POST", "/create", "192.0.2.1"), 0);
  assert.equal(ask("POST", "/create", "192.0.2.1"), 1);
});

test("budget: milestones, 20 at once per address then 20 an hour", () => {
  const { ask, advance } = budget();
  fits(ask, 20, "POST", "/metrics/wallet_created", "192.0.2.1");
  assert.equal(ask("POST", "/metrics/anything", "192.0.2.1"), 180);
  assert.equal(ask("GET", "/metrics", "192.0.2.1"), 0, "reading the counts is not a milestone");
  advance(180_000);
  assert.equal(ask("POST", "/metrics/first_coin_received", "192.0.2.1"), 0);
  assert.equal(ask("POST", "/metrics/first_coin_received", "192.0.2.1"), 180);
});

test("budget: a spent network refuses a fresh address in it", () => {
  const { ask, advance } = budget();
  // 240 admissions from four addresses of one /24 spend its burst.
  for (let a = 1; a <= 4; a++) fits(ask, 60, "POST", "/create", `192.0.2.${a}`);
  assert.equal(ask("POST", "/create", "192.0.2.5"), 1);
  advance(250);
  assert.equal(ask("POST", "/create", "192.0.2.5"), 0, "the /24 refills 240 a minute");
  assert.equal(ask("POST", "/create", "192.0.2.5"), 1);
  assert.equal(ask("POST", "/create", "198.51.100.1"), 0, "another network is untouched");
  // Likewise the general budget's 2400 over a /24.
  for (let a = 1; a <= 4; a++) fits(ask, 600, "GET", "/", `203.0.113.${a}`);
  assert.equal(ask("GET", "/", "203.0.113.5"), 1);
});

test("budget: an IPv6 /64 is one address", () => {
  const { ask } = budget();
  for (let i = 0; i < 60; i++) assert.equal(ask("POST", "/create", `2001:db8:1:1::${(i + 1).toString(16)}`), 0);
  assert.equal(ask("POST", "/create", "2001:db8:1:1:ffff::1"), 1);
  assert.equal(ask("POST", "/create", "2001:db8:1:2::1"), 0, "another /64 of the /48 has its own");
});

test("budget: a refused request takes nothing", () => {
  const { ask, advance } = budget();
  fits(ask, 60, "POST", "/create", "192.0.2.1");
  // Refused admissions spend none of the general budget: 540 of it are left.
  for (let i = 0; i < 1000; i++) assert.equal(ask("POST", "/create", "192.0.2.1"), 1);
  fits(ask, 540, "GET", "/", "192.0.2.1");
  assert.equal(ask("GET", "/", "192.0.2.1"), 1);
  // And a refusal by the general budget spends no milestone: 100 refused
  // milestone posts, then all 20 of the milestone burst are still there.
  for (let i = 0; i < 100; i++) assert.equal(ask("POST", "/metrics/wallet_created", "192.0.2.1"), 1);
  advance(10_000);
  fits(ask, 20, "POST", "/metrics/wallet_created", "192.0.2.1");
  // The refusals spent none of the network's admissions either: other
  // addresses of the /24 take the 180 left (and the 40 refilled), then no more.
  fits(ask, 60, "POST", "/create", "192.0.2.2");
  fits(ask, 60, "POST", "/create", "192.0.2.3");
  fits(ask, 60, "POST", "/create", "192.0.2.4");
  fits(ask, 40, "POST", "/create", "192.0.2.6");
  assert.equal(ask("POST", "/create", "192.0.2.5"), 1);
});

test("budget: a milestone takes from both its budgets only when both fit", () => {
  const { ask } = budget();
  fits(ask, 20, "POST", "/metrics/wallet_created", "192.0.2.1");
  // Refused by the milestones budget: none of the general budget is spent.
  for (let i = 0; i < 50; i++) assert.equal(ask("POST", "/metrics/wallet_created", "192.0.2.1"), 180);
  fits(ask, 580, "GET", "/", "192.0.2.1");
  assert.equal(ask("GET", "/", "192.0.2.1"), 1);
});

test("budget: a full table leaves clients it cannot hold unlimited", () => {
  const { ask, advance } = budget({ maxClients: 2 });
  fits(ask, 60, "POST", "/create", "192.0.2.1");
  fits(ask, 60, "POST", "/create", "198.51.100.1");
  // Both tiers hold two clients, none of them refilled: a third address in a
  // third network is held by none, so not limited.
  fits(ask, 100, "POST", "/create", "203.0.113.1");
  assert.equal(ask("POST", "/create", "192.0.2.1"), 1, "those held are limited still");
  // Once held buckets have refilled, a minute on, they are dropped to make room.
  advance(10 * 60_000);
  fits(ask, 60, "POST", "/create", "203.0.113.1");
  assert.equal(ask("POST", "/create", "203.0.113.1"), 1);
});

test("budget: REQUEST_LIMITS=off limits nothing", () => {
  const { ask } = budget({ enabled: false });
  fits(ask, 1000, "POST", "/create", "192.0.2.1");
});

test("budget: behind the proxy, the forwarded address counts and the host itself is not limited", () => {
  const { ask } = budget({ trustProxy: true });
  fits(ask, 60, "POST", "/create", "127.0.0.1", "192.0.2.1");
  assert.equal(ask("POST", "/create", "127.0.0.1", "192.0.2.1"), 1);
  assert.equal(ask("POST", "/create", "::1", "10.0.0.1, 192.0.2.1"), 1, "the last forwarded address counts");
  // A loopback peer with no usable forwarded address is a process here.
  fits(ask, 100, "POST", "/create", "127.0.0.1");
  fits(ask, 100, "POST", "/create", "::1", "not-an-address");
  // Another peer is limited by its own address, whatever it forwards.
  fits(ask, 60, "POST", "/create", "198.51.100.1", "192.0.2.9");
  assert.equal(ask("POST", "/create", "198.51.100.1", "192.0.2.10"), 1);
});

test("budget: without the proxy, a loopback peer is limited like any", () => {
  const { ask } = budget();
  fits(ask, 60, "POST", "/create", "127.0.0.1", "192.0.2.1");
  assert.equal(ask("POST", "/create", "127.0.0.1", "198.51.100.1"), 1);
});

test("budget: takeAll checks every limiter before taking from any", () => {
  const one = bucketLimiter({ tiers: [{ v4: 32, v6: 64, burst: 1, perMinute: 1 }] });
  const many = bucketLimiter({ tiers: [{ v4: 32, v6: 64, burst: 5, perMinute: 1 }] });
  assert.equal(takeAll([one, many], "192.0.2.1", 0), 0);
  assert.equal(takeAll([one, many], "192.0.2.1", 0), 60);
  // Four of `many`'s five are left: the refusal took none.
  for (let i = 0; i < 4; i++) assert.equal(takeAll([many], "192.0.2.1", 0), 0);
  assert.equal(takeAll([many], "192.0.2.1", 0), 60);
});

// What `busyAnswer` sends a request with these headers.
function answered(method, headers) {
  const sent = {};
  busyAnswer({ method, headers }, { writeHead: (status, head) => Object.assign(sent, { status, head }), end: (body) => { sent.body = body; } }, 7);
  return sent;
}

test("busy: a page load is answered a page that loads itself again", () => {
  for (const headers of [{ "sec-fetch-dest": "document", accept: "*/*" }, { accept: "text/html,application/xhtml+xml" }]) {
    const { status, head, body } = answered("GET", headers);
    assert.equal(status, 429);
    assert.equal(head["Retry-After"], "7");
    assert.equal(head.Refresh, "7");
    assert.match(head["Content-Type"], /^text\/html/);
    assert.match(body, /busy/);
    assert.match(body, /in 7 seconds/);
    assert.doesNotMatch(body, /<script/);
  }
});

test("busy: any other request is answered the JSON", () => {
  for (const [method, headers] of [
    ["GET", { "sec-fetch-dest": "empty", accept: "text/html" }],
    ["GET", { "sec-fetch-dest": "script" }],
    ["GET", { accept: "application/json" }],
    ["GET", {}],
    ["POST", { "sec-fetch-dest": "document", accept: "text/html" }],
  ]) {
    const { status, head, body } = answered(method, headers);
    assert.equal(status, 429);
    assert.equal(head["Content-Type"], "application/json");
    assert.deepEqual(JSON.parse(body), { error: "busy", retry_after: 7 });
  }
});

// The real server, from a fresh working directory (its metrics file there),
// with `env` added: its URL.
async function server(t, env = {}) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "request-budget-test-"));
  const child = spawn(process.execPath, [new URL("../server.js", import.meta.url).pathname], {
    cwd: dir, env: { ...process.env, HOST: "127.0.0.1", PORT: "0", REQUEST_LIMITS: "", TRUST_PROXY: "", ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit"); child.kill(); await exited;
    }
    await rm(dir, { recursive: true, force: true });
  });
  return new Promise((resolve, reject) => {
    let output = ""; child.stdout.on("data", chunk => { output += chunk; const match = output.match(/localhost:(\d+)/); if (match) resolve(`http://127.0.0.1:${match[1]}`); });
    child.once("exit", code => reject(new Error(`server exited ${code}`))); child.stderr.on("data", () => {});
  });
}

test("server: a spent milestone budget is answered busy and not counted", async t => {
  const url = await server(t);
  for (let i = 0; i < 20; i++) assert.equal((await fetch(`${url}/metrics/wallet_created`, { method: "POST" })).status, 204);
  const refused = await fetch(`${url}/metrics/wallet_created`, { method: "POST" });
  assert.equal(refused.status, 429);
  assert.equal(refused.headers.get("retry-after"), "180");
  assert.deepEqual(await refused.json(), { error: "busy", retry_after: 180 });
  const counts = await (await fetch(`${url}/metrics`)).json();
  assert.deepEqual(Object.values(counts), [{ wallet_created: 20 }]);
});

test("server: REQUEST_LIMITS=off turns the budgets off", async t => {
  const url = await server(t, { REQUEST_LIMITS: "off" });
  for (let i = 0; i < 30; i++) assert.equal((await fetch(`${url}/metrics/wallet_created`, { method: "POST" })).status, 204);
});

test("server: another origin can read the busy answer for a file under /sdk/", async t => {
  const url = await server(t);
  // Asks for `path` until the general budget refuses it (600 requests, and
  // the 2 a second refilled meanwhile).
  const refused = async (path) => {
    for (let i = 0; i < 2000; i++) {
      const answer = await fetch(url + path);
      await answer.arrayBuffer();
      if (answer.status === 429) return answer;
    }
    assert.fail(`${path} was never refused`);
  };
  assert.equal((await refused("/sdk/manifest.json")).headers.get("access-control-allow-origin"), "*");
  assert.equal((await refused("/index.html")).headers.get("access-control-allow-origin"), null);
});
