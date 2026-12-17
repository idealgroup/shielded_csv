import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { Readable } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { createChallenge, solveChallenge } from "altcha-lib";
import { deriveKey } from "../client/src/argon2-key.js";
import { createContactStore, createGitHubIssues, createReportHandler, gitHubFromEnv, parseReport } from "../report-handler.js";
import { fenced, formatIssue, referenceOf, referenceRow, reportRef } from "../client/src/report-format.js";

const WEB = fileURLToPath(new URL("..", import.meta.url));
const { privateKey: KEY, publicKey: PUBLIC } = crypto.generateKeyPairSync("rsa", { modulusLength: 2048 });
const PEM = KEY.export({ type: "pkcs1", format: "pem" });
const KEY_B64 = Buffer.from(PEM).toString("base64");
const context = { build: "65d3149", network: "staging", screen: "send", user_agent: "Mozilla/5.0 (Test)", language: "en-GB" };
// Each report is its own submission (a new `id`) unless one is given.
let reports = 0;
const report = (fields = {}) => ({ id: `submission-${String(++reports).padStart(16, "0")}`, what: "It stayed pending", steps: "1. Open Send", contact: "", context, ...fields });
// A submission's reference as derived independently of report-format.js.
const refOf = (id) => crypto.createHash("sha256").update(`shielded-csv report reference\n${id}`).digest("base64url").slice(0, 22);
// The issue the server files for `sent`: its reference in place of its id.
const issueOf = (sent, fields = {}) => formatIssue({ ref: refOf(sent.id), what: sent.what, steps: sent.steps, context: sent.context, ...fields });

// A request as Node's server hands it over: a body stream with its headers
// and the peer's address.
function request(body, { address = "203.0.113.5", type = "application/json", raw } = {}) {
  const stream = Readable.from([Buffer.from(raw ?? JSON.stringify(body ?? null))]);
  stream.headers = { "content-type": type };
  stream.socket = { remoteAddress: address };
  return stream;
}
function response() {
  return {
    status: 0, headers: {}, body: null,
    setHeader(name, value) { this.headers[name.toLowerCase()] = value; },
    writeHead(status, headers = {}) { this.status = status; for (const [k, v] of Object.entries(headers)) this.headers[k.toLowerCase()] = v; },
    end(text) { this.body = text ? JSON.parse(text) : null; },
  };
}

// The handler over a fake verifier, a fake GitHub and a fake contacts file:
// a solution verifies when it says `ok`, and every challenge has its own nonce.
function setup(options = {}) {
  let time = Date.parse("2026-12-05T10:00:00Z");
  let nonces = 0;
  const filed = [], contacts = [], order = [];
  const handler = createReportHandler({
    enabled: true, contacts: true, network: "staging",
    verify: async (payload) => payload.solution?.ok === true,
    createChallenge: async () => ({ parameters: { nonce: `n${++nonces}` } }),
    fileIssue: async (issue) => { order.push("issue"); filed.push(issue); return 100 + filed.length; },
    saveContact: async (entry) => { order.push("contact"); contacts.push(entry); },
    clientAddress: (req) => req.socket.remoteAddress,
    now: () => time,
    ...options,
  });
  const solved = () => ({ challenge: { parameters: { nonce: `s${++nonces}`, expiresAt: time / 1000 + 600 } }, solution: { ok: true } });
  const call = async (route, body, init) => {
    const res = response();
    await handler[route](request(body, init), res);
    return res;
  };
  return {
    handler, filed, contacts, order, solved, call,
    submit: (fields, init) => call("submit", { ...solved(), report: report(fields) }, init),
    later(ms) { time += ms; },
  };
}

test("report: a solved challenge files the issue the client previews, with labels and its Reference", async () => {
  const app = setup();
  const sent = report();
  const res = await app.call("submit", { ...app.solved(), report: sent });
  assert.equal(res.status, 200);
  assert.deepEqual(res.body, { issue: 101, contact: "none" });
  assert.equal(res.headers["cache-control"], "no-store");
  assert.deepEqual(app.filed[0], issueOf(sent), "the server's issue is the client's preview, from one formatter");
  assert.ok(app.filed[0].body.split("\n").includes(`| Reference | \`${refOf(sent.id)}\` |`), "the reference derived from the id is its Reference row");
  assert.ok(!JSON.stringify(app.filed[0]).includes(sent.id), "the id itself is never published");
  assert.deepEqual(app.filed[0].labels, ["user-report", "network:staging"]);
});

test("report: the network label and Context row are the server's, never the client's", async () => {
  const staging = setup();
  await staging.submit({ context: { ...context, network: "main" } });
  assert.deepEqual(staging.filed[0].labels, ["user-report", "network:staging"]);
  assert.match(staging.filed[0].body, /\| Network \| staging \|/);
  assert.doesNotMatch(staging.filed[0].body, /main/);
  await staging.submit({ context: { screen: "send" } });
  assert.deepEqual(staging.filed[1].labels, ["user-report", "network:staging"], "a client naming none gets the server's");
  const none = setup({ network: null });
  await none.submit({ context: { ...context, network: "main" } });
  assert.deepEqual(none.filed[0].labels, ["user-report"]);
  assert.doesNotMatch(none.filed[0].body, /\| Network \|/);
});

test("report: refused without a solved challenge, and a nonce counts once", async () => {
  const app = setup();
  assert.deepEqual((await app.call("submit", { report: report() })).body, { error: "challenge" });
  assert.deepEqual((await app.call("submit", { challenge: { parameters: { nonce: "x" } }, solution: { ok: false }, report: report() })).body, { error: "challenge" });
  const replay = { ...app.solved(), report: report() };
  assert.equal((await app.call("submit", replay)).status, 200);
  const again = await app.call("submit", { ...replay, report: report() });
  assert.equal(again.status, 400);
  assert.deepEqual(again.body, { error: "challenge" });
  assert.equal(app.filed.length, 1);
});

