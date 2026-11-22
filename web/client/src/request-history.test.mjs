import assert from "node:assert/strict";
import test from "node:test";
import { createRequestActions, createRequestHistory, keepRequestHistory, withPayments } from "./request-history.js";

const key = "requests";
function harness(entries = []) {
  const data = new Map([[key, JSON.stringify(entries)]]);
  const storage = { getItem: (key) => data.get(key) ?? null, setItem: (key, value) => data.set(key, value) };
  const history = createRequestHistory({ storage, key });
  let issued = 0;
  const wallet = {
    createRequest: async () => `new-${++issued}`,
    parseRequest: async (request) => ({ address: request, courier: "https://courier.test" }),
    courier: () => ({ current: "https://courier.test" }),
  };
  const actions = () => createRequestActions({ wallet, ready: Promise.resolve(), history });
  return { storage, history, wallet, actions, rows: history.read };
}
const fullHistory = () => Array.from({ length: 50 }, (_, i) => ({ request: `kept-${i}`, paid: 0 }));

test("rolling history retains unresolved faucet asks in their existing order", () => {
  const ordinary = [...fullHistory(), { request: "oldest-ordinary", paid: 0 }];
  for (const state of ["asked", "queued", "recovering", "interrupted", "failed", "acknowledged"]) {
    const faucet = { request: "faucet", faucet: true, state, amount: 5, paid: 0, payment_coins: ["missing-proof"] };
    const entries = [...ordinary, faucet];
    const kept = keepRequestHistory(entries);
    assert.deepEqual(kept, [...ordinary.slice(0, 50), faucet]);
    assert.equal(kept.at(-1), faucet, `${state} faucet metadata stays intact`);
    assert.equal(kept.length, 51);
  }
});

test("editing the oldest paid request preserves its row, history limit and payment attribution", async () => {
  for (const paid of [5]) {
    const original = { request: "paid-alice", address: "alice-owed", amount: 5, paid };
    const state = harness([...fullHistory().slice(0, 49), original]);
    const edited = await state.actions().create(7, "edited", original.request);
    assert.deepEqual(state.rows().slice(0, 2).map((row) => row.request), [edited.request, original.request]);
    assert.equal(state.rows().length, 50);
    assert.equal(state.rows()[0].memo, "edited");
    state.history.update((list) => list.map((row) => withPayments(row, [{ id: "alice-payment", direction: "INCOMING", status: "RECEIVED", counterparty: original.address, amount: 5 }])));
    assert.equal(state.rows().find((row) => row.request === original.request).paid, 5);
    assert.equal(state.rows().find((row) => row.request === edited.request).paid, 0);
  }
});

test("ordinary unpaid QR edits replace the old row but paid requests remain", async () => {
  for (const paid of [0, 5]) {
    const state = harness([{ request: "old", paid }]);
    await state.actions().create(7, "new", "old");
    assert.equal(state.rows().some((row) => row.request === "old"), paid > 0);
  }
});
