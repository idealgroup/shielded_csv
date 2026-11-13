import assert from "node:assert/strict";
import test from "node:test";

globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ captcha: "/create", faucet: "/faucet" }) }) };
globalThis.location = { href: "https://wallet.test/" };
const { welcome, askCreate, retryWelcome } = await import("../client/src/captcha.js");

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