test("report: 413 past 8 KiB, 415 without JSON, 400 for over-long fields, wrong types and unknown keys", async () => {
  const app = setup();
  const big = await app.call("submit", null, { raw: JSON.stringify({ ...app.solved(), report: report({ what: "x".repeat(9000) }) }) });
  assert.equal(big.status, 413);
  assert.deepEqual(big.body, { error: "too_large" });
  assert.equal((await app.call("submit", { report: report() }, { type: "text/plain" })).status, 415);
  for (const bad of [
    report({ what: "x".repeat(2001) }), report({ steps: "x".repeat(2001) }), report({ contact: "x".repeat(201) }),
    report({ what: "   " }), report({ what: 5 }), report({ extra: "x" }), report({ context: { ...context, referrer: "x" } }),
    report({ context: [] }), report({ id: undefined }), report({ id: "x".repeat(21) }), report({ id: "x".repeat(65) }),
    report({ id: `${"x".repeat(21)}=` }), report({ id: 12345678901234567890123 }), report({ ref: "A".repeat(22) }),
  ]) {
    const res = await app.call("submit", { ...app.solved(), report: bad });
    assert.equal(res.status, 400, JSON.stringify(bad).slice(0, 80));
    assert.deepEqual(res.body, { error: "invalid" });
  }
  assert.equal((await app.call("submit", { ...app.solved(), report: report(), extra: 1 })).status, 400);
  assert.equal((await app.call("submit", null, { raw: "{not json" })).status, 400);
  assert.equal(app.filed.length, 0);
  for (const id of ["A".repeat(22), "a-_9".repeat(16)]) {
    assert.equal((await app.call("submit", { ...app.solved(), report: report({ id }) })).status, 200, `an id of ${id.length}`);
  }
});

test("report: context values failing their patterns are dropped, not published", () => {
  const parsed = parseReport({ report: report({ context: { build: "NOT-HEX", network: "mainnet", screen: "send", user_agent: "a\nb", language: "en GB" } }) });
  assert.deepEqual(parsed.context, { screen: "send" });
});

test("report: 5 an hour and 20 a day per client, with Retry-After; other clients unaffected", async () => {
  const app = setup();
  for (let i = 0; i < 5; i++) assert.equal((await app.submit()).status, 200);
  const limited = await app.submit();
  assert.equal(limited.status, 429);
  assert.deepEqual(limited.body, { error: "rate_limited" });
  assert.equal(limited.headers["retry-after"], "3600");
  assert.equal((await app.submit({}, { address: "198.51.100.9" })).status, 200, "another client has its own quota");
  app.later(30 * 60_000);
  assert.equal((await app.submit()).headers["retry-after"], "1800");
  // Four more hours of five fill the day's twenty.
  for (let hour = 0; hour < 3; hour++) {
    app.later(3_600_000);
    for (let i = 0; i < 5; i++) assert.equal((await app.submit()).status, 200, `hour ${hour} report ${i}`);
  }
  app.later(3_600_000);
  const day = await app.submit();
  assert.equal(day.status, 429);
  assert.ok(Number(day.headers["retry-after"]) > 3600, "the day's cap waits for the first report to age out");
});

test("report: limits come from the options (REPORT_HOURLY, REPORT_DAILY)", async () => {
  const app = setup({ hourly: 1, daily: 1 });
  assert.equal((await app.submit()).status, 200);
  assert.equal((await app.submit()).status, 429);
});

test("report: the whole server's daily cap answers 503 until UTC midnight", async () => {
  const app = setup({ dailyTotal: 2 });
  assert.equal((await app.submit({}, { address: "192.0.2.1" })).status, 200);
  assert.equal((await app.submit({}, { address: "192.0.2.2" })).status, 200);
  const capped = await app.submit({}, { address: "192.0.2.3" });
  assert.equal(capped.status, 503);
  assert.deepEqual(capped.body, { error: "unavailable" });
  app.later(14 * 3_600_000);
  assert.equal((await app.submit({}, { address: "192.0.2.3" })).status, 200, "a new UTC day");
});

test("report: a GitHub failure answers 503 and gives the report's place back; the contact is not kept", async () => {
  let fail = true;
  const app = setup({ hourly: 1, fileIssue: async () => { if (fail) throw new Error("down"); return 9; } });
  const res = await app.submit({ contact: "me@example.org" });
  assert.equal(res.status, 503);
  assert.deepEqual(res.body, { error: "unavailable" });
  assert.deepEqual(app.contacts, []);
  fail = false;
  assert.equal((await app.submit({ contact: "me@example.org" })).status, 200, "the failed report used none of the hour's one");
});

test("report: the contact never reaches GitHub and is saved only after the issue exists", async () => {
  const app = setup();
  await app.submit({ contact: "  me@example.org  " });
  assert.deepEqual(app.order, ["issue", "contact"]);
  assert.ok(!JSON.stringify(app.filed).includes("me@example.org"));
  assert.equal(app.contacts[0].issue, 101);
  assert.equal(app.contacts[0].contact, "me@example.org");
  assert.match(app.contacts[0].time, /^2026-12-05T/);
  await app.submit({ contact: "" });
  assert.equal(app.contacts.length, 1, "no line without a contact");
  const off = setup({ contacts: false });
  await off.submit({ contact: "me@example.org" });
  assert.deepEqual(off.contacts, [], "without a contacts file a contact is not kept");
  assert.deepEqual((await off.call("status")).body, { enabled: true, contact: false });
});

test("report: disabled without a credential: GET says so, the others answer 503", async () => {
  const app = setup({ enabled: false });
  assert.deepEqual((await app.call("status")).body, { enabled: false, contact: false });
  assert.equal((await app.call("challenge")).status, 503);
  assert.deepEqual((await app.submit()).body, { error: "unavailable" });
  assert.equal(app.filed.length, 0);
});

test("report: challenges go through the challenge limiter and the overload check", async () => {
  let waits = 0;
  const app = setup({ challengeWait: () => (waits++ ? 7 : 0) });
  assert.ok((await app.call("challenge")).body.challenge);
  const busy = await app.call("challenge");
  assert.equal(busy.status, 429);
  assert.equal(busy.headers["retry-after"], "7");
  const loaded = setup({ overloaded: () => true });
  assert.equal((await loaded.call("challenge")).status, 429);
});

