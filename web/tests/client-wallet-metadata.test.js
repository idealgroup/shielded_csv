import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { createWalletMetadata } from "../client/src/wallet-metadata.js";

const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8"), { loader: "js", format: "cjs" }).code;
const KEYFILE = "glass_wallet_keyfile";
const ownerA = "a".repeat(64);
const ownerB = "b".repeat(64);
const ownerC = "c".repeat(64);
const scope = ["local", "publisher", "validator", "l1"];

function harness({ stored = true, sharedValues = null, currentOwner = ownerA } = {}) {
  let tail = Promise.resolve();
  let holding = false;
  const runLocked = (body) => {
    const pending = tail.then(async () => {
      holding = true;
      try { return await body(); }
      finally { holding = false; }
    });
    tail = pending.catch(() => {});
    return pending;
  };
  const metadataWrites = [];
  let current = currentOwner;
  let request = 0;
  let registryWritesBlocked = false;
  let registryReadsBlocked = false;
  const locks = [];
  const values = sharedValues ?? new Map(stored ? [[KEYFILE, "fixture-keyfile-a"]] : []);
  const session = new Map();
  const storage = {
    get length() { return values.size; },
    key: index => [...values.keys()][index] ?? null,
    getItem(key) {
      if (registryReadsBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new Error("Registry reads blocked");
      return values.get(key) ?? null;
    },
    setItem(key, value) {
      if (registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new DOMException("Wallet registry is full", "QuotaExceededError");
      if (key.startsWith("glass_wallet_metadata:v1:")) metadataWrites.push({ key, holding });
      values.set(key, String(value));
    },
    removeItem: key => values.delete(key),
  };
  let manager;
  const observed = [];
  const instance = (identity) => ({
    identity: () => identity,
    set_clock() {
      assert.equal(manager.identity, identity, "metadata must bind before wallet callbacks can run");
      observed.push(identity);
    },
    subscribe() {}, free() {}, back_up: async () => {}, balance: () => 5,
    new_request: async () => `fixture-request-${++request}`,
    reopen: async () => instance(current),
  });
  const GlassWallet = {
    exists: () => values.has(KEYFILE),
    stored_mnemonic: () => "fixture words",
    open: async () => instance(current),
    create: async () => { storage.setItem(KEYFILE, "fixture-created-keyfile"); return { wallet: instance(current), mnemonic: "fixture words" }; },
    clear_keyfile: () => storage.removeItem(KEYFILE),
    import_keyfile() { current = ownerB; storage.setItem(KEYFILE, "fixture-restored-keyfile"); },
    with_courier: (network, value) => value,
  };
  const context = {
    module: { exports: {} }, URL, Date, Math, JSON, Promise, Uint8Array,
    location: { origin: "https://wallet.test", hostname: "wallet.test" },
    document: { visibilityState: "hidden", getElementById: () => ({ textContent: JSON.stringify({ chain: "local", publisher_key: "publisher", validator: "validator", sequencing: "l1" }) }) },
    localStorage: storage,
    sessionStorage: { getItem: key => session.get(key) ?? null, setItem: (key, value) => session.set(key, value), removeItem: key => session.delete(key) },
    navigator: { locks: { request(name, body) { locks.push(name); return runLocked(body); } } }, addEventListener() {}, setTimeout: () => 1, clearTimeout() {},
    indexedDB: { open() {
      const pending = { error: new Error("fixture has no IndexedDB") };
      queueMicrotask(() => pending.onerror());
      return pending;
    } },
    require(name) {
      if (name === "../pkg/glass_wallet.js") return { __esModule: true, default: async () => {}, GlassWallet };
      if (name.endsWith(".wasm")) return { __esModule: true, default: "/fixture.wasm" };
      if (name === "./demo.js") return { startingBalance: () => 0 };
      if (name === "./metrics.js") return { milestone() {} };
      if (name === "./publication-retry.js") return { createPublicationRetries: () => ({}) };
      if (name === "./gift-claims.js") return { createGiftClaims: () => ({}), isGiftSecret: () => false };
      if (name === "./wallet-metadata.js") return { createWalletMetadata(options) { manager = createWalletMetadata(options); return manager; } };
      if (name === "./wallet-driver.js") return { createWalletDriver({ locked, getWallet }) {
        return { serialized: fn => locked(fn), requireWallet: () => getWallet(), cycle: async () => {} };
      } };
      return require(name);
    },
  };
  vm.runInNewContext(code, context);
  return {
    adapter: context.module.exports, observed, storage, values, locks, metadataWrites, runLocked,
    blockRegistryWrites(blocked) { registryWritesBlocked = blocked; },
    blockRegistryReads(blocked) { registryReadsBlocked = blocked; },
    replaceInAnotherTab(identity) { current = identity; storage.setItem(KEYFILE, `fixture-keyfile-${identity[0]}`); },
  };
}

test("client adapter binds metadata to the public identity on open, restore and automatic reopen", async () => {
  const app = harness();
  const { adapter } = app;
  await adapter.unlockStored();
  assert.equal(adapter.metadata.identity, ownerA);
  await adapter.metadata.bind().transact(view => view.setItem("glass_requests", JSON.stringify([{ request: "wallet-a" }])));
  const oldView = adapter.metadata.bind();
  await adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) });
  assert.equal(adapter.metadata.identity, ownerB);
  assert.equal(adapter.metadata.getItem("glass_requests"), null);
  assert.throws(() => oldView.setItem("glass_requests", "stale update"), /wallet|metadata/i);
  await adapter.metadata.bind().transact(view => view.setItem("glass_requests", JSON.stringify([{ request: "wallet-b" }])));
  app.replaceInAnotherTab(ownerC);
  await adapter.getBalance();
  assert.equal(adapter.metadata.identity, ownerC);
  assert.equal(adapter.metadata.getItem("glass_requests"), null);
  assert.ok(app.observed.includes(ownerA));
  assert.ok(app.observed.includes(ownerB));
  assert.ok(app.observed.includes(ownerC));
});

