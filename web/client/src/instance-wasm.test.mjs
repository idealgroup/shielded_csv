import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// The compiled wallet's instance: what the browser binds every view to. The
// same keyfile reopened keeps it; a restore from the words, or an import of
// a keyfile (the very file stored here too), is another copy of the wallet,
// of the same seed and identity, with a fresh one.
test("WASM instance: kept by reopen and open, fresh after a restore or an import", async () => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  const saved = new Map();
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  let held;
  globalThis.fetch = async (request) => {
    assert.ok(request.url.startsWith("http://backup.invalid/backup/"), "unexpected courier endpoint");
    let response;
    if (request.method === "PUT") {
      held = new Uint8Array(await request.arrayBuffer()).slice(96);
      response = new Response(null, { status: 204 });
    } else {
      response = held ? new Response(held) : new Response(null, { status: 404 });
    }
    Object.defineProperty(response, "url", { value: request.url });
    return response;
  };
  const wallets = [];
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
    const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", backup: "http://backup.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
    const original = (await ShieldedCsvWallet.create(network)).wallet;
    wallets.push(original);
    const identity = original.identity();
    const instance = original.instance();
    assert.match(instance, /^[0-9a-f]{32}$/);
    await original.back_up();
    const words = original.mnemonic();

    const reopened = await original.reopen();
    wallets.push(reopened);
    assert.equal(reopened.instance(), instance, "a reload of the keyfile keeps it");
    await reopened.new_request();
    const opened = await ShieldedCsvWallet.open(network);
    wallets.push(opened);
    assert.equal(opened.instance(), instance, "so does another tab's open, after a save");

    const file = Uint8Array.from(Buffer.from(saved.get("shielded_csv_wallet_keyfile"), "hex"));
    const checked = ShieldedCsvWallet.checked_keyfile(network, file, true);
    assert.notEqual(checked, saved.get("shielded_csv_wallet_keyfile"), "an import is re-encoded");
    ShieldedCsvWallet.import_keyfile(network, file, true);
    const imported = await ShieldedCsvWallet.open(network);
    wallets.push(imported);
    assert.equal(imported.identity(), identity);
    assert.notEqual(imported.instance(), instance, "the same file imported is another copy");

    await ShieldedCsvWallet.restore(network, words, true);
    const restored = await ShieldedCsvWallet.open(network);
    wallets.push(restored);
    assert.equal(restored.identity(), identity);
    assert.notEqual(restored.instance(), instance, "a restore from the words is another copy");
    assert.notEqual(restored.instance(), imported.instance());
  } finally {
    for (const wallet of wallets) wallet.free();
    globalThis.setTimeout = nativeTimeout;
  }
});
