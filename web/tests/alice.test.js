import assert from "node:assert/strict";
import test from "node:test";
import { ensureAlice, forgetAlice } from "../client/src/alice.js";

const URL = "https://demo.test/alice";
const STATUS = { name: "Alice", card: "alice-card", request: "alice-request", balance: 50, ask_max: 1, ask_every: 600, ready: true };

function bot(status = STATUS) {
  const calls = [];
  const fetch = async (url) => {
    calls.push(url);
    if (status instanceof Error) throw status;
    return { ok: true, json: async () => status };
  };
  return { calls, fetch };
}

function book(contacts = []) {
  const added = [];
  return { contacts, added, add: async (name, card) => { added.push([name, card]); contacts.push({ id: contacts.length, name, card }); } };
}

test("Alice: without network.json's alice nothing is asked or added", async () => {
  forgetAlice();
  const { calls, fetch } = bot();
  const b = book();
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: null, fetch }), "off");
  assert.deepEqual(calls, []);
  assert.deepEqual(b.added, []);
});

test("Alice: a new wallet gets her once, by her status's name and card", async () => {
  forgetAlice();
  const { calls, fetch } = bot();
  const b = book();
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: `${URL}/`, fetch }), "added");
  assert.deepEqual(calls, [`${URL}/status`]);
  assert.deepEqual(b.added, [["Alice", "alice-card"]]);
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch }), "done");
  assert.equal(calls.length, 1, "asked once");
  assert.equal(b.added.length, 1, "added once");
});

test("Alice: two refreshes at once add her once", async () => {
  forgetAlice();
  const { fetch } = bot();
  const b = book();
  const both = await Promise.all([1, 2].map(() => ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch })));
  assert.deepEqual(both, ["added", "added"]);
  assert.equal(b.added.length, 1);
});

test("Alice: a wallet that has her (her card since replaced by the one she issued) is left as it is", async () => {
  forgetAlice();
  const { calls, fetch } = bot();
  const b = book([{ id: 0, name: "Alice", card: "card-she-issued" }]);
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch }), "present");
  assert.deepEqual(calls, [], "not even asked");
  assert.deepEqual(b.added, []);
});

test("Alice: a restored wallet keeps the Alice its backup brings, and one whose backup lacks her gets her", async () => {
  forgetAlice();
  const { fetch } = bot();
  const original = book();
  await ensureAlice({ key: "original", contacts: original.contacts, add: original.add, url: URL, fetch });
  // Restored from the words: the backup carries the contacts, Alice among them.
  const restored = book(original.contacts.map((c) => ({ ...c })));
  assert.equal(await ensureAlice({ key: "restored", contacts: restored.contacts, add: restored.add, url: URL, fetch }), "present");
  assert.deepEqual(restored.added, []);
  // A backup from before she was added.
  const older = book();
  assert.equal(await ensureAlice({ key: "older", contacts: older.contacts, add: older.add, url: URL, fetch }), "added");
  assert.deepEqual(older.added, [["Alice", "alice-card"]]);
});

test("Alice: a status not ready, or no answer, adds nothing and is asked again later", async () => {
  forgetAlice();
  const b = book();
  const busy = bot({ ...STATUS, ready: false, card: null });
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch: busy.fetch, now: 0 }), "later");
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch: busy.fetch, now: 1_000 }), "later");
  assert.equal(busy.calls.length, 1, "not asked again at once");
  const down = bot(new Error("offline"));
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch: down.fetch, now: 31_000 }), "later");
  assert.deepEqual(b.added, []);
  const up = bot();
  assert.equal(await ensureAlice({ key: "w", contacts: b.contacts, add: b.add, url: URL, fetch: up.fetch, now: 62_000 }), "added");
  assert.deepEqual(b.added, [["Alice", "alice-card"]]);
});

test("Alice: a refused add (the name taken by another tab or another Alice) ends it without throwing", async () => {
  forgetAlice();
  let tries = 0;
  const add = async () => { tries++; throw new Error("a contact already has that name"); };
  const { fetch } = bot();
  assert.equal(await ensureAlice({ key: "w", contacts: [], add, url: URL, fetch }), "refused");
  assert.equal(await ensureAlice({ key: "w", contacts: [], add, url: URL, fetch }), "done");
  assert.equal(tries, 1);
});