test("report: a resent submission answers its issue again, with no filing, quota or challenge", async () => {
  const app = setup({ hourly: 2 });
  const sent = report({ contact: "me@example.org" });
  const first = await app.call("submit", { ...app.solved(), report: sent });
  assert.deepEqual(first.body, { issue: 101, contact: "saved" });
  for (const body of [{ ...app.solved(), report: sent }, { report: sent }, { challenge: { parameters: { nonce: "spent" } }, solution: { ok: false }, report: sent }]) {
    const again = await app.call("submit", body);
    assert.equal(again.status, 200);
    assert.deepEqual(again.body, { issue: 101, contact: "saved" }, "the first answer, contact result included");
  }
  assert.equal(app.filed.length, 1);
  assert.equal(app.contacts.length, 1);
  assert.equal((await app.submit()).status, 200, "the resends used none of the hour's two");
  assert.equal((await app.submit()).status, 429);
  assert.equal((await app.call("submit", { report: sent })).status, 200, "a resend is answered past the quota too");
});

test("report: another report under a filed id is refused as invalid", async () => {
  const app = setup();
  const sent = report({ contact: "me@example.org" });
  await app.call("submit", { ...app.solved(), report: sent });
  for (const changed of [{ what: "Something else" }, { steps: "2. Open Receive" }, { contact: "other@example.org" }, { contact: "" }, { context: { ...context, screen: "home" } }]) {
    const res = await app.call("submit", { ...app.solved(), report: { ...sent, ...changed } });
    assert.equal(res.status, 400, JSON.stringify(changed));
    assert.deepEqual(res.body, { error: "invalid" });
  }
  // The client's network claim is not part of the issue, so it changes nothing.
  assert.deepEqual((await app.call("submit", { report: { ...sent, context: { ...context, network: "main" } } })).body, { issue: 101, contact: "saved" });
  assert.equal(app.filed.length, 1);
});

test("report: two sends of one submission at once file one issue, and both get it", async () => {
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  const filed = [];
  const app = setup({ fileIssue: async (issue) => { filed.push(issue); await held; return 77; } });
  const sent = report();
  const a = app.call("submit", { ...app.solved(), report: sent });
  await new Promise((resolve) => setImmediate(resolve));
  const b = app.call("submit", { ...app.solved(), report: sent });
  const c = app.call("submit", { report: { ...sent, what: "Changed meanwhile" } });
  await new Promise((resolve) => setImmediate(resolve));
  release();
  const [ra, rb, rc] = await Promise.all([a, b, c]);
  assert.deepEqual([ra.body, rb.body], [{ issue: 77, contact: "none" }, { issue: 77, contact: "none" }]);
  assert.deepEqual(rc.body, { error: "invalid" }, "another report under the id being filed");
  assert.equal(filed.length, 1);
});

test("report: a failed filing is not remembered, so the same submission files on retry", async () => {
  let fail = true;
  const app = setup({ fileIssue: async () => { if (fail) throw new Error("down"); return 5; } });
  const sent = report();
  assert.equal((await app.call("submit", { ...app.solved(), report: sent })).status, 503);
  fail = false;
  assert.equal((await app.call("submit", { report: sent })).status, 400, "not a resend: it needs a challenge");
  assert.deepEqual((await app.call("submit", { ...app.solved(), report: sent })).body, { issue: 5, contact: "none" });
});

test("report: a filed id is kept a day, and the 10,000 newest at most", async () => {
  const app = setup();
  const sent = report();
  await app.call("submit", { ...app.solved(), report: sent });
  app.later(24 * 3_600_000 - 1);
  assert.equal((await app.call("submit", { report: sent })).status, 200, "within the day");
  app.later(1);
  assert.equal((await app.call("submit", { report: sent })).status, 400, "forgotten after a day: a new submission needing a challenge");
  const many = setup({ hourly: 20_000, daily: 20_000, dailyTotal: 20_000 });
  const oldest = report();
  await many.call("submit", { ...many.solved(), report: oldest });
  const second = report();
  await many.call("submit", { ...many.solved(), report: second });
  for (let i = 0; i < 9_999; i++) {
    if (i % 5_000 === 0) many.later(601_000); // spent nonces expire, as they would
    assert.equal((await many.submit()).status, 200);
  }
  assert.equal(many.filed.length, 10_001);
  assert.equal((await many.call("submit", { report: oldest })).status, 400, "the oldest dropped");
  assert.deepEqual((await many.call("submit", { report: second })).body, { issue: 102, contact: "none" }, "the rest kept");
});

test("report: the answer says whether the contact was kept: saved, failed or none", async () => {
  const app = setup();
  assert.deepEqual((await app.submit({ contact: "me@example.org" })).body, { issue: 101, contact: "saved" });
  assert.deepEqual((await app.submit({ contact: "" })).body, { issue: 102, contact: "none" });
  const broken = setup({ saveContact: async () => { throw Object.assign(new Error("full"), { code: "ENOSPC" }); } });
  const errors = [];
  const log = console.error;
  console.error = (line) => errors.push(line);
  try {
    assert.deepEqual((await broken.submit({ contact: "me@example.org" })).body, { issue: 101, contact: "failed" });
  } finally { console.error = log; }
  assert.deepEqual(errors, ["report: could not save the contact for issue #101 (ENOSPC)"]);
  const off = setup({ contacts: false });
  assert.deepEqual((await off.submit({ contact: "me@example.org" })).body, { issue: 101, contact: "none" }, "no contacts file: none kept");
});

test("report: limits below one an hour or a day are refused; a daily total of 0 takes no reports", async () => {
  for (const bad of [{ hourly: 0 }, { hourly: -1 }, { hourly: 1.5 }, { hourly: NaN }, { daily: 0 }, { daily: "5" }, { dailyTotal: -1 }, { dailyTotal: 0.5 }]) {
    assert.throws(() => setup(bad), RangeError, JSON.stringify(bad));
  }
  const closed = setup({ dailyTotal: 0 });
  const res = await closed.submit();
  assert.equal(res.status, 503);
  assert.deepEqual(res.body, { error: "unavailable" });
});

