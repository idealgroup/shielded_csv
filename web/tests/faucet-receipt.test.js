import assert from "node:assert/strict";
import test from "node:test";
import { createFaucetActions, faucetReceipt } from "../client/src/get-coins.js";

const welcomeCoin = "ab".repeat(32);
const claimCoin = "cd".repeat(32);

test("receipt metadata preserves exact payment targets independently of status", () => {
  assert.deepEqual(faucetReceipt({ payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin, welcomeCoin.toUpperCase()] }), {
    payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin],
  });
  assert.deepEqual(faucetReceipt({ payment_status: "new", payment_coins: [] }), { payment_status: "new", payment_coins: [] });
});

test("legacy and malformed coin lists remain unknown rather than empty", () => {
  for (const payment_coins of [undefined, null, "[]", [welcomeCoin, "short"], [1], ["g".repeat(64)], Array(10_001).fill(welcomeCoin)]) {
    assert.deepEqual(faucetReceipt({ payment_status: "pending", payment_coins }), { payment_status: "pending" });
  }
  for (const value of [undefined, null, [], { payment_status: "credited" }]) assert.deepEqual(faucetReceipt(value), {});
  assert.deepEqual(faucetReceipt("pending"), { payment_status: "pending" });
});

test("shared faucet actions pass normalized status and exact receipt to callers", async () => {
  for (const response of ["new", undefined, { payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin] },
    { payment_status: "pending", payment_coins: ["invalid"] }]) {
    const heard = [];
    const actions = createFaucetActions({
      request: async () => "saved-request", submit: async () => response,
      onBusy() {}, onResult() {}, onStatus: (...args) => heard.push(args),
    });
    await actions.welcome();
    const receipt = faucetReceipt(response);
    assert.deepEqual(heard, [[receipt.payment_status, receipt]]);
  }
});

globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ captcha: "/create", faucet: "/faucet" }) }) };
globalThis.location = { href: "https://wallet.test/" };
const { welcome, retryWelcome } = await import("../client/src/captcha.js");

test("captcha clients keep legacy status results and opt into sanitized receipt details", async () => {
  globalThis.fetch = async () => ({ ok: true, json: async () => ({
    welcome: true, payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin], extra: "not forwarded",
  }) });
  for (const submit of [welcome, retryWelcome]) {
    assert.equal(await submit("saved-request"), "redelivering");
    assert.deepEqual(await submit("saved-request", { details: true }), {
      payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin],
    });
  }
});

test("captcha receipt details distinguish omitted, empty, and malformed targets", async () => {
  for (const [payment_coins, expected] of [[undefined, {}], [[], { payment_coins: [] }], [["invalid"], {}]]) {
    globalThis.fetch = async () => ({ ok: true, json: async () => ({ welcome: true, payment_coins }) });
    assert.equal(await retryWelcome("saved-request"), undefined);
    assert.deepEqual(await retryWelcome("saved-request", { details: true }), expected);
  }
});
