// Offline orchestration tests: execute the production contact-payment
// functions with storage, request verification and payment submission mocked.
// No WASM, node service, real keys or payments are needed for this guard.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8");
const start = source.indexOf("function takeSpare(");
const end = source.indexOf("function takeIn(", start);
assert.ok(start >= 0 && end > start, "contact-payment functions are present");
const paymentFunctions = source.slice(start, end);
const NOW = 1800000000000;
const BOB = "bob@test.invalid";
const SPARE = "verified-bob-spare";
const CONTACTS = "glass_chat_contacts";
const ASKS = "glass_chat_asks";

function fixture({ age = null, spare = SPARE, askAddr = BOB } = {}) {
  const store = new Map([
    [CONTACTS, JSON.stringify({ [BOB]: { name: "Bob", key: "bob-key", spare } })],
    [ASKS, JSON.stringify(age === null ? {} : { [askAddr]: { amount: 10, memo: "original", at: NOW - age } })],
  ]);
  const payments = [];
  const context = vm.createContext({
    BRIDGE: true,
    Date: { now: () => NOW },
    localStorage: {
      getItem: (key) => store.get(key) ?? null,
      setItem: (key, value) => store.set(key, String(value)),
    },
    chatContacts: () => JSON.parse(store.get(CONTACTS)),
    keepContacts: (contacts) => store.set(CONTACTS, JSON.stringify(contacts)),
    safeRead: () => ({ key: "bob-key", amount: null }),
    payLightningInvoice: async ({ invoice, amount_sats }) => {
      payments.push({ invoice, amount_sats });
      return { status: "PENDING" };
    },
    emitWalletEvent() {},
    // Bob is reached through the chat, not the courier.
    isCourierContact: () => false,
    notePaidTo: (_addr, payment) => payment,
    relay() { assert.fail("must not send another ask"); },
    setTimeout() { assert.fail("must not start another wait"); },
  });
  vm.runInContext(paymentFunctions, context, { filename: "client-wallet-contact-payments.js" });
  return { context, store, payments };
}

for (const age of [0, 2 * 60 * 1000]) {
  test(`an outstanding ask (${age} ms old) blocks a fresh spare and its late answer pays once`, async () => {
    const { context, store, payments } = fixture({ age });
    const beforeContacts = store.get(CONTACTS);
    const beforeAsks = store.get(ASKS);

    // A second slide must not change the original amount or consume the
    // spare, including after the 90-second foreground wait has elapsed.
    await assert.rejects(context.payTo(BOB, 25, "retry"), /Still waiting on Bob's wallet/);
    assert.equal(store.get(CONTACTS), beforeContacts);
    assert.equal(store.get(ASKS), beforeAsks);
    assert.equal(payments.length, 0);

    assert.equal(await context.payLate(BOB, "original-answer"), true);
    assert.deepEqual(payments, [{ invoice: "original-answer", amount_sats: 10 }]);
    assert.equal(context.openAsk(BOB), null);
    assert.equal(store.get(CONTACTS), beforeContacts);
    assert.equal(await context.payLate(BOB, "original-answer"), false);
    assert.equal(payments.length, 1);
  });
}

test("an outstanding ask without a spare still blocks another send", async () => {
  const { context, store, payments } = fixture({ age: 0, spare: null });
  const before = store.get(ASKS);
  await assert.rejects(context.payTo(BOB, 10, null), /Still waiting on Bob's wallet/);
  assert.equal(store.get(ASKS), before);
  assert.equal(payments.length, 0);
});

for (const [name, options] of [
  ["no outstanding ask", {}],
  ["an expired ask", { age: 30 * 60 * 1000 }],
  ["an ask for a different contact", { age: 0, askAddr: "carol@test.invalid" }],
]) {
  test(`${name} allows a spare payment`, async () => {
    const { context, store, payments } = fixture(options);
    const beforeAsks = store.get(ASKS);
    await context.payTo(BOB, 25, null);
    assert.deepEqual(payments, [{ invoice: SPARE, amount_sats: 25 }]);
    assert.equal(JSON.parse(store.get(CONTACTS))[BOB].spare, null);
    assert.equal(store.get(ASKS), beforeAsks);
  });
}