test("client adapter activates the new wallet's metadata before issuing requests", async () => {
  const { adapter } = harness({ stored: false });
  await adapter.createWallet({ mint: false });
  assert.equal(adapter.metadata.identity, ownerA);
  assert.equal(adapter.metadata.getItem("glass_contact_card"), null);
});

test("metadata cleanup reloads a reopened wallet before retrying an unsaved retirement", async () => {
  const app = harness();
  const { adapter } = app;
  await adapter.unlockStored();
  await adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["old-a"]'));
  app.blockRegistryWrites(true);
  app.replaceInAnotherTab(ownerB);
  await adapter.getBalance();
  const failed = await adapter.cleanupMetadata();
  assert.ok(failed.failures.some(error => error.name === "QuotaExceededError"));
  // Another tab reopened A while no retirement marker could be saved.
  const fresh = createWalletMetadata({ storage: app.storage, scope }); fresh.activate(ownerA);
  fresh.setItem("glass_requests", '["fresh-a"]'); fresh.setItem("glass_contact_card", "fresh-card");
  app.replaceInAnotherTab(ownerA);
  app.blockRegistryWrites(false);
  const locksBefore = app.locks.length;
  const recovered = await adapter.cleanupMetadata();
  assert.equal(recovered.failures.length, 0);
  assert.equal(app.locks.length, locksBefore + 1);
  assert.equal(app.locks.at(-1), "glass-wallet");
  assert.equal(adapter.metadata.identity, ownerA);
  assert.equal(adapter.metadata.getItem("glass_requests"), '["fresh-a"]');
  assert.equal(adapter.metadata.getItem("glass_contact_card"), "fresh-card");
  assert.equal((await adapter.cleanupMetadata()).failures.length, 0);
  assert.equal(fresh.getItem("glass_requests"), '["fresh-a"]');
});

test("cleanup survives a page reload when recording the replacement failed", async () => {
  const first = harness();
  await first.adapter.unlockStored();
  await first.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["old-a"]'));
  await first.adapter.metadata.bind().transact(view => view.setItem("glass_contact_card", '"old-card"'));
  const oldKeys = [...first.values.keys()].filter(key => key.includes(ownerA) && !key.includes(":registry:"));
  first.blockRegistryWrites(true);
  first.replaceInAnotherTab(ownerB);
  await first.adapter.getBalance();
  await assert.rejects(first.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["current-b"]')),
    /changed|activation/, "failed registration must block metadata mutation");
  assert.ok((await first.adapter.cleanupMetadata()).failures.length);
  assert.ok(oldKeys.every(key => first.values.has(key)));
  // The keyfile replacement persisted although its metadata transition did
  // not. Reopening must recover using only the surviving durable record.
  const reloaded = harness({ sharedValues: first.values, currentOwner: ownerB });
  await reloaded.adapter.unlockStored();
  assert.equal((await reloaded.adapter.cleanupMetadata()).failures.length, 0);
  assert.ok(oldKeys.every(key => !first.values.has(key)));
  await reloaded.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["new-b"]'));
  assert.equal(reloaded.adapter.metadata.getItem("glass_requests"), '["new-b"]');
});

