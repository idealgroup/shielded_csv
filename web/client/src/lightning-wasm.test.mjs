import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

const network = {
  publisher: "http://publisher.invalid", courier: "https://courier.invalid", withdraw: "http://bridge.invalid", chain: "local",
  publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100,
};

function installStorage() {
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
  return saved;
}

// The compiled wallet's Lightning lookups wait on the payout service with
// nothing of the wallet held, so a wallet replaced meanwhile (another tab's
// restore, a reload of a newer keyfile) can be freed while one is out: the
// lookup's promise owns what it needs, and its late answer touches nothing
// of the wallet freed.
test("WASM Lightning lookups: the wallet can be freed while one is out, and its late answer is harmless", async () => {
  installStorage();
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  // The payout service answers only when the test lets it.
  const answers = [];
  const asked = [];
  globalThis.fetch = async (request) => {
    const url = new URL(request.url);
    // The bridge at `withdraw` names the payout service, and answers at once.
    if (url.origin === "http://bridge.invalid") {
      assert.equal(url.pathname, "/status");
      const response = new Response(
        JSON.stringify({ bridge: network.publisher_key, lightning: "http://payout.invalid", depth: 1, scripts: ["p2wpkh"], min_value: 1000 }),
        { headers: { "content-type": "application/json" } },
      );
      Object.defineProperty(response, "url", { value: request.url });
      return response;
    }
    assert.equal(url.origin, "http://payout.invalid", "unexpected network request");
    asked.push(url.pathname);
    const answer = Promise.withResolvers();
    answers.push(answer);
    const response = await answer.promise;
    Object.defineProperty(response, "url", { value: request.url });
    return response;
  };
  let wallet;
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
    wallet = (await ShieldedCsvWallet.create(network)).wallet;
    const address = wallet.lightning_address("bob@pay.test");
    const terms = wallet.lightning_terms();
    // The statuses ask nothing here (no payment is open), but return a
    // promise all the same.
    const statuses = wallet.lightning_statuses();
    assert.ok(address instanceof Promise && terms instanceof Promise && statuses instanceof Promise);
    while (answers.length < 2) await new Promise((resolve) => nativeTimeout(resolve, 1));
    assert.deepEqual([...asked].sort(), ["/address/bob@pay.test", "/status"]);
    // Freed, as a replaced wallet is, while both lookups are out.
    const freed = wallet;
    wallet = null;
    assert.doesNotThrow(() => freed.free());
    // The late answers settle the lookups, from what their promises own.
    // The address takes up to the most a u64 of millisatoshis holds, past
    // what a JS number does exactly: its limits come as exact strings.
    answers[asked.indexOf("/address/bob@pay.test")].resolve(new Response(
      '{"address":"bob@pay.test","min_msat":1000,"max_msat":18446744073709551615,"metadata":"[]"}',
      { headers: { "content-type": "application/json" } },
    ));
    answers[asked.indexOf("/status")].resolve(new Response("down", { status: 503 }));
    assert.deepEqual(await address, { address: "bob@pay.test", min_msat: "1000", max_msat: "18446744073709551615", metadata: "[]" });
    await assert.rejects(terms);
    assert.deepEqual(await statuses, []);
    await new Promise((resolve) => nativeTimeout(resolve, 10));
    assert.deepEqual(unhandled, []);
  } finally {
    globalThis.setTimeout = nativeTimeout;
    process.off("unhandledRejection", onUnhandled);
    wallet?.free();
  }
});

test("WASM Lightning refresh preserves a removed, restored, or newer stored wallet", async () => {
  const saved = installStorage();
  const stored = () => saved.get("shielded_csv_wallet_keyfile");
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const other = (await ShieldedCsvWallet.create(network)).wallet;
  const replacement = other.export_keyfile();
  other.free();
  ShieldedCsvWallet.clear_keyfile();

  const original = (await ShieldedCsvWallet.create(network)).wallet;
  const backup = original.export_keyfile();
  original.free();
  for (const change of ["free and replace", "replace", "restore same wallet", "remove"]) {
    ShieldedCsvWallet.import_keyfile(network, backup, true);
    const wallet = await ShieldedCsvWallet.open(network);
    const refresh = wallet.lightning_payments(true);
    if (change === "free and replace") wallet.free();
    if (change === "remove") ShieldedCsvWallet.clear_keyfile();
    else ShieldedCsvWallet.import_keyfile(network, change === "restore same wallet" ? backup : replacement, true);
    const expected = stored();
    assert.deepEqual(await refresh, []);
    assert.ok(stored() === expected, change);
    if (change !== "free and replace") wallet.free();
  }

  // Another live handle of the same instance advances its keyfile. The
  // original handle can still read its history, but cannot save over it.
  ShieldedCsvWallet.import_keyfile(network, backup, true);
  const wallet = await ShieldedCsvWallet.open(network);
  const newer = await ShieldedCsvWallet.open(network);
  await newer.new_address();
  const expected = stored();
  assert.deepEqual(await wallet.lightning_payments(true), []);
  assert.ok(stored() === expected, "preserve the newer address");
  newer.free();
  wallet.free();
});

// The split refresh (`lightning_statuses`, then `apply_lightning_statuses`)
// writes under the same rule as the combined one: a handle opened before a
// restore, a removal, or another handle's save applies nothing, an empty
// batch included, and returns the payments as it holds them.
test("WASM Lightning split refresh preserves a removed, restored, or newer stored wallet", async () => {
  const saved = installStorage();
  const stored = () => saved.get("shielded_csv_wallet_keyfile");
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const other = (await ShieldedCsvWallet.create(network)).wallet;
  const replacement = other.export_keyfile();
  other.free();
  ShieldedCsvWallet.clear_keyfile();

  const original = (await ShieldedCsvWallet.create(network)).wallet;
  const backup = original.export_keyfile();
  original.free();
  for (const change of ["replace", "restore same wallet", "remove"]) {
    ShieldedCsvWallet.import_keyfile(network, backup, true);
    const wallet = await ShieldedCsvWallet.open(network);
    const statuses = await wallet.lightning_statuses();
    if (change === "remove") ShieldedCsvWallet.clear_keyfile();
    else ShieldedCsvWallet.import_keyfile(network, change === "restore same wallet" ? backup : replacement, true);
    const expected = stored();
    assert.deepEqual(await wallet.apply_lightning_statuses(statuses), []);
    assert.ok(stored() === expected, change);
    wallet.free();
  }

  ShieldedCsvWallet.import_keyfile(network, backup, true);
  const wallet = await ShieldedCsvWallet.open(network);
  const newer = await ShieldedCsvWallet.open(network);
  const statuses = await wallet.lightning_statuses();
  await newer.new_address();
  const expected = stored();
  assert.deepEqual(await wallet.apply_lightning_statuses(statuses), []);
  assert.ok(stored() === expected, "preserve the newer address");
  newer.free();
  wallet.free();
});
