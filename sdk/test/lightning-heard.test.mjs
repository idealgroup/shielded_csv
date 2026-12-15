import assert from "node:assert/strict";
import test from "node:test";
import { connect } from "../dist/engine.js";
import { glue, network, wasm } from "./source.mjs";

// The engine under the class, with the module built from this checkout,
// before a payout service faked at the module's edge.
const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
await module.default({ module_or_path: wasm });
const values = new Map();
const storage = { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: (k) => values.delete(k) };
const name = "lightning-heard";
const key = `shielded_csv_wallet_sdk_${name}`;
const later = () => new Promise((resolve) => setTimeout(resolve, 20));

// The service's record and the wallet's sent transfers, which outlive a restart as the module's would.
const records = [];
const sent = [];
let paid = 0;
function fake(raw) {
  raw.history = () => sent.map((id) => ({ id, direction: "sent" }));
  raw.lightning_payments = async () => records;
  raw.pay_lightning = async (to, amount, _metadata, intent) => {
    paid += 1;
    sent.push(sent.length + 1);
    const record = { payout: `p${paid}`, intent, to, kind: "address", amount: Number(amount), payment: sent.length, state: "sending", reason: null, invoice: null, preimage: null, fee_msat: null };
    records.push(record);
    return record;
  };
}
const heardMarks = (stored) => JSON.parse(stored).pending.map((p) => p.heard === true);

test("a Lightning payment is marked heard only once its caller has the outcome", async () => {
  const sdk = await connect({ module, network, storage, name });
  const { wallet } = await sdk.createWallet();
  fake(wallet.raw);
  const payment = { address: "someone@example.com", amountSats: 1000, maxFeeSats: 10 };
  let delivered;
  try {
    // What storage holds when the caller first has the result.
    const first = await wallet.payLightning(payment).then((result) => {
      delivered = values.get(key);
      return result;
    });
    assert.equal(first.recovered, false);
    assert.deepEqual(heardMarks(delivered), [false]);
    // Once the caller had its turn, the mark is written.
    await later();
    assert.deepEqual(heardMarks(values.get(key)), [true]);
  } finally {
    await wallet.close();
  }
  // A restart from the state the caller saw, as if it ended before keeping
  // the result: the retry is answered with that payment, and pays nothing.
  values.set(key, delivered);
  const again = await sdk.openWallet();
  fake(again.raw);
  try {
    const retry = await again.payLightning(payment);
    assert.equal(retry.recovered, true);
    assert.equal(retry.id, "p1");
    assert.equal(paid, 1);
    // Heard now: a payment asked after this one pays again, on purpose.
    await later();
    assert.equal((await again.payLightning(payment)).recovered, false);
    assert.equal(paid, 2);
  } finally {
    await again.close();
  }
});

test("a wallet closed before its caller has the outcome leaves the payment unheard, quietly", async () => {
  const sdk = await connect({ module, network, storage, name: "lightning-closed" });
  const { wallet } = await sdk.createWallet();
  fake(wallet.raw);
  const result = wallet.payLightning({ address: "other@example.com", amountSats: 500, maxFeeSats: 10 });
  const closed = wallet.close();
  assert.equal((await result).recovered, false);
  await closed;
  await later();
  assert.deepEqual(heardMarks(values.get("shielded_csv_wallet_sdk_lightning-closed")), [false]);
});

test("a wallet closed once its caller has the outcome keeps the payment heard", async () => {
  const sdk = await connect({ module, network, storage, name: "lightning-closed-after" });
  const { wallet } = await sdk.createWallet();
  fake(wallet.raw);
  const payment = { address: "third@example.com", amountSats: 700, maxFeeSats: 10 };
  const first = await wallet.payLightning(payment);
  assert.equal(first.recovered, false);
  // Closed at once, before the deferred mark would be written.
  await wallet.close();
  assert.deepEqual(heardMarks(values.get("shielded_csv_wallet_sdk_lightning-closed-after")), [true]);
  const before = paid;
  // Paying the same address and amount again, on purpose, makes a new payment.
  const again = await sdk.openWallet();
  fake(again.raw);
  try {
    const second = await again.payLightning(payment);
    assert.equal(second.recovered, false);
    assert.equal(paid, before + 1);
  } finally {
    await again.close();
  }
});
