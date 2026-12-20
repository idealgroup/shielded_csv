import assert from "node:assert/strict";
import test from "node:test";

globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ captcha: "/create", faucet: "/faucet" }) }) };
globalThis.location = { href: "https://wallet.test/" };
const { welcome, askCreate, retryWelcome, solve } = await import("../client/src/captcha.js");

test("a failed offline welcome can be retried for the same wallet request", async () => {
  const requests = [];
  globalThis.fetch = async (_url, options) => {
    requests.push(JSON.parse(options.body).request);
    if (requests.length === 1) throw new TypeError("offline");
    return { ok: true, json: async () => ({ welcome: true }) };
  };
  await assert.rejects(welcome("same-wallet-request"), /Could not reach/);
  await welcome("same-wallet-request");
  assert.deepEqual(requests, ["same-wallet-request", "same-wallet-request"]);
});

test("a refused welcome is not reported as queued", async () => {
  globalThis.fetch = async () => ({ ok: true, json: async () => ({ welcome: false }) });
  await assert.rejects(welcome("request"), /did not accept/);
  // Non-faucet creation still accepts an allowed response without a welcome.
  assert.equal(await askCreate(), null);
});

test("a challenge is solved before confirming the queued welcome", async () => {
  let calls = 0;
  const challenge = { parameters: { nonce: "test" } };
  globalThis.CAPTCHA_WORKER_URL = "worker";
  let terminated = false;
  globalThis.Worker = class {
    postMessage() { this.onmessage({ data: { counter: 1 } }); }
    terminate() { terminated = true; }
  };
  globalThis.fetch = async (url, options) => {
    assert.equal(url, "https://wallet.test/welcome-retry");
    const body = JSON.parse(options.body);
    assert.equal(body.request, "request");
    if (++calls === 1) return { ok: true, json: async () => ({ challenge }) };
    assert.deepEqual(body.challenge, challenge);
    assert.deepEqual(body.solution, { counter: 1 });
    return { ok: true, json: async () => ({ welcome: true }) };
  };
  await retryWelcome("request");
  assert.equal(calls, 2);
  assert.equal(terminated, true);
});

test("one failed worker fails the solve, and so does the challenge expiring", async () => {
  globalThis.CAPTCHA_WORKER_URL = "worker";
  let workers = 0, terminated = 0;
  // The first worker runs out of memory; the rest search on without an
  // answer, which may have been the first one's to find.
  globalThis.Worker = class {
    constructor() { this.index = workers++; }
    postMessage() { if (this.index === 0) setTimeout(() => this.onerror(new Event("error")), 10); }
    terminate() { terminated++; }
  };
  const challenge = { parameters: { nonce: "test", expiresAt: Date.now() / 1000 + 600 } };
  await assert.rejects(solve(challenge), /Could not verify/);
  assert.equal(terminated, workers, "every worker is stopped");
  // None fails, but the challenge runs out.
  workers = 0; terminated = 0;
  globalThis.Worker = class { postMessage() {} terminate() { terminated++; } };
  const started = Date.now();
  await assert.rejects(solve({ parameters: { nonce: "test", expiresAt: Date.now() / 1000 + 0.05 } }), /Could not verify/);
  assert.ok(Date.now() - started < 1000);
  assert.ok(terminated > 0);
  // One already expired starts no worker.
  workers = 0;
  globalThis.Worker = class { constructor() { workers++; } postMessage() {} terminate() {} };
  await assert.rejects(solve({ parameters: { nonce: "test", expiresAt: Date.now() / 1000 - 1 } }), /Could not verify/);
  assert.equal(workers, 0);
});

test("a worker that fails to start fails the solve and stops the ones started", async () => {
  globalThis.CAPTCHA_WORKER_URL = "worker";
  // At least two workers, so a second one is constructed.
  const concurrency = Object.getOwnPropertyDescriptor(globalThis.navigator, "hardwareConcurrency");
  Object.defineProperty(globalThis.navigator, "hardwareConcurrency", { value: 4, configurable: true });
  let workers = 0, terminated = 0;
  globalThis.Worker = class {
    constructor() { if (++workers === 2) throw new Error("no memory for a worker"); }
    postMessage() {}
    terminate() { terminated++; }
  };
  try {
    let solving;
    assert.doesNotThrow(() => { solving = solve({ parameters: { nonce: "test", expiresAt: Date.now() / 1000 + 600 } }); });
    await assert.rejects(solving, /Could not verify/);
    assert.equal(workers, 2);
    assert.equal(terminated, 1, "the worker started before the failure is stopped");
  } finally {
    if (concurrency) Object.defineProperty(globalThis.navigator, "hardwareConcurrency", concurrency);
    else delete globalThis.navigator.hardwareConcurrency;
  }
});

