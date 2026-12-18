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
  const before = wallet.createRequest();
  const closed = wallet.close();
  // Made after close, before anything was awaited.
  const after = [wallet.createRequest(), wallet.address(), wallet.contacts.list(), wallet.steps.ratchetPending(), wallet.sync(), wallet.gifts.give("00".repeat(16), 1)];
  assert.throws(() => wallet.start(), /the wallet is closed/);
  const request = await before;
  for (const call of after) await assert.rejects(call, /the wallet is closed/);
  await assert.rejects(after[5], { paymentOutcome: "not-made" });
  await closed;
  const again = await sdk.openWallet();
  try {
    assert.equal(await again.owns(request), true);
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
  await wallet.raw.mint(3n);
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

test("a wallet closed as its sync round reaches the withdrawals and Lightning payments reports no error", async () => {
  const sdk = await connect({ module, network, storage, name: "round-follow" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  const errors = [];
  wallet.on("sync_error", (event) => errors.push(event.step));
  // The round reads the contacts before it receives and after: closed in
  // that second turn, it goes on to follow the withdrawals and payments.
  // A call asked before the close and still under way holds the close
  // open meanwhile.
  const contacts = raw.contacts.bind(raw);
  let reads = 0;
  let closed, exported, finish;
  raw.export_keyfile = () => new Promise((resolve) => (finish = resolve));
  raw.contacts = () => {
    if (++reads === 2) {
      errors.length = 0;
      exported = wallet.exportKeyfile();
      closed = wallet.close();
    }
    return contacts();
  };
  await wallet.sync();
  assert.equal(reads, 2);
  assert.deepEqual(errors, []);
  const bytes = Uint8Array.of(1);
  finish(bytes);
  assert.equal(await exported, bytes);
  await closed;
  assert.deepEqual(errors, []);
});

test("a Lightning lookup asked once close is called is refused, and one under way does not hold the close", async () => {
  const sdk = await connect({ module, network, storage, name: "lookup" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  const errors = [];
  wallet.on("sync_error", (event) => errors.push(event.step));
  // Lookups that answer only when told to.
  let answerTerms, answerStatuses;
  const asked = { terms: 0, address: 0, statuses: 0 };
  raw.lightning_terms = () => (asked.terms++, new Promise((resolve) => (answerTerms = resolve)));
  raw.lightning_address = () => (asked.address++, Promise.reject(new Error("not asked")));
  raw.lightning_statuses = () => (asked.statuses++, new Promise((resolve) => (answerStatuses = resolve)));
  const terms = wallet.lightning.getTerms();
  const check = wallet.lightning.check();
  while (!answerStatuses) await new Promise((resolve) => setImmediate(resolve));
  const closed = wallet.close();
  const after = [wallet.lightning.getTerms(), wallet.lightning.lookupAddress("pay@example.com"), wallet.lightning.check()];
  for (const call of after) await assert.rejects(call, /the wallet is closed/);
  assert.deepEqual(asked, { terms: 1, address: 0, statuses: 1 });
  // The module's lookups own what they need of the wallet: it is freed while they are out.
  await closed;
  assert.equal(raw.__wbg_ptr, 0);
  answerTerms({ network: "local", min_sats: 1, max_sats: 2, fee_limit_sats: 3, retry_secs: 4 });
  assert.equal((await terms).maxSats, 2);
  answerStatuses([]);
  // What it found is not kept: the turn that keeps it is refused.
  await assert.rejects(check, /the wallet is closed/);
  assert.deepEqual(errors, []);
});

test("a Lightning fee estimate asked once close is called is refused before it asks anyone", async (t) => {
  const sdk = await connect({ module, network: { ...network, withdraw: "http://bridge.invalid" }, storage, name: "fee-quote" });
  const { wallet } = await sdk.createWallet();
  const raw = wallet.raw;
  const asked = [];
  t.mock.method(globalThis, "fetch", async (url) => {
    asked.push(String(url));
    throw new Error("not asked");
  });
  raw.parse_lightning_invoice = () => {
    asked.push("invoice");
    throw new Error("not asked");
  };
  const closed = wallet.close();
  for (const to of ["pay@example.com", "lnbcrt1invoice"]) await assert.rejects(wallet.lightningFeeQuote(to, 10), /the wallet is closed/);
  await closed;
  for (const to of ["pay@example.com", "lnbcrt1invoice"]) await assert.rejects(wallet.lightningFeeQuote(to, 10), /the wallet is closed/);
  assert.deepEqual(asked, []);
});