// The GitHub App: a JWT exchanged for an installation token, kept until
// five minutes before it expires, then the issue.
function fakeGitHub({ issues = [], tokens = [], failIssue = null, failList = null, failApp = null, listed = [] } = {}) {
  let time = Date.parse("2026-12-05T10:00:00Z");
  const lists = [];
  let apps = 0;
  const fetch = async (url, init) => {
    const auth = init.headers.Authorization.replace(/^Bearer /, "");
    if (url === "https://api.github.com/app") {
      apps++;
      assert.equal(init.method, "GET");
      const [head, claims, signature] = auth.split(".");
      assert.ok(crypto.verify("sha256", Buffer.from(`${head}.${claims}`), PUBLIC, Buffer.from(signature, "base64url")), "asked with the app's JWT");
      if (failApp === "offline") throw new TypeError("fetch failed");
      if (failApp === "noslug") return new Response("{}", { status: 200 });
      if (failApp) return new Response("{}", { status: failApp });
      return new Response(JSON.stringify({ slug: "shielded-csv-reports" }), { status: 200 });
    }
    if (url === "https://api.github.com/app/installations/42/access_tokens") {
      const [head, claims, signature] = auth.split(".");
      assert.ok(crypto.verify("sha256", Buffer.from(`${head}.${claims}`), PUBLIC, Buffer.from(signature, "base64url")), "signed RS256 with the app's key");
      const payload = JSON.parse(Buffer.from(claims, "base64url"));
      assert.deepEqual(JSON.parse(Buffer.from(head, "base64url")), { alg: "RS256", typ: "JWT" });
      assert.equal(payload.iss, 1234);
      assert.equal(payload.iat, time / 1000 - 60);
      assert.equal(payload.exp, time / 1000 + 540);
      const token = `ghs_${tokens.length + 1}`;
      tokens.push(token);
      return new Response(JSON.stringify({ token, expires_at: new Date(time + 3_600_000).toISOString() }), { status: 201 });
    }
    assert.equal(init.headers.Authorization, `Bearer ${tokens.at(-1)}`);
    if (init.method === "GET") {
      const query = new URL(url);
      assert.equal(query.pathname, "/repos/idealgroup/shielded_csv/issues");
      lists.push(Object.fromEntries(query.searchParams));
      if (failList === "offline") throw new TypeError("fetch failed");
      if (failList) return new Response("{}", { status: failList });
      const page = Number(query.searchParams.get("page"));
      return new Response(JSON.stringify(listed.slice((page - 1) * 100, page * 100)), { status: 200 });
    }
    assert.equal(url, "https://api.github.com/repos/idealgroup/shielded_csv/issues");
    if (failIssue === "offline") throw new TypeError("fetch failed");
    if (failIssue === "lost") { issues.push(JSON.parse(init.body)); throw new DOMException("timed out", "TimeoutError"); }
    if (failIssue) return new Response("{}", { status: failIssue });
    issues.push(JSON.parse(init.body));
    return new Response(JSON.stringify({ number: issues.length }), { status: 201 });
  };
  return {
    fetch, issues, tokens, lists, listed, now: () => time, later(ms) { time += ms; }, apps: () => apps,
    set failIssue(value) { failIssue = value; }, set failList(value) { failList = value; }, set failApp(value) { failApp = value; },
  };
}

test("report: the GitHub App's token is fetched once and kept until five minutes before it expires", async () => {
  const github = fakeGitHub();
  const { fileIssue: file } = createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv", fetch: github.fetch, now: github.now });
  const issue = formatIssue(report());
  assert.equal(await file(issue), 1);
  assert.deepEqual(github.issues[0], { title: issue.title, body: issue.body, labels: issue.labels });
  await Promise.all([file(issue), file(issue)]);
  assert.equal(github.tokens.length, 1, "one token for every report in its hour");
  github.later(54 * 60_000);
  await file(issue);
  assert.equal(github.tokens.length, 1);
  github.later(2 * 60_000);
  await file(issue);
  assert.equal(github.tokens.length, 2, "a new token within five minutes of expiry");
});

test("report: a refused token is dropped, and GitHub failures log the status only", async (t) => {
  const logged = [];
  t.mock.method(console, "error", (...args) => logged.push(args.join(" ")));
  const github = fakeGitHub({ failIssue: 401 });
  const { fileIssue: file } = createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv", fetch: github.fetch, now: github.now });
  await assert.rejects(file(formatIssue(report({ what: "secret words here" }))));
  github.failIssue = null;
  await file(formatIssue(report()));
  assert.equal(github.tokens.length, 2, "a 401 asks for a new token next time");
  assert.deepEqual(logged, ["report: GitHub answered 401"]);
  const unreachable = createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv", fetch: async () => { throw new Error("offline ghs_secret"); } });
  await assert.rejects(unreachable.fileIssue(formatIssue(report())));
  assert.equal(logged.at(-1), "report: GitHub could not be reached");
});

const app = (github) => createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv", fetch: github.fetch, now: github.now });

test("report: a create that may have reached GitHub fails as unknown; a refusal or a token failure does not", async (t) => {
  t.mock.method(console, "error", () => {});
  const github = fakeGitHub();
  const { fileIssue } = app(github);
  const issue = formatIssue(report());
  for (const fail of ["offline", "lost", 500, 502]) {
    github.failIssue = fail;
    await assert.rejects(fileIssue(issue), (err) => err.unknown === true, String(fail));
  }
  for (const fail of [403, 404, 422]) {
    github.failIssue = fail;
    await assert.rejects(fileIssue(issue), (err) => !err.unknown, String(fail));
  }
  const noToken = createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv",
    fetch: async () => { throw new TypeError("fetch failed"); } });
  await assert.rejects(noToken.fileIssue(issue), (err) => !err.unknown, "the token exchange files nothing");
  const refusedToken = createGitHubIssues({ appId: "1234", installationId: "42", privateKey: KEY, repo: "idealgroup/shielded_csv",
    fetch: async () => new Response("{}", { status: 500 }) });
  await assert.rejects(refusedToken.fileIssue(issue), (err) => !err.unknown);
});

