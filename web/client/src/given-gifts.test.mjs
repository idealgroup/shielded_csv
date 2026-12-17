import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { createHash, randomBytes } from "node:crypto";
import { createGivenGiftStore } from "./given-gifts.js";

const main = fs.readFileSync(new URL("./main.jsx", import.meta.url), "utf8");
// Each record carries the address its secret names on the network it was
// made on; the fixture network's is `address-<secret>`.
const addressHere = (secret) => `address-${secret}`;
const A = { secret: "01".repeat(16), address: addressHere("01".repeat(16)), amount: 4, created: new Date().toISOString() };
const B = { secret: "02".repeat(16), address: addressHere("02".repeat(16)), amount: 7, created: new Date().toISOString() };

function memoryStorage() {
  const data = new Map();
  return {
    get length() { return data.size; }, key: (i) => [...data.keys()][i] ?? null,
    getItem: (key) => data.get(key) ?? null,
    setItem: (key, value) => data.set(key, value), removeItem: (key) => data.delete(key),
  };
}

function tab(storage, wallet) {
  wallet = { giftAddress: addressHere, givenHere: (gift) => gift.address === addressHere(gift.secret), ...wallet };
  const store = createGivenGiftStore(storage);
  let state;
  const setState = (change) => { state = typeof change === "function" ? change(state) : change; };
  const context = vm.createContext({
    localStorage: storage, givenGiftStore: store, readGifts: () => store.list(),
    GIFTS_KEY: "shielded_csv_gifts", GIFT_KEPT_MS: 604800000, GIFT_CHECK_MS: 20000,
    GIFT_RANK: { not_ready: 0, ready: 1, claimed: 2 },
    readJson: (key, fallback) => JSON.parse(storage.getItem(key)) ?? fallback,
    writeJson: (key, value) => storage.setItem(key, JSON.stringify(value)),
    useState: (initial) => { state = initial(); return [state, setState]; },
    useStoredBy: () => {}, useEffect: () => {},
    wallet, opened: Promise.resolve(), refresh: async () => {}, giftUrl: () => "fake-link", setGivingGifts: () => {},
    // The view of the wallet on screen, which the gift is given from.
    walletView: "giver-view",
  });
  const stateStart = main.indexOf("  const [gifts, setGifts]");
  const stateEnd = main.indexOf("  const [request, setRequest]", stateStart);
  const checkStart = main.indexOf("  const giftsChecked =");
  const checkEnd = main.indexOf("  const refresh =", checkStart);
  const sendStart = main.indexOf("  const sendGift = async");
  const sendEnd = main.indexOf("\n  };", sendStart) + "\n  };".length;
  vm.runInContext(`${main.slice(stateStart, stateEnd)}\n${main.slice(checkStart, checkEnd).replace(/useRef\((\w+)\)/g, "({current: $1})")}\n${main.slice(sendStart, sendEnd)}\nglobalThis.check = checkGifts; globalThis.send = sendGift;`, context);
  return context;
}

test("a delayed status update cannot erase a gift funded by another tab", async () => {
  const storage = memoryStorage();
  storage.setItem("shielded_csv_gifts", JSON.stringify([A]));
  let finishStatus;
  const status = new Promise((resolve) => { finishStatus = resolve; });
  const staleTab = tab(storage, { giftStatus: async () => status });
  const checking = staleTab.check();
  // No storage event is dispatched: tab A's React state still only knows A.
  const payerTab = tab(storage, { giveGift: async (_view, _amount, keep) => { keep(B.secret); return B.secret; }, deliverPending: () => {} });
  await payerTab.send(B.amount);
  finishStatus({ status: "ready" });
  await checking;
  const recovered = createGivenGiftStore(storage).list();
  assert.equal(recovered.find((g) => g.secret === B.secret)?.amount, B.amount);
  assert.equal(recovered.find((g) => g.secret === A.secret)?.status, "ready");
});

