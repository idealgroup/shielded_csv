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
    GIFTS_KEY: "glass_gifts", GIFT_KEPT_MS: 604800000, GIFT_CHECK_MS: 20000,
    GIFT_RANK: { not_ready: 0, ready: 1, claimed: 2 },
    readJson: (key, fallback) => JSON.parse(storage.getItem(key)) ?? fallback,
    writeJson: (key, value) => storage.setItem(key, JSON.stringify(value)),
    useState: (initial) => { state = initial(); return [state, setState]; },
    useStoredBy: () => {}, useEffect: () => {},
    wallet, opened: Promise.resolve(), refresh: async () => {}, giftUrl: () => "fake-link",
  });
  const stateStart = main.indexOf("  const [gifts, setGifts]");
  const stateEnd = main.indexOf("  const [request, setRequest]", stateStart);
  const checkStart = main.indexOf("  const giftsChecked =");
  const checkEnd = main.indexOf("  const refresh =", checkStart);
  const sendStart = main.indexOf("  const sendGift = async");
  const sendEnd = main.indexOf("\n  };", sendStart) + "\n  };".length;
  vm.runInContext(`${main.slice(stateStart, stateEnd)}\n${main.slice(checkStart, checkEnd).replace("useRef(0)", "({current: 0})")}\n${main.slice(sendStart, sendEnd)}\nglobalThis.check = checkGifts; globalThis.send = sendGift;`, context);
  return context;
}

test("a delayed status update cannot erase a gift funded by another tab", async () => {
  const storage = memoryStorage();
  storage.setItem("glass_gifts", JSON.stringify([A]));
  let finishStatus;
  const status = new Promise((resolve) => { finishStatus = resolve; });
  const staleTab = tab(storage, { giftStatus: async () => status });
  const checking = staleTab.check();
  // No storage event is dispatched: tab A's React state still only knows A.
  const payerTab = tab(storage, { giveGift: async (_amount, keep) => { keep(B.secret); return B.secret; }, deliverPending: () => {} });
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

test("Remove affects only its gift and a late status result cannot resurrect it", () => {
  const storage = memoryStorage();
  storage.setItem("glass_gifts", JSON.stringify([A]));
  const first = createGivenGiftStore(storage), second = createGivenGiftStore(storage);
  const b = second.add(B);
  const a = first.list().find((gift) => gift.secret === A.secret);
  first.remove(a.id); second.advance(a.id, "ready");
  assert.deepEqual(createGivenGiftStore(storage).list(), [b]);
});

test("creating a gift surfaces storage failure before a payment can start", () => {
  const storage = memoryStorage();
  storage.setItem = () => { throw new Error("storage full"); };
  assert.throws(() => createGivenGiftStore(storage).add(A), /storage full/);
});


test("removing a new giver gift leaves no cash secret in its storage markers", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const gift = store.add(A);
  store.advance(gift.id, "ready");
  store.remove(gift.id);
  for (let i = 0; i < storage.length; i++) {
    const key = storage.key(i);
    assert.equal(key.includes(A.secret), false);
    assert.equal(storage.getItem(key).includes(A.secret), false);
  }
  assert.deepEqual(store.list(), []);
});

test("giver storage events include record, status, removal and older-array changes", () => {
  const storage = memoryStorage();
  const store = createGivenGiftStore(storage);
  const gift = store.add(A);
  assert.equal(store.handlesStorageEvent({ key: `glass_given_gift:${gift.id}` }), true);
  assert.equal(store.handlesStorageEvent({ key: `glass_given_gift:${gift.id}:ready` }), true);
  assert.equal(store.handlesStorageEvent({ key: `glass_given_gift:${gift.id}:removed` }), true);
  assert.equal(store.handlesStorageEvent({ key: "glass_gifts" }), true);
  assert.equal(store.handlesStorageEvent({ key: null }), true);
  assert.equal(Boolean(store.handlesStorageEvent({ key: "other" })), false);
});

test("legacy removal stays attached to its gift when an older tab compacts the array", () => {
  const storage = memoryStorage();
  storage.setItem("glass_gifts", JSON.stringify([A, B]));
  const store = createGivenGiftStore(storage);
  const a = store.list().find((gift) => gift.secret === A.secret);
  const b = store.list().find((gift) => gift.secret === B.secret);
  store.remove(a.id);
  // An already-open older app removes A and rewrites the shared old array.
  storage.setItem("glass_gifts", JSON.stringify([B]));
  const recovered = createGivenGiftStore(storage).list();
  assert.equal(recovered.length, 1);
  assert.equal(recovered[0].secret, B.secret);
  assert.equal(recovered[0].id, b.id);
});

test("legacy status and duplicate identity survive reordering without transferring to another gift", () => {
  const storage = memoryStorage();
  storage.setItem("glass_gifts", JSON.stringify([A, B]));
  const store = createGivenGiftStore(storage);
  const id = store.list().find((gift) => gift.secret === A.secret).id;
  store.advance(id, "claimed");
  storage.setItem("glass_gifts", JSON.stringify([B, A, { ...A, status: "ready" }]));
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
    storage.setItem("glass_gifts", JSON.stringify([{ ...A, secret }]));
    const store = createGivenGiftStore(storage);
    const gift = store.list()[0];
    const expected = createHash("sha256").update(`glass gift id:${secret}`).digest("hex");
    assert.equal(gift.id, `legacy-${expected}`);
    store.advance(gift.id, "ready");
    store.remove(gift.id);
    for (let i = 0; i < storage.length; i++) {
      const key = storage.key(i);
      if (key === "glass_gifts") continue; // The untouched legacy array owns the secret.
      assert.equal(key.includes(secret), false);
      assert.equal(storage.getItem(key).includes(secret), false);
    }
  }
});

test("obsolete positional markers never hide or relabel a shifted legacy gift", () => {
  const storage = memoryStorage();
  storage.setItem("glass_gifts", JSON.stringify([B]));
  storage.setItem("glass_given_gift:legacy-0:removed", "1");
  storage.setItem("glass_given_gift:legacy-0:claimed", "1");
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
  storage.setItem("glass_gifts", JSON.stringify([legacyA]));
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
  // Removed, it leaves nothing behind.
  store.remove(found.id);
  assert.equal([...Array(storage.length).keys()].map((i) => storage.key(i)).some((key) => key.endsWith(":address")), false);
});
