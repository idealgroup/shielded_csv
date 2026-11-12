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
  await assert.rejects(welcome("request"), /could not queue/);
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
