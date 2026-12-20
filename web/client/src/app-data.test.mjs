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
  const restore = (raw) => metadata.bind().transact((view) => appData.merge(raw, view).changed);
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

test("a blob over the budget drops entry labels, oldest first, before any request", () => {
  // A full list of long labels and enough requests that both do not fit.
  const labels = Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`coin:${"d".repeat(60)}${String(i).padStart(4, "0")}`, "l".repeat(200)]));
  const rows = Array.from({ length: 40 }, (_, i) => request(`r${i}`, { memo: "m".repeat(1000) }));
  const blob = encodeAppData({ glass_entry_labels: labels, glass_requests: rows });
  assert.ok(new TextEncoder().encode(blob).length <= APP_DATA_BUDGET);
  const kept = decodeAppData(blob);
  assert.equal(kept.glass_requests.length, rows.length, "every request stays");
  const names = Object.keys(kept.glass_entry_labels ?? {});
  assert.ok(names.length < 200, "labels were dropped");
  assert.deepEqual(names, Object.keys(labels).slice(200 - names.length), "the newest labels stay");
  // Where requests alone do not fit, every label is gone before the first request.
  const more = Array.from({ length: 200 }, (_, i) => request(`r${i}`, { memo: "m".repeat(1000) }));
  const tight = decodeAppData(encodeAppData({ glass_entry_labels: labels, glass_requests: more }));
  assert.deepEqual(tight.glass_entry_labels ?? {}, {});
  assert.ok(tight.glass_requests.length < more.length);
});

test("merging keeps local values and adds what is missing", () => {
  const local = [request("new", { paid: 5, created: "2026-11-21T10:00:00.000Z" })];
  const merged = mergeKey("glass_requests", local, [request("new", { paid: 1 }), request("old")]);
  assert.deepEqual(merged.map((row) => [row.request, row.paid]), [["new", 5], ["old", 0]]);
  assert.deepEqual(mergeKey("glass_payees", { x: "local" }, { x: "wallet", y: "wallet" }), { x: "local", y: "wallet" });
  // Entry labels likewise, text only.
  assert.deepEqual(mergeKey("glass_entry_labels", { "coin:a": "local" }, { "coin:a": "wallet", "coin:b": "wallet", "coin:c": 5, "coin:d": "" }), { "coin:b": "wallet", "coin:a": "local" });
  // Markers are oldest first: what the wallet brings goes before what is here.
  assert.deepEqual(mergeKey("glass_hidden_requests", ["a"], ["a", "b"]), ["b", "a"]);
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
  a.local.setItem(`glass_given_gift:${gift.id}:removed`, "1");
  await a.metadata.bind().transact((view) => view.setItem("glass_removed_gifts", JSON.stringify([`addr-${SECRET}`])));
  assert.equal(await a.restore(blob), false);
  assert.equal(a.gifts.list().length, 0);
  // The removal travels with the blob, so another browser restoring both blobs skips it too.
  const b = browser();
  await b.restore(a.appData.encode(mine));
  await b.restore(blob);
  assert.equal(b.gifts.list().length, 0);
});

test("a gift the browser cannot store stays in the blob written back, and a malformed row is skipped", async () => {
  const a = browser();
  a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  const blob = JSON.stringify({ v: 1, keys: { glass_given_gifts: [null, 7, { secret: "not hex" }, ...decodeAppData(a.appData.encode(mine)).glass_given_gifts] } });
  const b = browser();
  // The gift store's write fails (storage full, say).
  b.gifts.add = () => { throw new Error("QuotaExceededError"); };
  const { changed, unstored } = await b.metadata.bind().transact((view) => b.appData.merge(blob, view));
  assert.equal(changed, false);
  assert.deepEqual(unstored.map((gift) => gift.secret), [SECRET]);
  // What the wallet is given back still holds the secret, though nothing here stores it.
  assert.deepEqual(decodeAppData(b.appData.encode(mine, unstored)).glass_given_gifts.map((gift) => [gift.secret, gift.status]), [[SECRET, undefined]]);
  // Once removed here, a carried gift is not written back.
  await b.metadata.bind().transact((view) => view.setItem("glass_removed_gifts", JSON.stringify([`addr-${SECRET}`])));
  assert.equal(decodeAppData(b.appData.encode(mine, unstored)).glass_given_gifts, undefined);
});