test("report: findIssue lists the app bot's issues since the time given and matches only the generated Reference row", async (t) => {
  t.mock.method(console, "error", () => {});
  const sent = report();
  const ref = refOf(sent.id);
  const issue = issueOf(sent);
  const bot = { login: "shielded-csv-reports[bot]" };
  const github = fakeGitHub();
  const { findIssue } = app(github);
  const since = Date.parse("2026-12-05T09:50:00Z");
  // Another report quoting this one's whole Context section (heading, table
  // and Reference row) in its What happened and Steps, backtick runs and all.
  const quoted = ["### Context", "", "| | |", "| --- | --- |", referenceRow(ref), "```", "````text"].join("\n");
  const forged = issueOf(report({ what: quoted, steps: `${referenceRow(ref)}\n\`\`\`\`\`` }), { ref: undefined });
  assert.ok(forged.body.split("\n").includes(referenceRow(ref)), "the quoted row is a whole line of its body");
  github.listed.push(
    { number: 3, title: issue.title, body: issueOf(report({ what: sent.what })).body, user: bot },
    { number: 4, title: issue.title, body: issueOf(sent, { ref: `${ref.slice(0, 21)}x` }).body, user: bot },
    { number: 5, title: issue.title, body: issue.body, user: bot, pull_request: {} },
    { number: 6, title: issue.title, body: issue.body, user: { login: "someone" } },
    { number: 7, title: issue.title, body: `quoted: ${referenceRow(ref)}`, user: bot },
    { number: 10, title: forged.title, body: forged.body, user: bot },
    { number: 11, title: forged.title, body: issueOf(report({ what: quoted, steps: fenced(referenceRow(ref)) })).body.replace(/\n/g, "\r\n"), user: bot },
    { number: 12, title: issue.title, body: issueOf(sent).body.replace(`### Context`, "### Steps again"), user: bot },
  );
  assert.equal(await findIssue(ref, since), null, "another reference, a pull request, another author, a quoted row or Context table, a row outside Context: none is it");
  assert.equal(await findIssue(sent.id, since), null, "an id is not a reference");
  assert.equal(github.apps(), 1);
  assert.deepEqual(github.lists[0], { creator: "shielded-csv-reports[bot]", state: "all", since: "2026-12-05T09:50:00.000Z", sort: "created", direction: "desc", per_page: "100", page: "1" });
  assert.ok(!("labels" in github.lists[0]), "labels play no part");
  github.listed.push({ number: 8, title: "[report] edited by a maintainer", body: issue.body.replace(/\n/g, "\r\n"), user: bot, labels: [] });
  assert.equal(await findIssue(ref, since), 8, "the Reference row is enough: title, labels and CRLF aside");
  assert.equal(github.apps(), 1, "the bot's login is asked once");
  // Past one page, the next is asked.
  const paged = fakeGitHub({ listed: [...Array.from({ length: 100 }, (_, i) => ({ number: 100 + i, title: "x", body: "y", user: bot })), { number: 9, title: issue.title, body: issue.body, user: bot }] });
  assert.equal(await app(paged).findIssue(ref, since), 9);
  assert.deepEqual(paged.lists.map((q) => q.page), ["1", "2"]);
  const endless = fakeGitHub({ listed: Array.from({ length: 1001 }, (_, i) => ({ number: i, title: "x", body: "y", user: bot })) });
  await assert.rejects(app(endless).findIssue(ref, since), /too many/, "past 1,000 it cannot say none");
  for (const fail of [500, 403, "offline"]) {
    github.failList = fail;
    await assert.rejects(findIssue(ref, since), String(fail));
  }
  // Without the bot's login nothing is listed, and it throws.
  for (const fail of [500, "offline", "noslug"]) {
    const noApp = fakeGitHub({ failApp: fail, listed: [{ number: 1, title: issue.title, body: issue.body, user: bot }] });
    await assert.rejects(app(noApp).findIssue(ref, since), String(fail));
    assert.deepEqual(noApp.lists, [], String(fail));
  }
});

const lost = () => Object.assign(new Error("lost"), { unknown: true });

test("report: a filing of unknown outcome answers unknown, keeps its place and is never filed again without findIssue", async () => {
  let fail = true;
  const filed = [];
  const app = setup({ hourly: 2, fileIssue: async (issue) => { filed.push(issue); if (fail) throw lost(); return 8; } });
  const sent = report({ contact: "me@example.org" });
  const first = await app.call("submit", { ...app.solved(), report: sent });
  assert.equal(first.status, 503);
  assert.deepEqual(first.body, { error: "unknown" });
  fail = false;
  for (const body of [{ report: sent }, { ...app.solved(), report: sent }]) {
    const again = await app.call("submit", body);
    assert.equal(again.status, 503);
    assert.deepEqual(again.body, { error: "unknown" }, "unknown stays unknown");
  }
  assert.equal(filed.length, 1, "never filed a second time");
  assert.deepEqual(app.contacts, []);
  assert.deepEqual((await app.call("submit", { report: { ...sent, what: "Changed" } })).body, { error: "invalid" });
  assert.equal((await app.submit()).status, 200, "one place of the hour's two is held");
  assert.equal((await app.submit()).status, 429);
  app.later(24 * 3_600_000);
  assert.equal((await app.call("submit", { report: sent })).status, 400, "forgotten after a day, as a filed id is: a new submission");
});

test("report: a retry of an unknown filing finds the issue GitHub has, and answers it with the contact saved", async () => {
  const found = [];
  let created = 0;
  const app = setup({
    fileIssue: async () => { created++; throw lost(); },
    findIssue: async (ref, since) => { found.push({ ref, since }); return 31; },
  });
  const sent = report({ contact: "me@example.org" });
  assert.deepEqual((await app.call("submit", { ...app.solved(), report: sent })).body, { error: "unknown" });
  app.later(60_000);
  // Without a challenge: the server's replay comes before any proof.
  assert.deepEqual((await app.call("submit", { report: sent })).body, { issue: 31, contact: "saved" });
  assert.deepEqual(found, [{ ref: refOf(sent.id), since: Date.parse("2026-12-05T10:00:00Z") - 10 * 60_000 }], "by its reference, from a little before the attempt");
  assert.deepEqual(app.contacts.map((c) => [c.issue, c.contact]), [[31, "me@example.org"]]);
  assert.deepEqual((await app.call("submit", { report: sent })).body, { issue: 31, contact: "saved" }, "then remembered as filed");
  assert.equal(found.length, 1);
  assert.equal(created, 1);
});