test("a welcome whose address is no longer held once its challenge is solved posts no solution", async () => {
  const challenge = { parameters: { nonce: "test" } };
  globalThis.CAPTCHA_WORKER_URL = "worker";
  globalThis.Worker = class {
    postMessage() { this.onmessage({ data: { counter: 1 } }); }
    terminate() {}
  };
  for (const ask of [welcome, retryWelcome]) {
    let calls = 0;
    globalThis.fetch = async () => (++calls === 1 ? { ok: true, json: async () => ({ challenge }) } : { ok: true, json: async () => ({ welcome: true }) });
    // The wallet changed while the worker solved the challenge.
    const gone = () => { throw new Error("The saved wallet no longer holds this request's receiving address"); };
    await assert.rejects(ask("request", { recheck: gone }), /no longer holds/);
    assert.equal(calls, 1, "the POST that authorizes the payment is not made");
    // Still held, the solution is posted.
    calls = 0;
    let rechecked = 0;
    await ask("request", { recheck: async () => { rechecked++; } });
    assert.equal(calls, 2);
    assert.equal(rechecked, 1);
  }
});

test("welcome retries use their own endpoint", async () => {
  globalThis.fetch = async (url, options) => {
    assert.equal(url, "https://wallet.test/welcome-retry");
    assert.equal(JSON.parse(options.body).request, "saved-address");
    return { ok: true, json: async () => ({ welcome: true }) };
  };
  await retryWelcome("saved-address");
});

test("Get coins on an unconfigured network fails without making a request", async () => {
  const originalDocument = globalThis.document;
  let calls = 0;
  globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ faucet: "/faucet" }) }) };
  globalThis.fetch = async () => { calls++; throw new Error("unexpected request"); };
  try {
    const { retryWelcome: unconfigured } = await import("../client/src/captcha.js?unconfigured");
    await assert.rejects(unconfigured("saved-address"), /not configured on this network/);
    assert.equal(calls, 0);
  } finally {
    globalThis.document = originalDocument;
  }
});


test("welcome refusal messages describe required state changes without promising a minute", async () => {
  for (const [reason, phrase, permanent] of [
    ["empty", /refilled/, false], ["full", /slot to become available/, false],
    ["request", /network and courier/, true], ["disabled", /not configured/, true],
    ["unavailable", /after it reconnects/, false],
    ["limit", /Too many new wallets from this network\. Try again later\./, false],
  ]) {
    globalThis.fetch = async () => ({ ok: false, json: async () => ({ welcome: false, error: reason }) });
    await assert.rejects(retryWelcome("saved-address"), error => {
      assert.match(error.message, phrase);
      assert.doesNotMatch(error.message, /minute/);
      assert.equal(error.reason, reason);
      assert.equal(error.permanent, permanent);
      return true;
    });
  }
});

test("a client at its caps is told so on a new wallet's welcome, asked once", async () => {
  let calls = 0;
  globalThis.fetch = async () => { calls++; return { ok: true, status: 200, json: async () => ({ welcome: false, error: "limit" }) }; };
  await assert.rejects(welcome("new-wallet"), error => error.reason === "limit" && /Try again later/.test(error.message) && !error.permanent);
  assert.equal(calls, 1);
});

test("an unrecognized error cannot be exposed as a faucet refusal", async () => {
  globalThis.fetch = async () => ({ ok: false, json: async () => ({ error: "arbitrary server text" }) });
  await assert.rejects(retryWelcome("saved-address"), /Could not reach the server/);
});


test("a malformed server response is reported without exposing an internal exception", async () => {
  globalThis.fetch = async () => ({ ok: true, json: async () => null });
  await assert.rejects(retryWelcome("saved-address"), /Could not reach the server/);
});

test("retryWelcome preserves explicit payment statuses", async () => {
  for (const payment_status of ["new", "pending", "redelivering"]) {
    globalThis.fetch = async () => ({ ok: true, json: async () => ({ welcome: true, payment_status }) });
    assert.equal(await retryWelcome("saved-address"), payment_status);
  }
});
