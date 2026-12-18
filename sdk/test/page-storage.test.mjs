import assert from "node:assert/strict";
import test from "node:test";
import { ShieldedWallet } from "../dist/index.js";

// The page's localStorage, named as `options.storage` or not: one store.
// In a file of its own, since the first storage a process uses stays its own.
const network = { publisher: "http://publisher.invalid", chain: "local", uniqueness_window: 200, max_anchor_age: 100 };

// A stand-in for the module with every call, which records the storage it is given.
const given = [];
const prototype = new Proxy({}, { get: () => () => {} });
const GlassWallet = new Proxy(function GlassWallet() {}, {
  get: (target, key) => (key === "prototype" ? prototype : key === "test_mock_proofs" ? () => true : key === "use_storage" ? (storage) => void given.push(storage) : () => false),
});
const module = { GlassWallet };

// A call made as from a page of `origin`, with Web Locks and a localStorage
// of its own; the checks it is asked about run before its first await.
function page(origin, call) {
  const process = globalThis.process;
  const navigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  globalThis.location = { href: `${origin}/shop/`, origin };
  globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
  Object.defineProperty(globalThis, "navigator", { value: { locks: { request: () => assert.fail("no lock is taken here") } }, configurable: true });
  globalThis.process = undefined;
  try {
    return call();
  } finally {
    globalThis.process = process;
    if (navigator) Object.defineProperty(globalThis, "navigator", navigator);
    else delete globalThis.navigator;
    delete globalThis.location;
    delete globalThis.localStorage;
  }
}

test("the page's localStorage named as the storage is the default one", async () => {
  const source = "https://wallet.example/sdk/";
  // On the wallet app's origin it is the app's wallet, however it is named.
  await assert.rejects(
    page("https://wallet.example", () => ShieldedWallet.exists({ module, network, source, storage: globalThis.localStorage })),
    /the unnamed wallet of this origin's localStorage is the wallet app's/,
  );
  assert.deepEqual(given, []);
  // Elsewhere it is used as the default store: the module is given none of its own.
  assert.equal(await page("https://shop.example", () => ShieldedWallet.exists({ module, network, source, storage: globalThis.localStorage })), false);
  assert.deepEqual(given, [undefined]);
  // And both spellings are one storage, which another is not.
  assert.equal(await page("https://shop.example", () => ShieldedWallet.exists({ module, network, source })), false);
  const other = { getItem: () => null, setItem() {}, removeItem() {} };
  await assert.rejects(
    page("https://shop.example", () => ShieldedWallet.exists({ module, network, source, storage: other })),
    /already keeps its wallet in another storage/,
  );
});

test("a null storage is the default one, and what is no storage is refused before anything is loaded", async () => {
  const source = "https://wallet.example/sdk/";
  const before = given.length;
  // As the module takes it: the page's localStorage, refused on the app's origin as that is.
  await assert.rejects(
    page("https://wallet.example", () => ShieldedWallet.exists({ module, network, source, storage: null })),
    /the unnamed wallet of this origin's localStorage is the wallet app's/,
  );
  assert.equal(given.length, before);
  // Elsewhere the default store, one storage with it.
  assert.equal(await page("https://shop.example", () => ShieldedWallet.exists({ module, network, source, storage: null })), false);
  assert.deepEqual(given.slice(before), [undefined]);
  for (const storage of [false, 0, "", "localStorage", {}, { getItem() {}, setItem() {} }, { getItem() {}, setItem() {}, removeItem: true }]) {
    await assert.rejects(
      page("https://shop.example", () => ShieldedWallet.exists({ module, network, source, storage })),
      { name: "TypeError", message: /options\.storage is a storage with getItem, setItem and removeItem/ },
    );
  }
  assert.equal(given.length, before + 1);
});
