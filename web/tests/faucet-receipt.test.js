import assert from "node:assert/strict";
import test from "node:test";

const welcomeCoin = "ab".repeat(32);
const claimCoin = "cd".repeat(32);

globalThis.document = { getElementById: () => ({ textContent: JSON.stringify({ captcha: "/create", faucet: "/faucet" }) }) };
globalThis.location = { href: "https://wallet.test/" };
const { welcome, retryWelcome } = await import("../client/src/captcha.js");

test("captcha clients preserve legacy status results and sanitize optional exact targets", async ({ mock }) => {
  let answer;
  mock.method(globalThis, "fetch", async () => ({ ok: true, json: async () => ({ welcome: true, ...answer }) }));
  const cases = [
    [{ payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin, welcomeCoin.toUpperCase()], extra: "not forwarded" },
      { payment_status: "redelivering", payment_coins: [welcomeCoin, claimCoin] }],
    [{ payment_status: "new", payment_coins: [] }, { payment_status: "new", payment_coins: [] }],
    [{ payment_status: "unknown", payment_coins: [welcomeCoin] }, { payment_coins: [welcomeCoin] }],
    [{}, {}],
  ];
  for (const payment_coins of [undefined, null, "[]", [welcomeCoin, "short"], [1], ["g".repeat(64)], Array(10_001).fill(welcomeCoin)]) {
    cases.push([{ payment_status: "pending", payment_coins }, { payment_status: "pending" }]);
  }
  for (const [response, expected] of cases) {
    answer = response;
    for (const submit of [welcome, retryWelcome]) {
      assert.equal(await submit("saved-request"), expected.payment_status);
      assert.deepEqual(await submit("saved-request", { details: true }), expected);
    }
  }
});
