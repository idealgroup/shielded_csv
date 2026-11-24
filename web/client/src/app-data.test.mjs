import assert from "node:assert/strict";
import test from "node:test";
import { APP_DATA_BUDGET, ownedBy, createAppData, decodeAppData, encodeAppData, mergeKey } from "./app-data.js";
import { createGivenGiftStore } from "./given-gifts.js";
import { createWalletMetadata } from "./wallet-metadata.js";

const scope = ["local", "publisher", "validator", "l1"];
const SECRET = "0123456789abcdef0123456789abcdef";

function storage() {
  const map = new Map();
  return {
    get length() { return map.size; },
    key: (i) => [...map.keys()][i] ?? null,
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => map.set(key, String(value)),
    removeItem: (key) => map.delete(key),
  };
}

// One browser: its plain storage and the wallet-scoped metadata over it.
function browser(owner = "a") {
  const local = storage();
  const metadata = createWalletMetadata({ storage: local, scope });
  metadata.activate(owner);
  const gifts = createGivenGiftStore(local);
  const appData = createAppData({ metadata, storage: local, gifts, addressOf: (secret) => `addr-${secret}` });
  const restore = (raw) => metadata.bind().transact((view) => appData.merge(raw, view));
  return { local, metadata, gifts, appData, restore };
}

// What the wallet's history says is its own: it paid the gift's address and uses the courier.
const mine = { funded: new Set([`addr-${SECRET}`]), couriers: new Set(["https://courier.example"]) };
const nothing = { funded: new Set(), couriers: new Set() };

const request = (name, extra = {}) => ({ request: name, address: name, created: "2026-11-20T10:00:00.000Z", paid: 0, ...extra });

test("the blob is versioned JSON and empty when there is nothing to keep", () => {
  assert.equal(encodeAppData({ glass_payees: {}, glass_requests: [] }), "");
  const blob = encodeAppData({ glass_payees: { ab: 1 } });
  assert.deepEqual(JSON.parse(blob), { v: 1, keys: { glass_payees: { ab: 1 } } });
  assert.deepEqual(decodeAppData(blob), { glass_payees: { ab: 1 } });
  assert.deepEqual(decodeAppData('{"v":2,"keys":{"glass_payees":{"ab":1}}}'), {});
  assert.deepEqual(decodeAppData("not json"), {});
  assert.deepEqual(decodeAppData(""), {});
});

test("a blob over the budget drops the oldest rows first", () => {
  const rows = Array.from({ length: 200 }, (_, i) => request(`r${i}`, { memo: "x".repeat(1000) }));
  const blob = encodeAppData({ glass_requests: rows });
  assert.ok(new TextEncoder().encode(blob).length <= APP_DATA_BUDGET);
  const kept = decodeAppData(blob).glass_requests;
  assert.equal(kept[0].request, "r0");
  assert.ok(kept.length < rows.length);
});

test("merging keeps local values and adds what is missing", () => {
  const local = [request("new", { paid: 5, created: "2026-11-21T10:00:00.000Z" })];
  const merged = mergeKey("glass_requests", local, [request("new", { paid: 1 }), request("old")]);
  assert.deepEqual(merged.map((row) => [row.request, row.paid]), [["new", 5], ["old", 0]]);
  assert.deepEqual(mergeKey("glass_payees", { x: "local" }, { x: "wallet", y: "wallet" }), { x: "local", y: "wallet" });
  assert.deepEqual(mergeKey("glass_hidden_requests", ["a"], ["a", "b"]), ["a", "b"]);
  assert.deepEqual(mergeKey("glass_couriers", ["u1"], ["u2", "u1"]), ["u1", "u2"]);
  assert.deepEqual(mergeKey("glass_requests", local, "garbage"), local);
});

test("a restore brings labels, own requests, gifts, hidden rows and couriers back", () => {
  const a = browser();
  a.metadata.bind().transact((view) => {
    view.setItem("glass_payees", JSON.stringify({ addr1: "3" }));
    view.setItem("glass_requests", JSON.stringify([request("qr1", { amount: 7, paid: 7 })]));
    view.setItem("glass_hidden_requests", JSON.stringify(["hash1"]));
    // Not kept: a faucet ask is bound to its tokens, and these are per-tab or per-wallet caches.
    view.setItem("glass_queued", JSON.stringify([{ id: "q" }]));
    view.setItem("glass_shown_request", JSON.stringify("qr1"));
  });
  a.local.setItem("glass_couriers", JSON.stringify(["https://courier.example"]));
  a.local.setItem("glass_app_cache", "{}");
  a.local.setItem("glass_price", "1");
  const gift = a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  a.gifts.advance(gift.id, "ready");
  return Promise.resolve().then(() => {
    const blob = a.appData.encode(mine);
    assert.deepEqual(Object.keys(decodeAppData(blob)).sort(), ["glass_couriers", "glass_given_gifts", "glass_hidden_requests", "glass_payees", "glass_requests"]);
    assert.ok(!blob.includes("glass_queued") && !blob.includes("glass_shown_request") && !blob.includes("cache"));

    const b = browser();
    return b.restore(blob).then((changed) => {
      assert.equal(changed, true);
      assert.deepEqual(JSON.parse(b.metadata.getItem("glass_payees")), { addr1: "3" });
      assert.deepEqual(JSON.parse(b.metadata.getItem("glass_requests")).map((row) => row.request), ["qr1"]);
      assert.deepEqual(JSON.parse(b.metadata.getItem("glass_hidden_requests")), ["hash1"]);
      assert.deepEqual(JSON.parse(b.local.getItem("glass_couriers")), ["https://courier.example"]);
      const [restored] = b.gifts.list();
      assert.equal(restored.secret, SECRET);
      assert.equal(restored.status, "ready");
      assert.equal(restored.amount, 100);
      assert.equal(b.metadata.getItem("glass_queued"), null);
      assert.equal(b.metadata.getItem("glass_shown_request"), null);
      // Merging again changes nothing, and the next blob is the same.
      return b.restore(blob).then((again) => {
        assert.equal(again, false);
        assert.equal(b.gifts.list().length, 1);
        assert.deepEqual(decodeAppData(b.appData.encode(mine)), decodeAppData(blob));
      });
    });
  });
});

