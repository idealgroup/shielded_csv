import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// Exercise the compiled storage option where there is no page: no Window
// and no localStorage are defined here, as in Node.js or a worker.
test("WASM keeps the keyfile in the storage its host gives", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  assert.throws(() => GlassWallet.exists(), /localStorage is not available/);

  // A storage that cannot save refuses the wallet rather than losing it.
  GlassWallet.use_storage({
    getItem: () => null,
    setItem: () => { throw new Error("disk full"); },
    removeItem: () => {},
  });
  await assert.rejects(GlassWallet.create(network), /disk full/);

  // So does one that would save later: nothing tells whether it did.
  assert.throws(() => GlassWallet.use_storage({ getItem: () => null }), /setItem/);
  GlassWallet.use_storage({ getItem: () => null, setItem: async () => {}, removeItem: () => {} });
  await assert.rejects(GlassWallet.create(network), /setItem returned a promise/);
  GlassWallet.use_storage({ getItem: async () => null, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => GlassWallet.exists(), /getItem must return a string or null/);

  const saved = new Map();
  GlassWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  });
  assert.equal(GlassWallet.exists(), false);
  const made = await GlassWallet.create(network);
  assert.deepEqual([...saved.keys()], ["glass_wallet_keyfile"]);
  assert.equal(GlassWallet.exists(), true);
  const opened = await GlassWallet.open(network);
  try {
    assert.equal(opened.identity(), made.identity);
  } finally {
    opened.free();
    made.wallet.free();
  }
  GlassWallet.clear_keyfile();
  assert.equal(saved.size, 0);

  GlassWallet.use_storage(undefined);
  assert.throws(() => GlassWallet.exists(), /localStorage is not available/);
});

test("WASM keeps an open wallet in the storage it was opened in", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const store = () => {
    const saved = new Map();
    return { saved, getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) };
  };
  const [first, second] = [store(), store()];
  GlassWallet.use_storage(first);
  const a = (await GlassWallet.create(network)).wallet;
  GlassWallet.use_storage(second);
  const b = (await GlassWallet.create(network)).wallet;
  try {
    const before = second.saved.get("glass_wallet_keyfile");
    // A save of the first wallet, made while the second's storage is named.
    await a.new_request();
    assert.equal(second.saved.get("glass_wallet_keyfile"), before, "the other wallet's keyfile is untouched");
    assert.notEqual(first.saved.get("glass_wallet_keyfile"), before);
    const reopened = await a.reopen();
    try {
      assert.equal(reopened.identity(), a.identity());
      assert.notEqual(reopened.identity(), b.identity());
    } finally {
      reopened.free();
    }
  } finally {
    a.free();
    b.free();
    GlassWallet.use_storage(undefined);
  }
});
