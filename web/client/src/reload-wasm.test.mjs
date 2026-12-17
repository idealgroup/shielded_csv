import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// Exercise the compiled automatic-reload API, not a JavaScript wallet double.
// Courier bodies remain opaque encrypted bytes; the test observes uploads only.
test("WASM automatic reload preserves backup state while fresh opens and real changes upload", async () => {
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
  let uploads = 0;
  globalThis.fetch = async (request) => {
    assert.ok(request.url.startsWith("http://backup.invalid/backup/"), "unexpected courier endpoint");
    let response;
    if (request.method === "PUT") {
      const body = new Uint8Array(await request.arrayBuffer());
      // The courier framing is the previous hash and signature, then ciphertext.
      assert.ok(body.length > 96);
      held = body.slice(96);
      uploads++;
      response = new Response(null, { status: 204 });
    } else {
      assert.equal(request.method, "GET");
      response = held ? new Response(held) : new Response(null, { status: 404 });
    }
    Object.defineProperty(response, "url", { value: request.url });
    return response;
  };
  const wallets = [];
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
    const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", backup: "http://backup.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
    const made = await ShieldedCsvWallet.create(network);
    const original = made.wallet;
    wallets.push(original);
    await original.back_up();
    assert.equal(uploads, 1);

    const automatic = await original.reopen();
    wallets.push(automatic);
    await automatic.back_up();
    assert.equal(uploads, 1, "automatic reload must retain the already-uploaded session state");

    const fresh = await ShieldedCsvWallet.open(network);
    wallets.push(fresh);
    await fresh.back_up();
    assert.equal(uploads, 2, "a fresh session keeps the ordinary once-per-open backup");

    // A different tab issues an address and saves before this tab reloads.
    await fresh.new_request();
    const changed = await automatic.reopen();
    wallets.push(changed);
    await changed.back_up();
    assert.equal(uploads, 3, "real shared-wallet changes must still make a backup due");

    // An automatic reload must also retain this instance's outstanding save.
    await changed.new_request();
    const pending = await changed.reopen();
    wallets.push(pending);
    await pending.back_up();
    assert.equal(uploads, 4, "a reload cannot erase a pending backup obligation");
  } finally {
    for (const wallet of wallets) wallet.free();
    globalThis.setTimeout = nativeTimeout;
  }
});