test("report: an unknown filing GitHub does not list stays unknown and is never filed again, across UTC midnight too", async () => {
  let created = 0;
  let looked = 0;
  const app = setup({
    dailyTotal: 1,
    fileIssue: async () => { if (++created === 1) throw lost(); return 70; },
    findIssue: async () => { looked++; return null; },
  });
  const sent = report();
  assert.deepEqual((await app.call("submit", { ...app.solved(), report: sent })).body, { error: "unknown" });
  for (const body of [{ report: sent }, { ...app.solved(), report: sent }]) {
    assert.deepEqual((await app.call("submit", body)).body, { error: "unknown" });
  }
  assert.deepEqual((await app.submit({}, { address: "192.0.2.9" })).body, { error: "unavailable" }, "it holds the day's one place");
  app.later(14 * 3_600_000 + 1); // past 00:00 UTC, within the day the id is kept
  for (const body of [{ report: sent }, { ...app.solved(), report: sent }]) {
    const res = await app.call("submit", body);
    assert.equal(res.status, 503);
    assert.deepEqual(res.body, { error: "unknown" }, "a new UTC day files nothing for it");
  }
  assert.equal(created, 1, "the one filing only");
  assert.equal(looked, 4);
  assert.equal((await app.submit({}, { address: "192.0.2.9" })).status, 200, "the new day's place goes to a fresh submission");
  assert.equal(created, 2);
});

test("report: when GitHub cannot be asked, an unknown filing stays unknown, then reconciles", async () => {
  let down = true;
  let created = 0;
  const app = setup({
    fileIssue: async () => { created++; throw lost(); },
    findIssue: async () => { if (down) throw new Error("down"); return 12; },
  });
  const sent = report();
  assert.equal((await app.call("submit", { ...app.solved(), report: sent })).status, 503);
  assert.deepEqual((await app.call("submit", { report: sent })).body, { error: "unknown" });
  assert.deepEqual((await app.call("submit", { ...app.solved(), report: sent })).body, { error: "unknown" });
  assert.equal(created, 1, "not filed while GitHub cannot say");
  down = false;
  assert.deepEqual((await app.call("submit", { report: sent })).body, { issue: 12, contact: "none" });
  assert.equal(created, 1);
});

test("report: concurrent sends of an unknown filing share one lookup and its outcome", async () => {
  for (const outcome of [41, null]) {
    let release;
    const held = new Promise((resolve) => { release = resolve; });
    let looked = 0;
    let created = 0;
    const app = setup({
      fileIssue: async () => { created++; throw lost(); },
      findIssue: async () => { looked++; await held; return outcome; },
    });
    const sent = report({ contact: "me@example.org" });
    await app.call("submit", { ...app.solved(), report: sent });
    const a = app.call("submit", { report: sent });
    const b = app.call("submit", { ...app.solved(), report: sent });
    // Both past the reference's derivation (an asynchronous digest) and
    // into the one lookup before it answers.
    await new Promise((resolve) => setTimeout(resolve, 20));
    release();
    const [ra, rb] = await Promise.all([a, b]);
    const expected = outcome ? { issue: 41, contact: "saved" } : { error: "unknown" };
    assert.deepEqual([ra.body, rb.body], [expected, expected], String(outcome));
    assert.equal(looked, 1);
    assert.equal(created, 1);
    assert.equal(app.contacts.length, outcome ? 1 : 0, "the contact saved once, when found");
  }
});

test("report: two sends of one draft at the quota's edge both get its issue", async () => {
  for (const limits of [{ hourly: 1 }, { dailyTotal: 1 }]) {
    let release;
    const held = new Promise((resolve) => { release = resolve; });
    const filed = [];
    let verifying = 0;
    let both;
    const bothVerifying = new Promise((resolve) => { both = resolve; });
    const app = setup({
      ...limits,
      // Both sends pass the first quota check before either verifies.
      verify: async (payload) => { if (++verifying === 2) both(); await bothVerifying; return payload.solution?.ok === true; },
      fileIssue: async (issue) => { filed.push(issue); await held; return 61; },
    });
    const sent = report();
    const a = app.call("submit", { ...app.solved(), report: sent });
    const b = app.call("submit", { ...app.solved(), report: sent });
    await bothVerifying;
    await new Promise((resolve) => setTimeout(resolve, 20));
    release();
    const [ra, rb] = await Promise.all([a, b]);
    assert.equal(verifying, 2, "both were past the first check");
    assert.deepEqual([ra.status, rb.status, ra.body, rb.body], [200, 200, { issue: 61, contact: "none" }, { issue: 61, contact: "none" }], JSON.stringify(limits));
    assert.equal(filed.length, 1);
  }
});

test("report: on only with app id, installation id and a key that parses", (t) => {
  t.mock.method(console, "error", () => {});
  const env = { REPORT_GITHUB_APP_ID: "1234", REPORT_GITHUB_INSTALLATION_ID: "42", REPORT_GITHUB_PRIVATE_KEY_B64: KEY_B64 };
  const github = gitHubFromEnv(env);
  assert.equal(typeof github.fileIssue, "function");
  assert.equal(typeof github.findIssue, "function");
  for (const missing of Object.keys(env)) assert.equal(gitHubFromEnv({ ...env, [missing]: "" }), null, missing);
  assert.equal(gitHubFromEnv({ ...env, REPORT_GITHUB_PRIVATE_KEY_B64: Buffer.from("not a key").toString("base64") }), null);
  assert.equal(gitHubFromEnv({ ...env, REPORT_GITHUB_INSTALLATION_ID: "42/../x" }), null);
  assert.equal(gitHubFromEnv({ ...env, REPORT_GITHUB_REPO: "a b" }), null);
});