test("a stale blob's removal markers do not push out newer local ones, and every removal is honoured", async () => {
  const stale = Array.from({ length: 200 }, (_, i) => `addr-old${i}`);
  const merged = mergeKey("glass_removed_gifts", ["addr-local"], stale);
  assert.equal(merged.length, 200);
  assert.equal(merged.at(-1), "addr-local");
  assert.ok(!merged.includes("addr-old0"));
  // A gift whose removal the cap trimmed from the merged list is still not brought back.
  const a = browser();
  const OLD = "fedcba9876543210fedcba9876543210";
  a.gifts.add({ secret: OLD, address: "addr-old0", created: "2026-11-20T10:00:00.000Z" });
  const blob = JSON.stringify({ v: 1, keys: { glass_removed_gifts: stale, glass_given_gifts: a.gifts.list().map(({ id, ...gift }) => gift) } });
  const b = browser();
  await b.metadata.bind().transact((view) => view.setItem("glass_removed_gifts", JSON.stringify(["addr-local"])));
  await b.restore(blob);
  assert.equal(b.gifts.list().length, 0);
  assert.equal(JSON.parse(b.metadata.getItem("glass_removed_gifts")).at(-1), "addr-local");
});

test("the couriers the kept requests name stay in the blob after the wallet's courier changes", async () => {
  const local = storage();
  const metadata = createWalletMetadata({ storage: local, scope });
  metadata.activate("a");
  const appData = createAppData({
    metadata, storage: local, gifts: createGivenGiftStore(local), addressOf: (secret) => `addr-${secret}`,
    courierOf: (text) => (text === "unreadable" ? (() => { throw new Error("bad"); })() : `https://${text}.example`),
  });
  local.setItem("glass_couriers", JSON.stringify(["https://old.example", "https://recorded.example", "https://courier.example", "https://other-wallets.example"]));
  await metadata.bind().transact((view) => view.setItem("glass_requests", JSON.stringify([
    request("old"),
    request("unreadable", { courier: "https://recorded.example" }),
    // A courier this browser's list lacks (a blob from before requests' couriers were kept).
    request("absent"),
  ])));
  assert.deepEqual(decodeAppData(appData.encode(mine)).glass_couriers, ["https://courier.example", "https://old.example", "https://recorded.example", "https://absent.example"]);

  // Restored where the blob's list lacks the courier its request names: the
  // courier joins the list the wallet collects at.
  const fresh = storage();
  const freshMetadata = createWalletMetadata({ storage: fresh, scope });
  freshMetadata.activate("a");
  const restoring = createAppData({ metadata: freshMetadata, storage: fresh, gifts: createGivenGiftStore(fresh), addressOf: (secret) => `addr-${secret}`, courierOf: (text) => `https://${text}.example` });
  const blob = JSON.stringify({ v: 1, keys: { glass_requests: [request("absent")], glass_couriers: ["https://courier.example"] } });
  const { changed } = await freshMetadata.bind().transact((view) => restoring.merge(blob, view));
  assert.equal(changed, true);
  assert.deepEqual(JSON.parse(fresh.getItem("glass_couriers")), ["https://courier.example", "https://absent.example"]);
});