test("ordinary SDK calls adopt a restored identity's new generation even when its keyfile bytes match", async () => {
  const app = harness();
  const { adapter } = app;
  await adapter.unlockStored();
  const originalKeyfile = app.storage.getItem(KEYFILE);
  const staleView = adapter.metadata.bind();
  const before = adapter.metadata.revision;
  const other = createWalletMetadata({ storage: app.storage, scope });
  other.activate(ownerA);
  app.replaceInAnotherTab(ownerB); other.activate(ownerB);
  app.replaceInAnotherTab(ownerA); other.activate(ownerA);
  other.setItem("glass_requests", '["restored-a"]');
  assert.equal(app.storage.getItem(KEYFILE), originalKeyfile, "the old tab does not need to reopen its unchanged keyfile");
  assert.throws(() => adapter.metadata.getItem("glass_requests"), /changed|activation/);
  await adapter.getBalance();
  assert.ok(adapter.metadata.revision > before, "the new metadata generation must still be adopted");
  assert.equal(adapter.metadata.getItem("glass_requests"), '["restored-a"]');
  await adapter.metadata.bind().transact(view => view.setItem("glass_dismissed", '["new-dismissal"]'));
  assert.throws(() => staleView.setItem("glass_requests", '["stale-a"]'), /changed/i);
});


test("an ordinary SDK call recovers failed metadata activation without a keyfile change", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  await app.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["old-a"]'));
  app.blockRegistryReads(true);
  app.replaceInAnotherTab(ownerB);
  await app.adapter.getBalance();
  assert.throws(() => app.adapter.metadata.getItem("glass_requests"));
  app.blockRegistryReads(false);
  await app.adapter.getBalance();
  assert.equal(app.adapter.metadata.getItem("glass_requests"), null);
  await app.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["new-b"]'));
  assert.equal(app.adapter.metadata.getItem("glass_requests"), '["new-b"]');
});


test("metadata read/modify/write uses the wallet lock and merges consecutive updates", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const before = app.locks.length;
  const bound = app.adapter.metadata.bind();
  assert.throws(() => bound.setItem("glass_requests", "[]"), /transaction/);
  await Promise.all(["first", "second"].map(request => bound.transact(view => {
    const saved = JSON.parse(view.getItem("glass_requests") ?? "[]");
    view.setItem("glass_requests", JSON.stringify([...saved, request]));
  })));
  assert.equal(app.locks.length, before + 2);
  assert.deepEqual(JSON.parse(bound.getItem("glass_requests")), ["first", "second"]);
  assert.ok(app.metadataWrites.length > 0);
  assert.ok(app.metadataWrites.every(write => write.holding), "registry and payload writes share the SDK lock");
});

for (const restored of [false, true]) {
  test(`a metadata save waiting behind another tab cannot ${restored ? "overwrite a restored wallet" : "recreate a retired wallet"}`, async () => {
    const app = harness();
    await app.adapter.unlockStored();
    const stale = app.adapter.metadata.bind();
    await stale.transact(view => view.setItem("glass_requests", '["old-a"]'));
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    // This models a second tab already holding the same Web Lock while the
    // first tab schedules a read/modify/write with its old wallet binding.
    const replacing = app.runLocked(async () => {
      await gate;
      const other = createWalletMetadata({ storage: app.storage, scope });
      app.replaceInAnotherTab(ownerB); other.activate(ownerB);
      if (restored) {
        app.replaceInAnotherTab(ownerA); other.activate(ownerA);
        other.setItem("glass_requests", '["fresh-a"]');
      }
    });
    let applied = false;
    const saving = stale.transact(view => {
      applied = true;
      view.setItem("glass_requests", '["stale-write"]');
    });
    release();
    await replacing;
    await assert.rejects(saving, /changed|activation/);
    assert.equal(applied, false, "stale mutation never reaches its read/modify/write callback");
    assert.equal(app.adapter.metadata.getItem("glass_requests"), restored ? '["fresh-a"]' : null);
    if (!restored) assert.ok([...app.values.keys()].every(key => !key.includes(ownerA)));
  });
}