test("report: the contacts file is 0600, appended in order, and drops lines older than 90 days on open", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "report-contacts-"));
  try {
    const file = path.join(dir, "contacts.jsonl");
    const now = Date.parse("2026-12-05T10:00:00Z");
    const line = (days, issue) => JSON.stringify({ issue, time: new Date(now - days * 86_400_000).toISOString(), contact: `c${issue}` });
    await writeFile(file, [line(91, 1), line(89, 2), "not json", ""].join("\n"), { mode: 0o644 });
    const save = createContactStore(file, { now: () => now });
    assert.equal((await readFile(file, "utf8")), `${line(89, 2)}\nnot json\n`);
    assert.equal((await stat(file)).mode & 0o777, 0o600);
    await Promise.all([save({ issue: 3, time: "t3", contact: "a" }), save({ issue: 4, time: "t4", contact: "b" })]);
    const lines = (await readFile(file, "utf8")).trim().split("\n");
    assert.deepEqual(lines.slice(2).map((l) => JSON.parse(l).issue), [3, 4]);
    const fresh = path.join(dir, "new.jsonl");
    await createContactStore(fresh)({ issue: 5, time: "t", contact: "x" });
    assert.equal((await stat(fresh)).mode & 0o777, 0o600);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

// The real server, its real challenges and verifier, over a stand-in for
// GitHub on loopback (REPORT_GITHUB_API): nothing reaches the real one.
async function server(t, env = {}) {
  const issues = [];
  const github = http.createServer(async (req, res) => {
    let body = ""; for await (const chunk of req) body += chunk;
    if (req.url === "/app/installations/42/access_tokens") {
      res.writeHead(201); return res.end(JSON.stringify({ token: "ghs_test", expires_at: new Date(Date.now() + 3_600_000).toISOString() }));
    }
    assert.equal(req.headers.authorization, "Bearer ghs_test");
    issues.push({ url: req.url, ...JSON.parse(body) });
    res.writeHead(201); res.end(JSON.stringify({ number: 40 + issues.length }));
  });
  github.listen(0, "127.0.0.1"); await once(github, "listening");
  const dir = await mkdtemp(path.join(os.tmpdir(), "report-server-"));
  // The served network.json, which names the server's network.
  fs.mkdirSync(path.join(dir, "dist"));
  fs.writeFileSync(path.join(dir, "dist/network.json"), JSON.stringify({ network: env.SERVED_NETWORK ?? "staging" }));
  const child = spawn(process.execPath, [path.join(WEB, "server.js")], {
    cwd: dir,
    env: {
      PATH: process.env.PATH, HOST: "127.0.0.1", PORT: "0", CAPTCHA_HMAC_KEY: "report-test-key", CAPTCHA_MEMORY: "8", CAPTCHA_COUNTER: "1",
      TRUST_PROXY: "loopback", REPORT_GITHUB_API: `http://127.0.0.1:${github.address().port}`,
      REPORT_GITHUB_APP_ID: "1234", REPORT_GITHUB_INSTALLATION_ID: "42", REPORT_GITHUB_PRIVATE_KEY_B64: KEY_B64,
      REPORT_CONTACTS_FILE: path.join(dir, "contacts.jsonl"), ...env,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.on("data", (chunk) => { output += chunk; });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) { const exited = once(child, "exit"); child.kill(); await exited; }
    github.closeAllConnections();
    await new Promise((resolve) => github.close(resolve));
    await rm(dir, { recursive: true, force: true });
  });
  const url = await new Promise((resolve, reject) => {
    const look = () => { const match = output.match(/localhost:(\d+)/); if (match) resolve(`http://127.0.0.1:${match[1]}`); };
    child.stdout.on("data", look);
    child.once("exit", (code) => reject(new Error(`server exited ${code}: ${output}`)));
  });
  const solved = async (from) => {
    const res = await fetch(`${url}/report/challenge`, { method: "POST", headers: from ? { "X-Forwarded-For": from } : {} });
    assert.equal(res.status, 200);
    const { challenge } = await res.json();
    return { challenge, solution: await solveChallenge({ challenge, deriveKey }) };
  };
  const post = async (body, from) => {
    const res = await fetch(`${url}/report`, { method: "POST", headers: { "Content-Type": "application/json", ...(from ? { "X-Forwarded-For": from } : {}) }, body: JSON.stringify(body) });
    return { status: res.status, retryAfter: res.headers.get("retry-after"), body: await res.json() };
  };
  return { url, dir, issues, solved, post, output: () => output };
}

test("report server: files through the GitHub App, keeps the contact, logs nothing of the report", async (t) => {
  const app = await server(t);
  assert.deepEqual(await (await fetch(`${app.url}/report`)).json(), { enabled: true, contact: true });
  const fields = report({ what: "@maintainer see #1 ![x](http://tracker.test/p.png) ``` | pipe", contact: "reply@example.org", context: { ...context, network: "main" } });
  const answer = await app.post({ ...await app.solved("203.0.113.77"), report: fields }, "203.0.113.77");
  assert.deepEqual(answer, { status: 200, retryAfter: null, body: { issue: 41, contact: "saved" } });
  // The client's "main" gives way to the network the server serves.
  assert.deepEqual(app.issues[0], { url: "/repos/idealgroup/shielded_csv/issues", ...issueOf(fields, { context }) });
  assert.equal(referenceOf(app.issues[0].body), refOf(fields.id), "the server derives the reference the client does");
  assert.ok(!JSON.stringify(app.issues).includes(fields.id), "the id is never published");
  assert.deepEqual(app.issues[0].labels, ["user-report", "network:staging"]);
  assert.ok(!JSON.stringify(app.issues).includes("reply@example.org"));
  const line = JSON.parse(await readFile(path.join(app.dir, "contacts.jsonl"), "utf8"));
  assert.equal(line.issue, 41);
  assert.equal(line.contact, "reply@example.org");
  assert.equal((await stat(path.join(app.dir, "contacts.jsonl"))).mode & 0o777, 0o600);
  for (const text of ["@maintainer", "reply@example.org", "203.0.113.77", "ghs_test", "pending"]) {
    assert.ok(!app.output().includes(text), `the server's output carries no ${text}`);
  }
});

test("report server: a creation challenge's solution, or one already spent, is refused", async (t) => {
  const app = await server(t);
  const creation = await createChallenge({ algorithm: "ARGON2ID", cost: 1, memoryCost: 8, counter: 0, deriveKey,
    expiresAt: new Date(Date.now() + 600_000), hmacSignatureSecret: "report-test-key" });
  const forged = { challenge: creation, solution: await solveChallenge({ challenge: creation, deriveKey }) };
  assert.deepEqual((await app.post({ ...forged, report: report() })).body, { error: "challenge" });
  const proof = await app.solved();
  assert.equal((await app.post({ ...proof, report: report() })).status, 200);
  assert.deepEqual((await app.post({ ...proof, report: report() })).body, { error: "challenge" });
  assert.equal(app.issues.length, 1);
});

test("report server: the addresses of one IPv6 /64 share a quota", async (t) => {
  const app = await server(t, { REPORT_HOURLY: "2" });
  for (const from of ["2001:db8:1:2::1", "2001:db8:1:2:ffff::9"]) {
    assert.equal((await app.post({ ...await app.solved(from), report: report() }, from)).status, 200);
  }
  const limited = await app.post({ ...await app.solved("2001:db8:1:2:abcd::5"), report: report() }, "2001:db8:1:2:abcd::5");
  assert.equal(limited.status, 429);
  assert.equal(limited.retryAfter, "3600");
  assert.equal((await app.post({ ...await app.solved("2001:db8:1:3::1"), report: report() }, "2001:db8:1:3::1")).status, 200, "another /64");
});

test("report server: limits that are not whole numbers of at least one fall back, with one line naming each", async (t) => {
  const app = await server(t, { REPORT_HOURLY: "0", REPORT_DAILY: "ten", REPORT_DAILY_TOTAL: "-1" });
  assert.deepEqual(await (await fetch(`${app.url}/report`)).json(), { enabled: true, contact: true });
  const lines = app.output().split("\n").filter((line) => line.startsWith("report: REPORT_"));
  assert.deepEqual(lines, [
    "report: REPORT_HOURLY must be a whole number of at least 1; using 5",
    "report: REPORT_DAILY must be a whole number of at least 1; using 20",
    "report: REPORT_DAILY_TOTAL must be a whole number of at least 0; using 100",
  ]);
  for (let i = 0; i < 5; i++) assert.equal((await app.post({ ...await app.solved(), report: report() })).status, 200);
  assert.equal((await app.post({ ...await app.solved(), report: report() })).status, 429, "the default five an hour");
});

test("report server: a daily total of 0 takes no reports", async (t) => {
  const app = await server(t, { REPORT_DAILY_TOTAL: "0" });
  assert.deepEqual((await app.post({ ...await app.solved(), report: report() })).body, { error: "unavailable" });
  assert.ok(!app.output().includes("REPORT_DAILY_TOTAL"), "0 is allowed");
});

test("report server: a served network.json naming no network gives issues no network label", async (t) => {
  const app = await server(t, { SERVED_NETWORK: "local" });
  assert.equal((await app.post({ ...await app.solved(), report: report({ context: { ...context, network: "main" } }) })).status, 200);
  assert.deepEqual(app.issues[0].labels, ["user-report"]);
  assert.doesNotMatch(app.issues[0].body, /\| Network \|/);
});

test("report server: without the GitHub App, reports are off and the field hidden", async (t) => {
  const app = await server(t, { REPORT_GITHUB_APP_ID: "", REPORT_CONTACTS_FILE: "" });
  assert.deepEqual(await (await fetch(`${app.url}/report`)).json(), { enabled: false, contact: false });
  assert.equal((await fetch(`${app.url}/report/challenge`, { method: "POST" })).status, 503);
  assert.deepEqual((await app.post({ report: report() })).body, { error: "unavailable" });
});

// The report page and its formatter attach nothing of the wallet: neither
// imports the wallet SDK, the wallet adapter or driver, or any storage.
test("report: the report modules import nothing of the wallet or its storage", async () => {
  const result = await build({
    entryPoints: [path.join(WEB, "client/src/report.jsx")],
    bundle: true, write: false, metafile: true, jsx: "automatic", format: "esm", outdir: "dist",
    define: { CAPTCHA_WORKER_URL: '"/worker.js"' }, logOverride: { "module-level-directive": "silent" },
  });
  const inputs = Object.keys(result.metafile.inputs).filter((input) => !input.includes("node_modules"));
  const forbidden = /client-wallet|wallet-driver|shielded_csv_wallet|pkg\/|wallet-metadata|wallet-view|contact-book|storage|given-gifts|request-history|faucet-history|tips\.js|withdraw|lightning/;
  assert.deepEqual(inputs.filter((input) => forbidden.test(input)), []);
  assert.ok(inputs.some((input) => input.endsWith("report-format.js")));
  for (const file of ["client/src/report-format.js", "client/src/report.jsx"]) {
    const imports = [...fs.readFileSync(path.join(WEB, file), "utf8").matchAll(/^import .* from "([^"]+)";$/gm)].map((m) => m[1]);
    assert.ok(imports.every((name) => !forbidden.test(name)), `${file}: ${imports}`);
  }
  assert.deepEqual([...fs.readFileSync(path.join(WEB, "client/src/report-format.js"), "utf8").matchAll(/^import /gm)], [], "the formatter is pure");
});

test("report: the staging test guide sends testers to the form", async () => {
  const guide = fs.readFileSync(path.join(WEB, "client/test.html"), "utf8");
  const footer = guide.split("<footer>")[1].split("</footer>")[0];
  assert.match(footer, /<a href="\/#report">report an issue now<\/a>/);
  assert.match(footer, /Settings → Report an issue/);
  assert.match(footer, /No GitHub account needed/);
  assert.match(footer, /recovery words, wallet file and private links/);
  assert.match(footer, /github\.com\/idealgroup\/shielded_csv\/issues\/new/);
});