test("a restore does not overwrite newer local values or bring back faucet asks", async () => {
  const a = browser();
  await a.metadata.bind().transact((view) => view.setItem("glass_payees", JSON.stringify({ addr1: "old" })));
  const blob = a.appData.encode(mine);
  const b = browser();
  await b.metadata.bind().transact((view) => {
    view.setItem("glass_payees", JSON.stringify({ addr1: "newer" }));
    view.setItem("glass_requests", JSON.stringify([request("faucet-ask", { faucet: true })]));
  });
  const withFaucet = JSON.stringify({ v: 1, keys: { glass_requests: [request("kept"), request("ask", { faucet: true })] } });
  await b.restore(blob);
  await b.restore(withFaucet);
  assert.deepEqual(JSON.parse(b.metadata.getItem("glass_payees")), { addr1: "newer" });
  assert.deepEqual(JSON.parse(b.metadata.getItem("glass_requests")).map((row) => row.request).sort(), ["faucet-ask", "kept"]);
  assert.deepEqual(decodeAppData(b.appData.encode(mine)).glass_requests.map((row) => row.request), ["kept"]);
});

test("another wallet's gifts and couriers are not in the blob, this wallet's are", () => {
  const a = browser();
  const OTHER = "fedcba9876543210fedcba9876543210";
  a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z" });
  // A record from before gifts carried an address is judged by the address its secret names.
  a.gifts.add({ secret: OTHER, address: "addr-elsewhere", created: "2026-11-20T10:00:00.000Z" });
  a.local.setItem("glass_couriers", JSON.stringify(["https://courier.example", "https://other-wallets.example"]));
  const keys = decodeAppData(a.appData.encode(mine));
  assert.deepEqual(keys.glass_given_gifts.map((gift) => gift.secret), [SECRET]);
  assert.deepEqual(keys.glass_couriers, ["https://courier.example"]);
  assert.equal(a.appData.encode(nothing), "");
});

test("another wallet's metadata is not read, and an unreadable blob changes nothing", async () => {
  const a = browser("a");
  await a.metadata.bind().transact((view) => view.setItem("glass_payees", JSON.stringify({ x: "1" })));
  a.metadata.activate("b");
  assert.equal(a.appData.encode(mine), "");
  assert.equal(await a.restore("garbage"), false);
});

test("what the wallet owns is read from the raw wasm history, where a payment is \"sent\"", () => {
  const entry = (direction, counterparty, courier = null) => ({
    id: 1, direction, amount: 1, counterparty, coin: "00", nullifier: null, status: "confirmed",
    confirmation: "confirmed", proof_delivered: false, handoff_delivered: false, timestamp: 1, courier, request_courier: courier,
  });
  const w = {
    history: () => [entry("sent", `addr-${SECRET}`, "https://courier.example"), entry("received", "addr-received", "https://received.example")],
    contacts_courier: () => "https://collect.example",
    contacts: () => [{ courier: null, card_courier: "https://contact.example" }],
  };
  const owned = ownedBy(w);
  assert.deepEqual([...owned.funded], [`addr-${SECRET}`]);
  assert.ok(owned.couriers.has("https://collect.example") && owned.couriers.has("https://contact.example") && owned.couriers.has("https://courier.example"));
  const a = browser();
  a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z" });
  a.gifts.add({ secret: "fedcba9876543210fedcba9876543210", address: "addr-foreign", created: "2026-11-20T10:00:00.000Z" });
  assert.deepEqual(decodeAppData(a.appData.encode(owned)).glass_given_gifts.map((gift) => gift.secret), [SECRET]);
});

test("a removed gift is not brought back by a blob that still holds it", async () => {
  const a = browser();
  const gift = a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  const blob = a.appData.encode(mine);
  a.gifts.remove(gift.id);
  await a.metadata.bind().transact((view) => view.setItem("glass_removed_gifts", JSON.stringify([`addr-${SECRET}`])));
  assert.equal(await a.restore(blob), false);
  assert.equal(a.gifts.list().length, 0);
  // The removal travels with the blob, so another browser restoring both blobs skips it too.
  const b = browser();
  await b.restore(a.appData.encode(mine));
  await b.restore(blob);
  assert.equal(b.gifts.list().length, 0);
});