test("gifts whose only copy is the blob are never trimmed: the rest goes first, and a blob they cannot fit is not written", () => {
  const secret = (i) => i.toString(16).padStart(32, "0");
  // Records as the gift store keeps them, at their real size.
  const gift = (i) => ({ secret: secret(i), address: "a".repeat(64), created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "ready" });
  const carried = Array.from({ length: 100 }, (_, i) => gift(i));
  const keys = {
    glass_payees: Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`${"b".repeat(60)}${String(i).padStart(4, "0")}`, `label ${"x".repeat(40)}`])),
    glass_removed_gifts: Array.from({ length: 200 }, (_, i) => `${"c".repeat(60)}${String(i).padStart(4, "0")}`),
    glass_requests: Array.from({ length: 50 }, (_, i) => request(`r${i}`, { memo: "m".repeat(300) })),
    glass_given_gifts: Array.from({ length: 100 }, (_, i) => gift(1000 + i)),
  };
  const blob = encodeAppData(keys, carried);
  assert.ok(new TextEncoder().encode(blob).length <= APP_DATA_BUDGET);
  const kept = decodeAppData(blob).glass_given_gifts.map((g) => g.secret);
  for (const g of carried) assert.ok(kept.includes(g.secret), "every carried gift is kept");
  // Too many to fit even alone: nothing is written over the wallet's blob.
  assert.equal(encodeAppData(keys, Array.from({ length: 1000 }, (_, i) => gift(i))), null);
});

test("a gift is trimmed only after the labels and removal markers, and a trimmed gift is reported", () => {
  const gift = { secret: "0".repeat(32), address: "a".repeat(64), created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "ready" };
  const keys = {
    glass_payees: Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`${"b".repeat(60)}${String(i).padStart(4, "0")}`, `label ${"x".repeat(200)}`])),
    glass_removed_gifts: Array.from({ length: 200 }, (_, i) => `${"c".repeat(60)}${String(i).padStart(4, "0")}`),
    glass_given_gifts: [gift],
  };
  const omitted = { gifts: 0 };
  const blob = encodeAppData(keys, [], omitted);
  assert.ok(new TextEncoder().encode(blob).length <= APP_DATA_BUDGET);
  assert.deepEqual(decodeAppData(blob).glass_given_gifts, [gift], "the only gift stays; labels went first");
  assert.equal(omitted.gifts, 0);
  const many = Array.from({ length: 500 }, (_, i) => ({ ...gift, secret: i.toString(16).padStart(32, "0") }));
  encodeAppData({ glass_given_gifts: many }, [], omitted);
  assert.ok(omitted.gifts > 0, "gifts left out are counted");
});

test("a restored gift's status is in its record, written once", async () => {
  const a = browser();
  const gift = a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  a.gifts.advance(gift.id, "claimed");
  const blob = a.appData.encode(mine);
  const b = browser();
  // Status markers cannot be written: only the record goes in.
  b.gifts.advance = () => { throw new Error("storage full"); };
  await b.restore(blob);
  const [restored] = b.gifts.list();
  assert.equal(restored.status, "claimed");
  assert.equal(decodeAppData(b.appData.encode(mine)).glass_given_gifts[0].status, "claimed");
});

test("a gift held here takes the blob's status where it is further along, never an earlier one", async () => {
  const a = browser();
  const given = a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  a.gifts.advance(given.id, "claimed");
  const claimed = a.appData.encode(mine);
  const b = browser();
  const held = b.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 });
  b.gifts.advance(held.id, "ready");
  assert.equal(await b.restore(claimed), true);
  assert.equal(b.gifts.list()[0].status, "claimed");
  assert.equal(b.gifts.list().length, 1);
  assert.equal(decodeAppData(b.appData.encode(mine)).glass_given_gifts[0].status, "claimed");
  // An older blob saying ready does not move it back.
  const c = browser();
  c.gifts.advance(c.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z" }).id, "ready");
  assert.equal(await b.restore(c.appData.encode(mine)), false);
  assert.equal(b.gifts.list()[0].status, "claimed");
  // A status that cannot be written leaves the record as it was.
  const d = browser();
  d.gifts.advance(d.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z" }).id, "ready");
  d.gifts.advance = () => { throw new Error("storage full"); };
  await d.restore(claimed);
  assert.deepEqual(d.gifts.list().map((gift) => gift.status), ["ready"]);
});

