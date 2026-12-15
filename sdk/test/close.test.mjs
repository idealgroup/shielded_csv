import assert from "node:assert/strict";
import test from "node:test";
import { connect } from "../dist/engine.js";
import { glue, network, wasm } from "./source.mjs";

// The engine under the class, with the module built from this checkout.
const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
await module.default({ module_or_path: wasm });
const values = new Map();
const storage = { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: (k) => values.delete(k) };

test("a closed wallet is freed, and refuses every call before it reaches the module", async () => {
  const sdk = await connect({ module, network, storage, name: "closing" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  assert.equal(typeof (await wallet.address()), "string");
  // Asked before the close: finished first.
  const before = wallet.balance();
  const closed = wallet.close();
  assert.equal(await before, 0);
  await closed;
  await assert.rejects(wallet.address(), /the wallet is closed/);
  await assert.rejects(wallet.history(), /the wallet is closed/);
  assert.equal(raw.__wbg_ptr, 0);
  assert.throws(() => raw.address());
  // The lock was let go of: the wallet opens again.
  const again = await sdk.openWallet();
  assert.equal(typeof (await again.address()), "string");
  await again.close();
});

test("a call made once close is called is refused, in the same tick too, and what was asked before is finished", async () => {
  const sdk = await connect({ module, network, storage, name: "same-tick" });
  const { wallet } = await sdk.createWallet();
  const before = wallet.mint(7);
  const closed = wallet.close();
  // Made after close, before anything was awaited.
  const after = [wallet.mint(5), wallet.address(), wallet.contacts.list(), wallet.steps.ratchetPending(), wallet.sync(), wallet.gifts.give("00".repeat(16), 1)];
  assert.throws(() => wallet.start(), /the wallet is closed/);
  assert.equal(await before, 7);
  for (const call of after) await assert.rejects(call, /the wallet is closed/);
  await assert.rejects(after[5], { paymentOutcome: "not-made" });
  await closed;
  const again = await sdk.openWallet();
  try {
    assert.equal(await again.balance(), 7);
  } finally {
    await again.close();
  }
});

test("a sync round under way when the wallet is closed stops at its next step, quietly", async () => {
  const sdk = await connect({ module, network, storage, name: "round" });
  const { wallet } = await sdk.createWallet();
  const errors = [];
  wallet.on("sync_error", (event) => errors.push(event.step));
  // The publisher cannot be reached: a round's steps fail, which a round not closed reports.
  await wallet.mint(3);
  await wallet.pay({ to: await wallet.raw.new_request(undefined, undefined), amount: 1 }).catch(() => {});
  await wallet.sync();
  assert.ok(errors.length > 0);
  errors.length = 0;
  const round = wallet.sync();
  await wallet.close();
  await round;
  assert.deepEqual(errors, []);
});

test("a sync interval or wait the timers or the module cannot hold is refused", async () => {
  const sdk = await connect({ module, network, storage, name: "timers" });
  const { wallet } = await sdk.createWallet();
  try {
    for (const intervalMs of [2 ** 31, Infinity, NaN, 0]) assert.throws(() => wallet.start({ intervalMs }), { name: "TypeError", message: /sync interval/ });
    const to = await wallet.raw.new_request(undefined, undefined);
    for (const waitMs of [2 ** 32, -1, Infinity, NaN]) {
      await assert.rejects(wallet.pay({ to, amount: 1 }, { waitMs }), { name: "TypeError", paymentOutcome: "not-made", message: /waitMs/ });
      await assert.rejects(wallet.gifts.give("00".repeat(16), 1, { waitMs }), { name: "TypeError", paymentOutcome: "not-made", message: /waitMs/ });
      await assert.rejects(wallet.gifts.claim("00".repeat(16), { waitMs }), { name: "TypeError", message: /waitMs/ });
    }
  } finally {
    await wallet.close();
  }
});