test("concurrent creates and out-of-order status updates preserve every gift", () => {
  const storage = memoryStorage();
  const first = createGivenGiftStore(storage), second = createGivenGiftStore(storage);
  const a = first.add(A); second.add(B);
  first.advance(a.id, "claimed"); second.advance(a.id, "ready");
  const recovered = createGivenGiftStore(storage).list();
  assert.equal(recovered.length, 2);
  assert.equal(recovered.find((g) => g.secret === A.secret).status, "claimed");
  assert.equal(recovered.find((g) => g.secret === B.secret).amount, B.amount);
});

test("a removal marker hides only its gift and a late status result cannot bring it back", () => {
  const storage = memoryStorage();
  storage.setItem("shielded_csv_gifts", JSON.stringify([A]));
  const first = createGivenGiftStore(storage), second = createGivenGiftStore(storage);
  const b = second.add(B);
  const a = first.list().find((gift) => gift.secret === A.secret);
  storage.setItem(`shielded_csv_given_gift:${a.id}:removed`, "1"); second.advance(a.id, "ready");
  assert.deepEqual(createGivenGiftStore(storage).list(), [b]);
});

test("creating a gift surfaces storage failure before a payment can start", () => {
  const storage = memoryStorage();
  storage.setItem = () => { throw new Error("storage full"); };
  assert.throws(() => createGivenGiftStore(storage).add(A), /storage full/);
});

test("giver storage events include record, status, removal and older-array changes", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const gift = store.add(A);
  assert.equal(store.handlesStorageEvent({ key: `shielded_csv_given_gift:${gift.id}` }), true);
  assert.equal(store.handlesStorageEvent({ key: `shielded_csv_given_gift:${gift.id}:ready` }), true);
  assert.equal(store.handlesStorageEvent({ key: `shielded_csv_given_gift:${gift.id}:removed` }), true);
  assert.equal(store.handlesStorageEvent({ key: "shielded_csv_gifts" }), true);
  assert.equal(store.handlesStorageEvent({ key: null }), true);
  assert.equal(Boolean(store.handlesStorageEvent({ key: "other" })), false);
});

test("legacy removal stays attached to its gift when an older tab compacts the array", () => {
  const storage = memoryStorage();
  storage.setItem("shielded_csv_gifts", JSON.stringify([A, B]));
  const store = createGivenGiftStore(storage);
  const a = store.list().find((gift) => gift.secret === A.secret);
  const b = store.list().find((gift) => gift.secret === B.secret);
  storage.setItem(`shielded_csv_given_gift:${a.id}:removed`, "1");
  // An already-open older app removes A and rewrites the shared old array.
  storage.setItem("shielded_csv_gifts", JSON.stringify([B]));
  const recovered = createGivenGiftStore(storage).list();
  assert.equal(recovered.length, 1);
  assert.equal(recovered[0].secret, B.secret);
  assert.equal(recovered[0].id, b.id);
});

test("legacy status and duplicate identity survive reordering without transferring to another gift", () => {
  const storage = memoryStorage();
  storage.setItem("shielded_csv_gifts", JSON.stringify([A, B]));
  const store = createGivenGiftStore(storage);
  const id = store.list().find((gift) => gift.secret === A.secret).id;
  store.advance(id, "claimed");
  storage.setItem("shielded_csv_gifts", JSON.stringify([B, A, { ...A, status: "ready" }]));
  const reordered = store.list();
  assert.equal(reordered.length, 2);
  assert.equal(reordered.find((gift) => gift.secret === A.secret).id, id);
  assert.equal(reordered.find((gift) => gift.secret === A.secret).status, "claimed");
  assert.equal(reordered.find((gift) => gift.secret === B.secret).status, undefined);
});


