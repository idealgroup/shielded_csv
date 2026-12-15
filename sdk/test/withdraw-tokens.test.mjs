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

test("an unlock gives its token to the withdrawal it names", async () => {
  const sdk = await connect({ module, network, storage, name: "named-withdrawal" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  // Two withdrawals whose claims the same gate refused for their token.
  const states = new Map([
    [1, "unclaimed"],
    [2, "unclaimed"],
  ]);
  const given = new Map();
  const gate = { ...gateA, epoch: "24", tokens: 1 };
  raw.history = () => [...states].map(([id, state]) => ({ id, direction: "sent", amount: 1000, timestamp: null, withdrawal: { address: "bcrt1qaddress", state, reason: null } }));
  raw.withdrawal_states = () => [...states].map(([id, state]) => ({ id, state }));
  raw.withdrawals = async () => [...states].map(([id, state]) => ({ id, needs_token: state === "unclaimed", held: state !== "unclaimed" }));
  raw.bridge_status = async () => ({ gate, post_code: "code", min_value: 1, max_value: null, scripts: [], fees: {}, depth: 1 });
  raw.withdrawal_tokens = async () => ["ee"];
  raw.withdrawal_token_used = (t) => [...given.values()].includes(t);
  raw.retry_withdrawal_claim = async (id, token) => {
    // As the bridge takes the claim with the token: it holds it now.
    given.set(Number(id), token);
    states.set(Number(id), "acknowledged");
    return { id: Number(id), state: "acknowledged", needs_token: false, token_tried: true, held: true };
  };
  try {
    await wallet.withdrawals.check();
    assert.deepEqual((await wallet.withdrawals.list()).map((w) => w.needsUnlock), [true, true]);
    assert.deepEqual(await wallet.withdrawals.unlock(post, { withdrawalId: "2" }), { tokensLeft: 0 });
    assert.deepEqual([...given], [[2, "ee"]]);
    const after = await wallet.withdrawals.list();
    assert.deepEqual(after.map((w) => [w.id, w.needsUnlock]), [["1", true], ["2", false]]);
    // Named again, it no longer waits: the token of a new epoch stays unspent.
    gate.epoch = "25";
    raw.withdrawal_tokens = async () => ["ff"];
    assert.deepEqual(await wallet.withdrawals.unlock(post, { withdrawalId: "2" }), { tokensLeft: 1 });
    assert.deepEqual([...given], [[2, "ee"]]);
  } finally {
    await wallet.close();
  }
});

test("a check queued during an unlock leaves the token to the withdrawal it names", async () => {
  const sdk = await connect({ module, network, storage, name: "named-withdrawal-check" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  // Two withdrawals whose claims the same gate refused for their token.
  const states = new Map([
    [1, "unclaimed"],
    [2, "unclaimed"],
  ]);
  const given = new Map();
  const gate = { ...gateA, epoch: "26", tokens: 1 };
  raw.history = () => [...states].map(([id, state]) => ({ id, direction: "sent", amount: 1000, timestamp: null, withdrawal: { address: "bcrt1qaddress", state, reason: null } }));
  raw.withdrawal_states = () => [...states].map(([id, state]) => ({ id, state }));
  raw.withdrawals = async () => [...states].map(([id, state]) => ({ id, needs_token: state === "unclaimed", held: state !== "unclaimed" }));
  raw.bridge_status = async () => ({ gate, post_code: "code", min_value: 1, max_value: null, scripts: [], fees: {}, depth: 1 });
  raw.withdrawal_tokens = async () => [];
  raw.withdrawal_token_used = (t) => [...given.values()].includes(t);
  raw.retry_withdrawal_claim = async (id, token) => {
    given.set(Number(id), token);
    states.set(Number(id), "acknowledged");
    return { id: Number(id), state: "acknowledged", needs_token: false, token_tried: true, held: true };
  };
  try {
    await wallet.withdrawals.check();
    assert.deepEqual((await wallet.withdrawals.list()).map((w) => w.needsUnlock), [true, true]);
    // While the post is being redeemed, a check is asked for, as the sync or
    // the app may: it is queued behind the unlock's turn.
    let checking;
    raw.withdrawal_tokens = async () => {
      checking = wallet.withdrawals.check();
      await new Promise((r) => setTimeout(r, 0));
      return ["ee"];
    };
    assert.deepEqual(await wallet.withdrawals.unlock(post, { withdrawalId: "2" }), { tokensLeft: 0 });
    await checking;
    assert.deepEqual([...given], [[2, "ee"]]);
    const after = await wallet.withdrawals.list();
    assert.deepEqual(after.map((w) => [w.id, w.needsUnlock]), [["1", true], ["2", false]]);
  } finally {
    await wallet.close();
  }
});

test("an unlock keeps the withdrawal it was asked for when its options change meanwhile", async () => {
  const sdk = await connect({ module, network, storage, name: "named-withdrawal-options" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  const states = new Map([
    [1, "unclaimed"],
    [2, "unclaimed"],
  ]);
  const given = new Map();
  const asked = [];
  const gate = { ...gateA, epoch: "27", tokens: 1 };
  raw.history = () => [...states].map(([id, state]) => ({ id, direction: "sent", amount: 1000, timestamp: null, withdrawal: { address: "bcrt1qaddress", state, reason: null } }));
  raw.withdrawal_states = () => [...states].map(([id, state]) => ({ id, state }));
  raw.withdrawals = async () => [...states].map(([id, state]) => ({ id, needs_token: state === "unclaimed", held: state !== "unclaimed" }));
  raw.bridge_status = async (payment) => {
    asked.push(payment);
    return { gate, post_code: "code", min_value: 1, max_value: null, scripts: [], fees: {}, depth: 1 };
  };
  raw.withdrawal_tokens = async () => [];
  raw.withdrawal_token_used = (t) => [...given.values()].includes(t);
  raw.retry_withdrawal_claim = async (id, token) => {
    given.set(Number(id), token);
    states.set(Number(id), "acknowledged");
    return { id: Number(id), state: "acknowledged", needs_token: false, token_tried: true, held: true };
  };
  try {
    await wallet.withdrawals.check();
    asked.length = 0;
    // The caller reuses its options object while the post is redeemed.
    const options = { withdrawalId: "2" };
    raw.withdrawal_tokens = async () => {
      options.withdrawalId = "1";
      await new Promise((r) => setTimeout(r, 0));
      return ["ff"];
    };
    assert.deepEqual(await wallet.withdrawals.unlock(post, options), { tokensLeft: 0 });
    assert.equal(asked.length, 1);
    assert.equal(String(asked[0]), "2");
    assert.deepEqual([...given], [[2, "ff"]]);
  } finally {
    await wallet.close();
  }
});
