import assert from "node:assert/strict";
import test from "node:test";
import { ShieldedWallet } from "../dist/index.js";
import { glue, network, wasm } from "./source.mjs";

// The wallet module itself, run in this process, over storages of the test's own.
const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
await module.default({ module_or_path: wasm });

class Store {
  entries = new Map();
  getItem(key) {
    return this.entries.has(key) ? this.entries.get(key) : null;
  }
  setItem(key, value) {
    this.entries.set(key, String(value));
  }
  removeItem(key) {
    this.entries.delete(key);
  }
}

const STORE_LOCK = "shielded-csv-wallet-sdk:storage!";
// A page keeps one storage: the tests of this file share it, each under a name of its own.
const page = new Store();

test("initialize decides open or restore under the locks, so a wallet replaced meanwhile is not opened as the one asked", async (t) => {
  const locks = globalThis.navigator?.locks;
  if (!locks) return t.skip("no Web Locks in this Node");
  // The page's storage keeps wallet A under "x"; another storage has wallet B, also under "x".
  const options = { module, network, storage: page, name: "x", sync: false };
  const a = await ShieldedWallet.initialize({ options });
  const identityA = await a.wallet.getIdentity();
  await a.wallet.cleanup();
  const other = new Store();
  module.ShieldedCsvWallet.use_storage(other);
  const b = await module.ShieldedCsvWallet.create(network, "x");
  const identityB = b.identity;
  b.wallet.free?.();
  module.ShieldedCsvWallet.use_storage(page);
  assert.notEqual(identityA, identityB);

  // Another tab holds the storage while initialize, given A's words, starts.
  let letGo;
  const held = new Promise((resolve) => {
    locks.request(STORE_LOCK, () => {
      resolve();
      return new Promise((release) => (letGo = release));
    });
  });
  await held;
  const started = ShieldedWallet.initialize({ mnemonicOrSeed: a.mnemonic, options });
  // Whatever it opens, closed again, and its outcome kept: an identity or an error.
  const settled = started.then(
    async ({ wallet }) => {
      const identity = await wallet.getIdentity();
      await wallet.cleanup();
      return identity;
    },
    (error) => error,
  );
  let outcome;
  try {
    // Once it waits for the storage, the other tab replaces A with B under "x", and lets go.
    const until = Date.now() + 5000;
    while (!(await locks.query()).pending.some((lock) => lock.name === STORE_LOCK)) {
      if (Date.now() > until) assert.fail("initialize did not ask for the storage's lock within 5 s");
      await new Promise((r) => setTimeout(r, 5));
    }
    // (This test runs first: the storage holds only A.)
    page.entries.clear();
    for (const [key, value] of other.entries) page.entries.set(key, value);
  } finally {
    // Let go of on every path, so initialize is never left waiting.
    letGo();
    outcome = await settled;
  }
  // Never B in A's place: A's words find another wallet stored and go to
  // restore, which this network (no courier) refuses; B stays as it was.
  assert.notEqual(outcome, identityB);
  assert.ok(outcome instanceof Error, `initialize returned ${outcome}`);
  for (const [key, value] of other.entries) assert.equal(page.getItem(key), value);
});

test("initialize with the stored wallet's words opens it, and refuses a keyfile it cannot read", async () => {
  const options = { module, network, storage: page, name: "y", sync: false };
  const made = await ShieldedWallet.initialize({ options });
  const identity = await made.wallet.getIdentity();
  await made.wallet.cleanup();
  const again = await ShieldedWallet.initialize({ mnemonicOrSeed: ` ${made.mnemonic.replaceAll(" ", "  ")} `, options });
  assert.equal(again.mnemonic, undefined);
  assert.equal(await again.wallet.getIdentity(), identity);
  await again.wallet.cleanup();
  page.setItem("shielded_csv_wallet_keyfile_y", "ff00");
  await assert.rejects(ShieldedWallet.initialize({ mnemonicOrSeed: made.mnemonic, options }), /a keyfile this version cannot read/);
});
