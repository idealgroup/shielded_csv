import assert from "node:assert/strict";
import test from "node:test";
import { connect } from "../dist/engine.js";
import { glue, network, wasm } from "./source.mjs";

// The engine under the class, with the module built from this checkout,
// before a bridge with a post gate faked at the module's edge.
const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
await module.default({ module_or_path: wasm });
const values = new Map();
const storage = { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: (k) => values.delete(k) };
const post = "https://x.com/someone/status/1";
const gateA = { issuer: "11", epoch: "22", key: "33", tokens: 2, require: [] };
const gateB = { ...gateA, epoch: "23" };

test("tokens the bridge refused stay spent while another gate is unlocked", async () => {
  const sdk = await connect({ module, network, storage, name: "refused-other-gate" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  // The gate the bridge names, and the tokens offered to it, in order.
  let current = gateA;
  const offered = [];
  raw.bridge_status = async () => ({ gate: current, post_code: "code", min_value: 1, max_value: null, scripts: [], fees: {}, depth: 1 });
  raw.withdrawal_tokens = async (g) => (g.epoch === gateA.epoch ? ["aa", "bb"] : ["cc", "dd"]);
  // The wallet gave none of them to a withdrawal.
  raw.withdrawal_token_used = () => false;
  raw.withdraw = async (_to, _amount, token) => {
    offered.push(token);
    // As the module refuses a token the bridge will not take, before any coin is made.
    throw Object.assign(new Error("the bridge will not take this withdrawal token"), { paymentOutcome: "not-made", tokenRefused: true });
  };
  try {
    assert.deepEqual(await wallet.withdrawals.unlock(post), { tokensLeft: 2 });
    await assert.rejects(wallet.withdraw("bcrt1qaddress", 1000), { noTokens: true, paymentOutcome: "not-made" });
    assert.deepEqual(offered, ["aa", "bb"]);
    // Another gate's post, as for a withdrawal waiting at another bridge.
    current = gateB;
    assert.deepEqual(await wallet.withdrawals.unlock(post), { tokensLeft: 2 });
    // Back at the first gate, its post claimed again: the wallet's own record
    // knows nothing of those tokens, so only the kept refusals keep them spent.
    current = gateA;
    assert.deepEqual(await wallet.withdrawals.unlock(post), { tokensLeft: 0 });
    await assert.rejects(wallet.withdraw("bcrt1qaddress", 1000), { noTokens: true });
    assert.deepEqual(offered, ["aa", "bb"]);
  } finally {
    await wallet.close();
  }
});