test("a claimed status the record here could not take is carried into the next blob", async () => {
  const a = browser();
  a.gifts.advance(a.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 }).id, "claimed");
  const claimed = a.appData.encode(mine);
  const b = browser();
  b.gifts.advance(b.gifts.add({ secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100 }).id, "ready");
  b.gifts.advance = () => { throw new Error("storage full"); };
  const { unstored } = await b.metadata.bind().transact((view) => b.appData.merge(claimed, view));
  assert.deepEqual(unstored.map((gift) => [gift.secret, gift.status]), [[SECRET, "claimed"]]);
  const rows = decodeAppData(b.appData.encode(mine, unstored)).glass_given_gifts;
  assert.deepEqual(rows.map((gift) => [gift.secret, gift.status]), [[SECRET, "claimed"]], "one row, at the higher status");
});

test("claimed gifts are trimmed before unclaimed ones, and only unclaimed ones count as left out", () => {
  const gift = (i, status) => ({ secret: i.toString(16).padStart(32, "0"), address: "a".repeat(64), created: "2026-11-20T10:00:00.000Z", amount: 100_000, status });
  // Claimed gifts alone are past the budget; the unclaimed ones are newer and few.
  const claimed = Array.from({ length: 500 }, (_, i) => gift(i, "claimed"));
  const open = Array.from({ length: 5 }, (_, i) => gift(1000 + i, "ready"));
  const omitted = { gifts: 0 };
  const blob = encodeAppData({ glass_given_gifts: [...claimed, ...open] }, [], omitted);
  const kept = decodeAppData(blob).glass_given_gifts;
  for (const g of open) assert.ok(kept.some((row) => row.secret === g.secret), "every unclaimed gift stays");
  assert.ok(kept.length < claimed.length + open.length);
  assert.equal(omitted.gifts, 0, "claimed gifts left out are not a warning");
  encodeAppData({ glass_given_gifts: Array.from({ length: 500 }, (_, i) => gift(i, "ready")) }, [], omitted);
  assert.ok(omitted.gifts > 0);
});

test("a stored gift carrying a status its record could not take is not trimmed for size", async () => {
  const secret = (i) => i.toString(16).padStart(32, "0");
  const b = browser();
  const owned = { funded: new Set([`addr-${SECRET}`]), couriers: new Set() };
  // Claimed gifts past the budget, which go first when trimming.
  for (let i = 1; i <= 500; i++) {
    b.gifts.advance(b.gifts.add({ secret: secret(i), address: `addr-${i}`, created: "2026-11-19T10:00:00.000Z", amount: 100_000 }).id, "claimed");
    owned.funded.add(`addr-${i}`);
  }
  // The oldest-but-one of all: held here as ready, the backup says claimed, and the record could not take it.
  b.gifts.advance(b.gifts.add({ secret: SECRET, created: "2026-11-18T10:00:00.000Z", amount: 100 }).id, "ready");
  const carried = [{ secret: SECRET, created: "2026-11-18T10:00:00.000Z", amount: 100, status: "claimed" }];
  const rows = decodeAppData(b.appData.encode(owned, carried)).glass_given_gifts;
  assert.ok(rows.length < 501, "the budget trimmed claimed gifts");
  assert.deepEqual(rows.filter((gift) => gift.secret === SECRET).map((gift) => gift.status), ["claimed"]);
  // Once the record takes it, nothing is carried and the row is an ordinary one.
  const [held] = b.gifts.list().filter((gift) => gift.secret === SECRET);
  b.gifts.advance(held.id, "claimed");
  const omitted = { gifts: 0 };
  b.appData.encode(owned, carried, omitted);
  assert.equal(omitted.gifts, 0);
});