test("stable legacy ids match SHA-256 and keep cash secrets out of markers", () => {
  const secrets = [A.secret, B.secret, "00".repeat(16), "ff".repeat(16), ...Array.from({ length: 64 }, () => randomBytes(16).toString("hex"))];
  for (const secret of secrets) {
    const storage = memoryStorage();
    storage.setItem("shielded_csv_gifts", JSON.stringify([{ ...A, secret }]));
    const store = createGivenGiftStore(storage);
    const gift = store.list()[0];
    const expected = createHash("sha256").update(`shielded_csv gift id:${secret}`).digest("hex");
    assert.equal(gift.id, `legacy-${expected}`);
    store.advance(gift.id, "ready");
    for (let i = 0; i < storage.length; i++) {
      const key = storage.key(i);
      if (key === "shielded_csv_gifts") continue; // The untouched legacy array owns the secret.
      assert.equal(key.includes(secret), false);
      assert.equal(storage.getItem(key).includes(secret), false);
    }
  }
});

test("obsolete positional markers never hide or relabel a shifted legacy gift", () => {
  const storage = memoryStorage();
  storage.setItem("shielded_csv_gifts", JSON.stringify([B]));
  storage.setItem("shielded_csv_given_gift:legacy-0:removed", "1");
  storage.setItem("shielded_csv_given_gift:legacy-0:claimed", "1");
  const gifts = createGivenGiftStore(storage).list();
  assert.equal(gifts.length, 1);
  assert.equal(gifts[0].secret, B.secret);
  assert.equal(gifts[0].status, undefined);
});

test("a gift of another network is not asked for its status", async () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  // Made before a restart: its address is not the one its secret names here.
  const old = store.add({ ...A, address: "address-on-the-previous-network" });
  const here = store.add(B);
  const asked = [];
  const context = tab(storage, { giftStatus: async (secret) => { asked.push(secret); return { status: "ready" }; } });
  await context.check();
  assert.deepEqual(asked, [B.secret]);
  const listed = store.list();
  assert.equal(listed.find((g) => g.id === old.id).status, undefined);
  assert.equal(listed.find((g) => g.id === here.id).status, "ready");
});

test("a record saved without its address is offered again once this network shows the gift was made here", async () => {
  const storage = memoryStorage();
  // Saved by the build before records carried the address: one gift this
  // network shows was made here, one it shows nothing of.
  const { address: _a, ...legacyA } = A;
  const { address: _b, ...legacyB } = B;
  storage.setItem("shielded_csv_gifts", JSON.stringify([legacyA]));
  const store = createGivenGiftStore(storage);
  const kept = store.add(legacyB);
  const asked = [];
  const context = tab(storage, {
    giftMadeHere: async (secret) => (secret === A.secret ? addressHere(secret) : null),
    giftStatus: async (secret) => { asked.push(secret); return { status: "ready" }; },
  });
  await context.check();
  const listed = store.list();
  const found = listed.find((g) => g.secret === A.secret);
  assert.equal(found.address, addressHere(A.secret));
  assert.equal(found.status, "ready");
  // The other is not offered, nor asked for its status.
  assert.equal(listed.find((g) => g.id === kept.id).address, undefined);
  assert.deepEqual(asked, [A.secret]);
});

test("a gift not claimed stays listed and asked about whatever its age; a claimed one goes after 7 days", async () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const old = new Date(Date.now() - 30 * 24 * 3600 * 1000).toISOString();
  const waiting = store.add({ ...A, created: old });
  store.advance(waiting.id, "ready");
  const done = store.add({ ...B, created: old });
  store.advance(done.id, "claimed");
  const recent = store.add({ secret: "03".repeat(16), address: addressHere("03".repeat(16)), amount: 1, created: new Date().toISOString() });
  store.advance(recent.id, "claimed");
  // The list Activity draws (`readGifts`).
  const start = main.indexOf("const GIFT_KEPT_MS");
  const end = main.indexOf("const GIFT_CHECK_MS", start);
  const context = vm.createContext({ givenGiftStore: store, Date, wallet: {} });
  vm.runInContext(`${main.slice(start, end)}; globalThis.read = readGifts;`, context);
  assert.deepEqual(context.read().map((g) => g.id).sort(), [waiting.id, recent.id].sort());
  // Still asked about; past the courier's days it answers not ready, and the row stays as last known.
  const asked = [];
  const checker = tab(storage, { giftStatus: async (secret) => { asked.push(secret); return { status: "not_ready" }; } });
  await checker.check();
  assert.ok(asked.includes(A.secret));
  assert.ok(!asked.includes(B.secret));
  assert.equal(store.list().find((g) => g.id === waiting.id).status, "ready");
});

