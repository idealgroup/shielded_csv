import assert from "node:assert/strict";
import fs from "node:fs/promises";
import http from "node:http";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// The compiled binding's transport, against local servers and the runtime's
// own fetch: a names call is never forwarded by a redirect; other uploads
// follow redirects as fetch does by default.
// Node's fetch cannot replay a typed-array body on a 307 or 308 (it fails on
// a detached buffer, so it never forwards one), which browsers do; the test's
// fetch re-buffers each body as a Blob, keeping every other option of the
// request, so a redirect the transport allowed would reach the other origin.
const nativeFetch = globalThis.fetch;
const sent = [];
globalThis.fetch = async (request) => {
  if (!request.body) return nativeFetch(request);
  sent.push({ method: request.method, redirect: request.redirect, mode: request.mode, credentials: request.credentials, type: request.headers.get("content-type") });
  return nativeFetch(new Request(request, { body: await request.clone().blob() }));
};

const saved = new Map();

function serve(answer) {
  const seen = [];
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => { body += chunk; });
    req.on("end", () => {
      seen.push({ method: req.method, path: req.url, length: body.length });
      answer(req, res);
    });
  });
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => {
    resolve({ origin: `http://127.0.0.1:${server.address().port}`, seen, server });
  }));
}

test("WASM fails a names call answered by a 307 or 308 and sends its body nowhere else", async (t) => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  // Browser deadline timers need not keep this Node test process alive.
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  for (const status of [307, 308]) {
    const other = await serve((req, res) => res.writeHead(200).end("{}"));
    const names = await serve((req, res) => res.writeHead(status, { location: `${other.origin}${req.url}` }).end());
    t.after(() => {
      for (const { server } of [other, names]) { server.closeAllConnections(); server.close(); }
    });
    saved.clear();
    const network = { publisher: "http://publisher.invalid", courier: "http://courier.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100, names: names.origin };
    const made = await ShieldedCsvWallet.create(network);
    made.wallet.set_clock(() => Math.floor(Date.now() / 1000));
    await assert.rejects(made.wallet.register_name("code", "42", false), /names service request failed/, `${status} was followed`);
    assert.equal(names.seen.length, 1, `${status}: the names service saw the call`);
    assert.equal(names.seen[0].method, "POST");
    assert.ok(names.seen[0].length > 0, "the call carried a body");
    assert.deepEqual(other.seen, [], `${status}: the other origin was sent a request`);
    assert.deepEqual(sent.splice(0), [{ method: "POST", redirect: "error", mode: "cors", credentials: "same-origin", type: "application/json" }]);
    made.wallet.free();
  }
  // Without a redirect the answer is read as before: its status and body,
  // capped at the names client's limit.
  const big = "x".repeat(4 * 1024 * 1024 + 1);
  const direct = await serve((req, res) => (req.url.endsWith("/account")
    ? res.writeHead(200).end(big)
    : res.writeHead(409, { "content-type": "application/json" }).end(JSON.stringify({ error: "bound" }))));
  t.after(() => { direct.server.closeAllConnections(); direct.server.close(); });
  saved.clear();
  const network = { publisher: "http://publisher.invalid", courier: "http://courier.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100, names: direct.origin };
  const made = await ShieldedCsvWallet.create(network);
  made.wallet.set_clock(() => Math.floor(Date.now() / 1000));
  await assert.rejects(made.wallet.register_name("code", "42", false), (e) => e.namesCode === "bound" && /refused \(409\)/.test(e.message));
  await assert.rejects(made.wallet.name_account("someone", "42"), /response body too large/);
  // An account id that is not one is refused before anything is asked.
  await assert.rejects(made.wallet.name_account("someone", "x42"), (e) => e.namesCode === "account");
  assert.deepEqual(direct.seen.map((r) => [r.method, r.path]), [["POST", "/register"], ["POST", "/account"]]);
  made.wallet.free();
});

// Other uploads keep fetch's default redirects: a backup courier that moves
// the upload within its origin with a 307 still stores the backup.
test("WASM follows a courier's same-origin 307 on a backup upload", async (t) => {
  const courier = await serve((req, res) => {
    if (req.method === "GET") return res.writeHead(404).end();
    if (req.url.startsWith("/backup/")) return res.writeHead(307, { location: req.url.replace("/backup/", "/stored/") }).end();
    res.writeHead(200).end();
  });
  t.after(() => { courier.server.closeAllConnections(); courier.server.close(); });
  sent.splice(0);
  saved.clear();
  const network = { publisher: "http://publisher.invalid", courier: "http://courier.invalid", backup: courier.origin, chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const made = await ShieldedCsvWallet.create(network);
  await made.wallet.back_up();
  const puts = courier.seen.filter((r) => r.method === "PUT");
  assert.deepEqual(puts.map((r) => r.path.split("/")[1]), ["backup", "stored"]);
  assert.ok(puts[1].length > 0 && puts[1].length === puts[0].length, "the backup reached the moved path");
  assert.deepEqual(sent.splice(0).map((r) => [r.method, r.redirect]), [["PUT", "follow"]]);
  made.wallet.free();
});