test("a refresh during a slow look at the gifts does not start a second one", async () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  store.add(A);
  store.add(B);
  const asked = [];
  let answer;
  const slow = new Promise((resolve) => { answer = resolve; });
  const checker = tab(storage, { giftStatus: async (secret) => { asked.push(secret); await slow; return { status: "ready" }; } });
  let now = Date.now();
  checker.Date = { now: () => now };
  const first = checker.check();
  await new Promise((resolve) => setImmediate(resolve));
  // Past the interval, while the first look still waits on its answer.
  now += 60_000;
  // (Not waited on to the end: a second look would wait on the same answer.)
  const second = checker.check();
  await new Promise((resolve) => setTimeout(resolve, 20));
  answer();
  await Promise.all([first, second]);
  assert.deepEqual(asked.sort(), [A.secret, B.secret].sort(), "each gift asked about once");
  // The next refresh past the interval looks again.
  now += 60_000;
  await checker.check();
  assert.equal(asked.length, 4);
});

test("a take-back marker names its wallet, sits beside its record without the secret, and goes once settled", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const a = store.add(A);
  assert.equal(store.takingBack(a.id), null);
  store.markTakingBack(a.id, { identity: "wallet-a", instance: "copy-2" });
  assert.deepEqual(store.takingBack(a.id), { identity: "wallet-a", instance: "copy-2" });
  for (let i = 0; i < storage.length; i++) {
    assert.doesNotMatch(storage.key(i), new RegExp(A.secret));
    if (storage.key(i).endsWith(":taking_back")) assert.doesNotMatch(storage.getItem(storage.key(i)), new RegExp(A.secret));
  }
  assert.equal(store.list().length, 1, "not listed as a record of its own");
  store.settleTakingBack(a.id);
  assert.equal(store.takingBack(a.id), null);
});

test("a taken-back marker sits beside its record, names the returned coin, and stays out of the records", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const a = store.add(A);
  const b = store.add(B);
  assert.equal(store.takenBack(a.id), null);
  store.markTakenBack(a.id, "cd".repeat(32));
  store.markTakenBack(b.id, null);
  assert.deepEqual(store.takenBack(a.id), { coin: "cd".repeat(32) });
  assert.deepEqual(store.takenBack(b.id), { coin: null }, "taken back, its coin unknown");
  assert.equal(store.list().length, 2, "not listed as a record of its own");
  assert.ok(store.list().every((gift) => !("takenBack" in gift)), "the records, which the backup carries, are unchanged");
});

test("the coins returned are read from the taken-back markers, whatever the records", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const a = store.add(A);
  const b = store.add(B);
  assert.deepEqual([...store.returnedCoins()], []);
  store.markTakenBack(a.id, "cd".repeat(32));
  store.markTakenBack(b.id, null);
  storage.setItem("shielded_csv_given_gift:x:taken_back_other", "ef".repeat(32));
  storage.setItem("shielded_csv_other:y:taken_back", "ef".repeat(32));
  assert.deepEqual([...store.returnedCoins()], ["cd".repeat(32)], "a coin unknown, and keys not markers, add none");
  storage.removeItem(`shielded_csv_given_gift:${a.id}`);
  assert.deepEqual([...store.returnedCoins()], ["cd".repeat(32)], "kept with no record beside it");
});
