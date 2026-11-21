import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { createWalletMetadata, HOST_INVITE_KEY, TIP_BATCH_KEY } from "../client/src/wallet-metadata.js";

const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8"), { loader: "js", format: "cjs" }).code;
const KEYFILE = "glass_wallet_keyfile";
// The install marker the adapter keeps beside the keyfile (client-wallet.js).
const INSTALL = "glass_keyfile_install";
const ownerA = "a".repeat(64);
const ownerB = "b".repeat(64);
const ownerC = "c".repeat(64);
const scope = ["local", "publisher", "validator", "l1"];
const fixtureWalletStates = new WeakMap();

// The names service's calls a fixture wallet answers, each recorded with
// the identity of the wallet asked (`nameCalls`).
const NAME_CALLS = ["names_status", "resolve_handle", "forget_handle", "tips", "refresh_tips", "take_back", "name_login_url", "register_name", "name_account", "top_up_bundles", "recover_issued", "waiting_tips", "claim_tips", "collect_payouts", "collect_owed", "tip"];

// A fake IndexedDB over `records`, a Map shared by the tabs of one browser:
// each request completes its transaction in a microtask.
function fakeIndexedDB(records) {
  const complete = (tx, run) => {
    const request = {};
    queueMicrotask(() => { request.result = run(); tx.oncomplete(); });
    return request;
  };
  const db = { transaction() {
    const tx = {};
    tx.objectStore = () => ({
      get: key => complete(tx, () => structuredClone(records.get(key))),
      put: (value, key) => complete(tx, () => { records.set(key, structuredClone(value)); }),
      delete: key => complete(tx, () => { records.delete(key); }),
    });
    return tx;
  } };
  return { open() {
    const request = {};
    queueMicrotask(() => { request.result = db; request.onsuccess(); });
    return request;
  } };
}

// `driver`: "real" runs the app's own wallet driver (wallet-driver.js), as
// tips need, over the fixture's lock; otherwise a stand-in runs each call.
// Another tab of the same browser is a harness given the first one's
// `values` (its localStorage), `lock` (the Web Lock both take) and, where
// the test has one, `idb` (the records of a shared fake IndexedDB; none:
// IndexedDB fails to open, as in a browser that refuses it).
function harness({ stored = true, sharedValues = null, currentOwner = ownerA, courier = null, chosenCourier = null, driver = null, lock: sharedLock = null, idb = null, names = null, nameAnswers = {} } = {}) {
  const lock = sharedLock ?? { tail: Promise.resolve(), holding: false };
  const runLocked = (body) => {
    const pending = lock.tail.then(async () => {
      lock.holding = true;
      try { return await body(); }
      finally { lock.holding = false; }
    });
    lock.tail = pending.catch(() => {});
    return pending;
  };
  const metadataWrites = [];
  let current = currentOwner;
  let registryWritesBlocked = false;
  let registryReadsBlocked = false;
  let claimReadsBlocked = false, claimWritesBlocked = false, requestFailure = null;
  let restoreWritesBlocked = false, couriersWritesBlocked = false, couriersReadsBlocked = false;
  // The identities the next keyfile imports restore, in turn (default B);
  // whether the next names call also saves a revision of the keyfile.
  const imports = [];
  let reviseNext = false;
  const locks = [];
  const courierCalls = [];
  const nameCalls = [];
  const values = sharedValues ?? new Map(stored ? [[KEYFILE, "fixture-keyfile-a"]] : []);
  if (!fixtureWalletStates.has(values)) fixtureWalletStates.set(values, { nextRequest: 0, requestOwners: new Map(), history: new Map(), incoming: new Map() });
  const fixture = fixtureWalletStates.get(values);
  const requestOwners = fixture.requestOwners;
  if (chosenCourier) values.set("glass_courier", JSON.stringify({ courier: chosenCourier }));
  const session = new Map();
  const storage = {
    get length() { return values.size; },
    key: index => [...values.keys()][index] ?? null,
    getItem(key) {
      if (registryReadsBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new Error("Registry reads blocked");
      if (claimReadsBlocked && key.startsWith("glass_faucet_claim_request:")) throw new Error("Claim cache reads blocked");
      if (couriersReadsBlocked && key.includes("glass_x_couriers")) throw new Error("Courier reads blocked");
      return values.get(key) ?? null;
    },
    setItem(key, value) {
      if (registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new DOMException("Wallet registry is full", "QuotaExceededError");
      if (claimWritesBlocked && key.startsWith("glass_faucet_claim_request:")) throw new DOMException("Claim cache is full", "QuotaExceededError");
      if (restoreWritesBlocked && key.includes("glass_x_restore")) throw new DOMException("Metadata is full", "QuotaExceededError");
      if (couriersWritesBlocked && (key === "glass_couriers" || key.includes("glass_x_couriers"))) throw new DOMException("Couriers are full", "QuotaExceededError");
      if (key.startsWith("glass_wallet_metadata:v1:")) metadataWrites.push({ key, holding: lock.holding });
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
    new_request: async () => {
      assert.ok(lock.holding, "receiving addresses are issued under the wallet lock");
      if (requestFailure) { const error = requestFailure; requestFailure = null; throw error; }
      const value = `fixture-request-${++fixture.nextRequest}`;
      requestOwners.set(value, identity);
      return value;
    },
    addresses: () => [...requestOwners].filter(([, owner]) => owner === identity).map(([request]) => request),
    history: () => fixture.history.get(identity) ?? [],
    tip_batch_ids: () => [],
    tip_many: async (id, rows, amount) => {
      assert.ok(lock.holding, "batch spending runs under the wallet lock");
      nameCalls.push([identity, "tip_many", id, rows, amount]);
      return [1];
    },
    incoming: () => fixture.incoming.get(identity) ?? [],
    reopen: async () => instance(current),
    ...Object.fromEntries(NAME_CALLS.map(call => [call, async (...args) => {
      assert.ok(lock.holding, "names calls run under the wallet lock");
      nameCalls.push([identity, call, ...args]);
      // An ordinary save of the same wallet's next revision.
      if (reviseNext) { reviseNext = false; storage.setItem(KEYFILE, `${values.get(KEYFILE)}'`); }
      if (call in nameAnswers) return nameAnswers[call];
      return call === "tips" ? [] : call === "tip" ? { ids: [1] } : { ok: true };
    }])),
  });
  const GlassWallet = {
    exists: () => values.has(KEYFILE),
    stored_mnemonic: () => "fixture words",
    open: async () => instance(current),
    create: async () => { storage.setItem(KEYFILE, "fixture-created-keyfile"); return { wallet: instance(current), mnemonic: "fixture words" }; },
    clear_keyfile: () => storage.removeItem(KEYFILE),
    // Restores from words take the identities `imports` names too.
    restore: async () => {
      current = imports.shift() ?? ownerB;
      storage.setItem(KEYFILE, `fixture-keyfile-${current[0]}`);
    },
    import_keyfile() {
      const next = imports.shift() ?? ownerB;
      // The wasm refuses a file before saving anything.
      if (next instanceof Error) throw next;
      current = next;
      storage.setItem(KEYFILE, `fixture-keyfile-${current[0]}`);
    },
    with_courier: (network, value, courier) => { courierCalls.push({ value, courier }); return value; },
    with_terms: (network, value) => value,
    parse_request: (network, value) => ({ address: value }),
  };
  const context = {
    module: { exports: {} }, URL, Date, Math, JSON, Promise, Uint8Array, crypto: globalThis.crypto,
    location: { origin: "https://wallet.test", hostname: "wallet.test" },
    document: { visibilityState: "hidden", getElementById: () => ({ textContent: JSON.stringify({ chain: "local", publisher_key: "publisher", validator: "validator", sequencing: "l1", courier, ...(names ? { names } : {}) }) }) },
    localStorage: storage,
    sessionStorage: { getItem: key => session.get(key) ?? null, setItem: (key, value) => session.set(key, value), removeItem: key => session.delete(key) },
    navigator: { locks: { request(name, body) { locks.push(name); return runLocked(body); } } }, addEventListener() {}, setTimeout: () => 1, clearTimeout() {},
    indexedDB: idb ? fakeIndexedDB(idb) : { open() {
      const pending = { error: new Error("fixture has no IndexedDB") };
      queueMicrotask(() => pending.onerror());
      return pending;
    } },
    require(name) {
      if (name === "../pkg/glass_wallet.js") return { __esModule: true, default: async () => {}, GlassWallet };
      if (name.endsWith(".wasm")) return { __esModule: true, default: "/fixture.wasm" };
      if (name === "./demo.js") return { startingBalance: () => 0 };
      if (name === "./faucet-providers.js") return require("../client/src/faucet-providers.js");
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./invites.js") return require("../client/src/invites.js");
      if (name === "./tip-batch.js") return require("../client/src/tip-batch.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./metrics.js") return { milestone() {} };
      if (name === "./publication-retry.js") return { createPublicationRetries: () => ({}) };
      if (name === "./gift-claims.js") return { createGiftClaims: () => ({}), isGiftSecret: () => false };
      if (name === "./wallet-metadata.js") return { HOST_INVITE_KEY, TIP_BATCH_KEY, createWalletMetadata(options) { manager = createWalletMetadata(options); return manager; } };
      if (name === "./wallet-driver.js" && driver === "real") return require("../client/src/wallet-driver.js");
      if (name === "./wallet-driver.js") return { createWalletDriver({ locked, getWallet }) {
        return { serialized: fn => locked(fn), requireWallet: () => getWallet(), cycle: async () => {} };
      } };
      return require(name);
    },
  };
  vm.runInNewContext(code, context);
  return {
    adapter: context.module.exports, observed, storage, values, locks, courierCalls, requestOwners, metadataWrites, runLocked, nameCalls, lock, idb,
    blockRegistryWrites(blocked) { registryWritesBlocked = blocked; },
    blockRegistryReads(blocked) { registryReadsBlocked = blocked; },
    blockClaimReads(blocked) { claimReadsBlocked = blocked; },
    blockClaimWrites(blocked) { claimWritesBlocked = blocked; },
    blockRestoreWrites(blocked) { restoreWritesBlocked = blocked; },
    blockCouriersWrites(blocked) { couriersWritesBlocked = blocked; },
    blockCouriersReads(blocked) { couriersReadsBlocked = blocked; },
    failNextRequest(error = new Error("Could not save the issued address")) { requestFailure = error; },
    receive(request) { fixture.history.set(current, [...(fixture.history.get(current) ?? []), { direction: "received", counterparty: request }]); },
    preconfirm(request) { fixture.incoming.set(current, [...(fixture.incoming.get(current) ?? []), { address: request }]); },
    // Another tab's install of `identity`, as its adapter makes one: a new
    // install marker, then the keyfile; with `marker: false`, as a build
    // before install markers made one, the keyfile alone.
    replaceInAnotherTab(identity, { marker = true } = {}) {
      current = identity;
      if (marker) storage.setItem(INSTALL, `fixture-install-${Math.random()}`);
      storage.setItem(KEYFILE, `fixture-keyfile-${identity[0]}`);
    },
    // Restore `identity` from a keyfile through this tab's adapter.
    restoreAs(identity) { imports.push(identity); return context.module.exports.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) }); },
    reviseOnNextCall() { reviseNext = true; },
    // The wallet another tab installed, as this tab's next reopen finds it.
    follow(identity) { current = identity; },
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

test("provider retries reuse one unfinished receiver while providers and the welcome stay separate", async () => {
  const standard = "https://network-courier.test";
  const app = harness({ courier: standard, chosenCourier: "https://chosen-courier.test" });
  await app.adapter.unlockStored();
  const welcome = await app.adapter.faucetRequest();
  await app.adapter.getBalance();
  const before = app.requestOwners.size;
  assert.equal(app.storage.getItem("glass_faucet_request"), welcome);
  const [first, retry, second] = await Promise.all([
    app.adapter.faucetRequest({ provider: "github" }),
    app.adapter.faucetRequest({ provider: "github" }),
    app.adapter.faucetRequest({ provider: "x" }),
  ]);
  assert.equal(first, retry, "concurrent retries must preserve the unfinished logical claim");
  assert.notEqual(first, second, "different providers cannot answer one another's claims");
  assert.notEqual(first, welcome);
  assert.notEqual(second, welcome);
  for (const request of [first, second]) {
    assert.equal(app.requestOwners.get(request), ownerA);
    assert.equal(app.courierCalls.filter(call => call.value === request).at(-1).courier, standard);
  }
  assert.equal(app.adapter.courier().current, "https://chosen-courier.test");
  assert.equal(app.storage.getItem("glass_faucet_request"), welcome, "sign-ins cannot overwrite the persisted recovery address");
  assert.equal(await app.adapter.faucetRequest(), welcome, "welcome retries retain their canonical address");
  for (let retry = 0; retry < 25; retry++) assert.equal(await app.adapter.faucetRequest({ provider: "github" }), first);
  assert.equal(app.requestOwners.size, before + 2, "cancelled or refused sign-in retries cannot add permanent polling addresses");
});

test("a provider request queued behind wallet replacement belongs to the replacement wallet", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const welcome = await app.adapter.faucetRequest();
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  const replacing = app.runLocked(async () => {
    await waiting;
    app.replaceInAnotherTab(ownerB);
  });
  const fresh = app.adapter.faucetRequest({ provider: "github" });
  release();
  await replacing;
  const request = await fresh;
  assert.equal(app.adapter.metadata.identity, ownerB);
  assert.equal(app.requestOwners.get(request), ownerB, "issuance must follow the wallet reloaded under the lock");
  assert.equal(app.storage.getItem("glass_faucet_request"), welcome, "claim issuance does not mutate the canonical request even during replacement");
});

test("an unfinished provider receiver survives reload and a missing Activity row", async () => {
  const first = harness();
  await first.adapter.unlockStored();
  const request = await first.adapter.faucetRequest({ provider: "github" });
  // The receiver cache is independent of the Activity save, which may fail
  // or be removed. A second tab/reload sees the same SDK-issued address.
  const reloaded = harness({ sharedValues: first.values });
  await reloaded.adapter.unlockStored();
  const before = reloaded.requestOwners.size;
  assert.equal(await reloaded.adapter.faucetRequest({ provider: "github" }), request);
  assert.equal(reloaded.requestOwners.size, before, "reopening a missing-row claim must not issue another receiver");
});

test("received and preconfirmed claims retire their receiver before another logical claim", async () => {
  for (const payment of ["receive", "preconfirm"]) {
    const app = harness();
    await app.adapter.unlockStored();
    const before = app.requestOwners.size;
    const first = await app.adapter.faucetRequest({ provider: "github" });
    app[payment](first);
    const second = await app.adapter.faucetRequest({ provider: "github" });
    assert.notEqual(second, first, `${payment} must retire the earlier claim's address`);
    assert.equal(await app.adapter.faucetRequest({ provider: "github" }), second,
      "another late payment to the retired address cannot retire or answer the new receiver");
    assert.equal(app.requestOwners.size, before + 2);
    const reloaded = harness({ sharedValues: app.values });
    await reloaded.adapter.unlockStored();
    const reloadedBefore = reloaded.requestOwners.size;
    assert.equal(await reloaded.adapter.faucetRequest({ provider: "github" }), second);
    assert.equal(reloaded.requestOwners.size, reloadedBefore);
  }
});

test("a failed provider-cache save retries the successful issuance before allocating another address", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const before = app.requestOwners.size;
  app.blockClaimWrites(true);
  await assert.rejects(app.adapter.faucetRequest({ provider: "github" }), /Claim cache is full/);
  await assert.rejects(app.adapter.faucetRequest({ provider: "github" }), /Claim cache is full/);
  assert.equal(app.requestOwners.size, before + 1);
  const issued = [...app.requestOwners.keys()].at(-1);
  app.blockClaimWrites(false);
  assert.equal(await app.adapter.faucetRequest({ provider: "github" }), issued);
  assert.equal(app.storage.getItem("glass_faucet_claim_request:github"), issued);
  assert.equal(app.requestOwners.size, before + 1);
});

test("provider cache read failures and invalid providers stop before issuing addresses", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const before = app.requestOwners.size;
  app.blockClaimReads(true);
  await assert.rejects(app.adapter.faucetRequest({ provider: "github" }), /Claim cache reads blocked/);
  app.blockClaimReads(false);
  await assert.rejects(app.adapter.faucetRequest({ provider: "other" }), /provider is unavailable/);
  assert.equal(app.requestOwners.size, before);
});

test("an unsuccessful SDK issuance is never cached or returned for a provider", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const before = app.requestOwners.size;
  app.failNextRequest();
  await assert.rejects(app.adapter.faucetRequest({ provider: "github" }), /Could not save the issued address/);
  assert.equal(app.storage.getItem("glass_faucet_claim_request:github"), null);
  const issued = await app.adapter.faucetRequest({ provider: "github" });
  assert.equal(app.storage.getItem("glass_faucet_claim_request:github"), issued);
  assert.equal(app.requestOwners.size, before + 1);
});

test("a provider cache never reuses a receiver from a replacement wallet", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const old = await app.adapter.faucetRequest({ provider: "github" });
  app.replaceInAnotherTab(ownerB);
  const replacement = await app.adapter.faucetRequest({ provider: "github" });
  assert.notEqual(replacement, old);
  assert.equal(app.requestOwners.get(old), ownerA);
  assert.equal(app.requestOwners.get(replacement), ownerB);
  assert.equal(await app.adapter.faucetRequest({ provider: "github" }), replacement);
});

test("an earlier isolated claim can seed the provider cache without issuing another address", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  // This request represents a pending isolated claim from the previous build,
  // before provider caches existed. Only that request is handed to the faucet.
  const earlier = await app.adapter.createRequest();
  await app.adapter.getBalance();
  const before = app.requestOwners.size;
  assert.equal(await app.adapter.faucetRequest({ provider: "github", reuse: earlier }), earlier);
  assert.equal(app.storage.getItem("glass_faucet_claim_request:github"), earlier);
  assert.equal(app.requestOwners.size, before);

  const newerHint = await app.adapter.createRequest();
  await app.adapter.getBalance();
  const afterOtherRequest = app.requestOwners.size;
  assert.equal(await app.adapter.faucetRequest({ provider: "github", reuse: newerHint }), earlier,
    "a stale UI hint cannot replace another tab's live provider receiver");
  assert.equal(app.requestOwners.size, afterOtherRequest);
});

test("a migration hint cannot make a provider reuse the canonical welcome receiver", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const welcome = await app.adapter.faucetRequest();
  const claim = await app.adapter.faucetRequest({ provider: "github", reuse: welcome });
  assert.notEqual(claim, welcome);
  assert.equal(app.storage.getItem("glass_faucet_request"), welcome);
  assert.equal(await app.adapter.faucetRequest({ provider: "github" }), claim);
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

// Hold the wallet's lock while `start` begins a call, then install wallet
// `identity` in another tab before the call's turn comes.
async function switchedBeforeTurn(app, identity, start) {
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  const replacing = app.runLocked(async () => {
    await waiting;
    app.replaceInAnotherTab(identity);
  });
  const call = start();
  release();
  await replacing;
  return call;
}

const walletChanged = error => error?.walletReplaced === true && error?.walletChanged === true && /wallet changed/i.test(error.message);

// A registration begun in wallet A, queued behind another tab's switch to
// wallet B, never registers the sign-in's code under B's name key.
test("a registration queued behind a wallet switch is refused before it reaches the new wallet", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const registering = switchedBeforeTurn(app, ownerB, () => app.adapter.names.register("AbCdEfGh12345", false));
  await assert.rejects(registering, walletChanged);
  assert.equal(app.adapter.metadata.identity, ownerB, "the switch was taken up under the lock");
  assert.deepEqual(app.nameCalls, [], "no wallet was asked to register");
});

// Every names call acts with, or changes, the wallet it is bound to: none
// queued behind a switch reaches the wallet installed meanwhile.
const NAMES_CALLS = {
  status: names => names.status(),
  resolve: names => names.resolve("max"),
  forget: names => names.forget("max"),
  tip: names => names.tip("max", 5, { route: "escrow" }),
  list: names => names.list(),
  refresh: names => names.refresh(),
  takeBack: names => names.takeBack("max", "e".repeat(64)),
  loginUrl: names => names.loginUrl(),
  register: names => names.register("AbCdEfGh12345", true),
  account: names => names.account("max"),
  topUp: names => names.topUp("max", 1),
  recover: names => names.recover(),
  waitingTips: names => names.waitingTips("max"),
  claimTips: names => names.claimTips("max"),
  collect: names => names.collect("max"),
  collectOwed: names => names.collectOwed(),
};
for (const [name, start] of Object.entries(NAMES_CALLS)) {
  test(`names.${name} queued behind a wallet switch is refused without asking the new wallet`, async () => {
    const app = harness({ driver: "real" });
    await app.adapter.unlockStored();
    // A tip is refused by the payments' own check (wallet-driver.js) first.
    await assert.rejects(switchedBeforeTurn(app, ownerB, () => start(app.adapter.names)), name === "tip" ? (error => error?.walletReplaced === true) : walletChanged);
    assert.deepEqual(app.nameCalls, []);
    // The next call, made for the wallet now installed, goes through.
    await start(app.adapter.names);
    assert.equal(app.nameCalls.length, 1);
    assert.equal(app.nameCalls[0][0], ownerB);
  });
}

test("a cancelled saved tip list cannot spend from another browser tab", async () => {
  const first = harness({ driver: "real" });
  await first.adapter.unlockStored();
  const second = harness({ driver: "real", sharedValues: first.values, lock: first.lock });
  await second.adapter.unlockStored();
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null }], amount: 5 };
  const later = { ...draft, id: "b".repeat(32) };
  await first.adapter.names.saveTipBatch(draft);
  await assert.rejects(second.adapter.names.saveTipBatch(later), /already saved/);
  assert.deepEqual((await second.adapter.names.loadTipBatch()).draft, draft);
  await first.adapter.names.clearTipBatch(draft.id, false);
  await first.adapter.names.saveTipBatch(later);
  await assert.rejects(second.adapter.names.sendTipBatch(draft), /list changed/);
  assert.deepEqual(second.nameCalls, []);
  assert.deepEqual(await second.adapter.names.sendTipBatch(later), [1]);
  assert.deepEqual(second.nameCalls, [[ownerA, "tip_many", later.id, later.recipients, 5n]]);
});

// The App opens the list panel with the calls bound to the wallet shown
// (`names.as(metadata.bind())`, which keeps only its identity and
// session): every list call reads and writes that wallet's metadata.
test("a tip list is saved, read, sent and cleared through the calls bound to the wallet shown", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const names = app.adapter.names.as(app.adapter.metadata.bind());
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null }], amount: 5 };
  assert.equal((await names.loadTipBatch()).draft, null);
  await names.saveTipBatch(draft);
  assert.deepEqual((await names.loadTipBatch()).draft, draft);
  assert.deepEqual(await names.sendTipBatch(draft), [1]);
  await names.clearTipBatch(draft.id, false);
  assert.equal((await names.loadTipBatch()).draft, null);
  // Bound to another session, each is refused before anything is read.
  const stale = app.adapter.names.as({ owner: ownerA, epoch: -1 });
  await assert.rejects(stale.loadTipBatch(), /wallet changed/i);
  await assert.rejects(stale.saveTipBatch(draft), /wallet changed/i);
});

test("restoring the same wallet does not resume a tip list from its earlier installation", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null }], amount: 5 };
  await app.adapter.names.saveTipBatch(draft);
  assert.equal((await app.adapter.names.loadTipBatch()).resumable, true);
  await app.restoreAs(ownerA);
  assert.equal((await app.adapter.names.loadTipBatch()).resumable, false);
  await assert.rejects(app.adapter.names.sendTipBatch(draft), /previous wallet installation/);
  assert.deepEqual(app.nameCalls, []);
});

// Work begun under a binding (a claim's retry, a tip pad's route) is
// refused once another wallet was installed, even after the first one
// came back: its session (`metadata.epoch`) turned over in between.
test("names bound to an earlier generation of the same wallet are refused", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const view = app.adapter.metadata.bind();
  const bound = app.adapter.names.as(view);
  await bound.collect("max");
  assert.equal(app.nameCalls.length, 1, "the binding's own generation goes through");
  app.replaceInAnotherTab(ownerB);
  await app.adapter.getBalance();
  app.replaceInAnotherTab(ownerA);
  await app.adapter.getBalance();
  assert.equal(app.adapter.metadata.identity, ownerA);
  for (const start of Object.values(NAMES_CALLS)) await assert.rejects(start(bound), walletChanged);
  assert.equal(app.nameCalls.length, 1, "nothing more was asked of the wallet");
  await app.adapter.names.as(app.adapter.metadata.bind()).collect("max");
  assert.equal(app.nameCalls.length, 2, "a binding of the current generation goes through");
});

// A binding taken before any wallet is open names no wallet: it is refused
// rather than taken up by whichever wallet opens.
test("names bound before a wallet opens are refused", async () => {
  const app = harness({ driver: "real" });
  const early = app.adapter.names.as(app.adapter.metadata.bind());
  await app.adapter.unlockStored();
  await assert.rejects(early.register("AbCdEfGh12345", false), walletChanged);
  assert.deepEqual(app.nameCalls, []);
});

// Where the registry cannot be saved, the generation stays unknown for the
// wallet open, and its calls still go through: only a change refuses.
test("names calls still go through while the wallet registry cannot be saved", async () => {
  const app = harness({ driver: "real" });
  app.blockRegistryWrites(true);
  await app.adapter.unlockStored();
  assert.equal(app.adapter.metadata.generation, null);
  await app.adapter.names.register("AbCdEfGh12345", false);
  await app.adapter.names.tip("max", 5, { route: "escrow" });
  assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"], [ownerA, "tip"]]);
});

// The wallet session a call was begun in (`metadata.epoch`) is this tab's
// own count, not the registry's generation: a switch whose record could
// not be saved still ends the session, and storage recovering for the
// wallet open throughout does not.

// Begin `start` in wallet A with the lock held, then let this tab take a
// turn in wallet B (another tab installed it) and another tab bring A back,
// all before the call's turn: the call is queued behind both.
async function switchedAwayAndBack(app, start) {
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  const away = app.runLocked(async () => { await waiting; app.replaceInAnotherTab(ownerB); });
  const inB = app.adapter.getBalance();
  const back = app.runLocked(async () => app.replaceInAnotherTab(ownerA));
  const call = start();
  release();
  await Promise.all([away, inB, back]);
  return call;
}

// A registration queued in wallet A does not survive a switch to B and back
// to A, whether or not registry writes fail meanwhile: A's identity and
// saved generation match again, but the old request belongs to the old
// session.
for (const blocked of [true, false]) {
  test(`a call queued in wallet A is refused after a switch to B and back to A ${blocked ? "with registry writes blocked throughout" : "with registry writes working"}`, async () => {
    const app = harness();
    app.blockRegistryWrites(blocked);
    await app.adapter.unlockStored();
    const epoch = app.adapter.metadata.epoch;
    const generation = app.adapter.metadata.generation;
    const registering = switchedAwayAndBack(app, () => app.adapter.names.register("AbCdEfGh12345", false));
    await assert.rejects(registering, walletChanged);
    assert.ok(app.observed.includes(ownerB), "this tab took a turn in wallet B");
    assert.equal(app.adapter.metadata.identity, ownerA);
    assert.equal(app.adapter.metadata.epoch, epoch + 2, "each switch began a session");
    if (blocked) assert.equal(app.adapter.metadata.generation, generation, "the registry recorded neither switch");
    assert.deepEqual(app.nameCalls, [], "no wallet was asked to register");
    // A call begun in the session now goes through.
    await app.adapter.names.register("AbCdEfGh12345", false);
    assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
  });
}

// Another tab installs B and then A again, recording both, while this tab
// sees neither: its keyfile is A's throughout its turns, and the install
// marker tells it another wallet was installed in between, or, from a tab
// that writes no marker, the registry's generation of A, recorded again.
for (const marker of [true, false]) test(`a call queued while another tab replaces the wallet and brings it back is refused${marker ? "" : " when only the registry recorded it"}`, async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const otherTab = createWalletMetadata({ storage: app.storage, scope });
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  const replacing = app.runLocked(async () => {
    await waiting;
    app.replaceInAnotherTab(ownerB, { marker }); otherTab.activate(ownerB);
    app.replaceInAnotherTab(ownerA, { marker }); otherTab.activate(ownerA);
  });
  const claiming = app.adapter.names.claimTips("max");
  release();
  await replacing;
  await assert.rejects(claiming, walletChanged);
  assert.ok(!app.observed.includes(ownerB), "this tab never opened wallet B");
  assert.deepEqual(app.nameCalls, []);
  await app.adapter.names.claimTips("max");
  assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "claim_tips"]]);
});

// Work begun while the registry cannot be saved goes through once it can,
// the same wallet having stayed open throughout: the generation goes from
// unknown to 1, but its session does not change.
for (const pending of [false, true]) {
  test(`calls begun before storage recovers go through for the wallet open throughout${pending ? " when its own switch was still unrecorded" : ""}`, async () => {
    const app = harness();
    let owner = ownerA;
    if (pending) {
      // Wallet B restored over A, its record not saved: the registry still
      // names A.
      await app.adapter.unlockStored();
      app.blockRegistryWrites(true);
      await app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) });
      owner = ownerB;
    } else {
      app.blockRegistryWrites(true);
      await app.adapter.unlockStored();
    }
    assert.equal(app.adapter.metadata.identity, owner);
    assert.equal(app.adapter.metadata.generation, null);
    const epoch = app.adapter.metadata.epoch;
    const bound = app.adapter.names.as(app.adapter.metadata.bind());
    const queued = [];
    let release;
    const waiting = new Promise(resolve => { release = resolve; });
    // One call queued behind the recovery, the others begun after it.
    const held = app.runLocked(() => waiting);
    queued.push(app.adapter.names.register("AbCdEfGh12345", false));
    app.blockRegistryWrites(false);
    release();
    await held;
    await app.adapter.getBalance();
    assert.equal(app.adapter.metadata.generation, pending ? 2 : 1, "the registry recorded the wallet once it could");
    assert.equal(app.adapter.metadata.epoch, epoch, "the same session");
    await Promise.all(queued);
    await bound.register("AbCdEfGh12345", false);
    await bound.claimTips("max");
    await bound.collect("max");
    assert.deepEqual(app.nameCalls.map(([who, call]) => [who, call]), [
      [owner, "register_name"], [owner, "register_name"], [owner, "claim_tips"], [owner, "collect_payouts"],
    ]);
  });
}

// Restoring a wallet over itself installs it again: work begun before the
// restore is refused even though the identity is the same.
test("names bound before the same wallet is installed again are refused", async () => {
  const app = harness({ currentOwner: ownerB });
  await app.adapter.unlockStored();
  const bound = app.adapter.names.as(app.adapter.metadata.bind());
  await app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) });
  assert.equal(app.adapter.metadata.identity, ownerB);
  await assert.rejects(bound.collect("max"), walletChanged);
  assert.deepEqual(app.nameCalls, []);
});

// Two tabs of one browser, both open on wallet A: `tab1` and `tab2` share
// localStorage, the Web Lock and, with `idb`, IndexedDB.
async function twoTabs({ idb = null } = {}) {
  const tab1 = harness({ idb });
  await tab1.adapter.unlockStored();
  const tab2 = harness({ sharedValues: tab1.values, lock: tab1.lock, idb });
  await tab2.adapter.unlockStored();
  return { tab1, tab2 };
}

// Hold the lock while `tab2` queues the calls `steps` start, each before the
// next, and then `tab1` queues `start()`'s, so tab 1's call takes its turn
// after all of tab 2's. Settles tab 2's calls; returns tab 1's.
async function queuedBehind(tab1, tab2, steps, start) {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const held = tab1.runLocked(() => gate);
  const done = [];
  for (const step of steps) {
    const before = tab2.locks.length;
    done.push(step());
    for (let spin = 0; tab2.locks.length === before; spin++) {
      assert.ok(spin < 1000, "tab 2's call never asked for the lock");
      await new Promise(resolve => setImmediate(resolve));
    }
  }
  const call = start();
  release();
  await held;
  await Promise.all(done);
  return call;
}

// Tab 2 switches A → B → A while registry writes fail, and tab 1, which
// sees neither wallet B nor a registry record, does not run a registration
// queued in A in the new session: every install writes a new install
// marker beside the keyfile, and tab 1's turn reads it with the keyfile.
for (const blocked of [true, false]) {
  test(`tab 1's queued registration is refused after tab 2 switches A → B → A ${blocked ? "with registry writes blocked" : "with registry writes working"}`, async () => {
    const { tab1, tab2 } = await twoTabs();
    tab1.blockRegistryWrites(blocked); tab2.blockRegistryWrites(blocked);
    const generation = tab1.adapter.metadata.generation;
    const registering = queuedBehind(tab1, tab2, [() => tab2.restoreAs(ownerB), () => tab2.restoreAs(ownerA)],
      () => tab1.adapter.names.register("AbCdEfGh12345", false));
    await assert.rejects(registering, walletChanged);
    assert.ok(!tab1.observed.includes(ownerB), "tab 1 never opened wallet B");
    assert.equal(tab1.values.get(KEYFILE), "fixture-keyfile-a", "A's keyfile is back, byte for byte");
    if (blocked) assert.equal(tab1.adapter.metadata.generation, generation, "the registry recorded neither switch");
    assert.deepEqual(tab1.nameCalls, [], "no wallet was asked to register");
    // A call begun in the session now goes through.
    await tab1.adapter.names.register("AbCdEfGh12345", false);
    assert.deepEqual(tab1.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
  });
}

// Restoring A over A in another tab is an install too.
test("tab 1's queued call is refused after tab 2 restores the same wallet over itself", async () => {
  const { tab1, tab2 } = await twoTabs();
  tab1.blockRegistryWrites(true); tab2.blockRegistryWrites(true);
  const bound = tab1.adapter.names.as(tab1.adapter.metadata.bind());
  const claiming = queuedBehind(tab1, tab2, [() => tab2.restoreAs(ownerA)], () => tab1.adapter.names.claimTips("max"));
  await assert.rejects(claiming, walletChanged);
  await assert.rejects(bound.collect("max"), walletChanged, "a binding taken before the restore is over too");
  assert.deepEqual(tab1.nameCalls, []);
});

// An ordinary save of the same wallet's next revision is not an install:
// tab 1 reopens the revision and its queued call goes through.
test("tab 2 saving the same wallet's next revision does not refuse tab 1's queued call", async () => {
  const { tab1, tab2 } = await twoTabs();
  const epoch = tab1.adapter.metadata.epoch;
  const marker = tab1.values.get(INSTALL);
  const before = tab1.values.get(KEYFILE);
  tab2.reviseOnNextCall();
  const registering = queuedBehind(tab1, tab2, [() => tab2.adapter.names.status()], () => tab1.adapter.names.register("AbCdEfGh12345", false));
  await registering;
  assert.notEqual(tab1.values.get(KEYFILE), before, "tab 2 saved a revision");
  assert.equal(tab1.values.get(INSTALL), marker, "an ordinary save leaves the install marker");
  assert.equal(tab1.adapter.metadata.epoch, epoch, "the same session");
  assert.deepEqual(tab1.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
});

// A wallet stored before install markers has none: absent is a value like
// any other, and the first install writes one.
test("a stored wallet with no install marker opens and works, and the next install writes one", async () => {
  const idb = new Map([["latest", { hex: "fixture-keyfile-a", seq: 3 }]]);
  const tab1 = harness({ idb });
  assert.equal(tab1.values.has(INSTALL), false);
  await tab1.adapter.unlockStored();
  const tab2 = harness({ sharedValues: tab1.values, lock: tab1.lock, idb });
  await tab2.adapter.unlockStored();
  await tab1.adapter.names.register("AbCdEfGh12345", false);
  tab2.reviseOnNextCall();
  await tab2.adapter.names.status();
  await tab1.adapter.names.claimTips("max");
  assert.deepEqual(tab1.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"], [ownerA, "claim_tips"]]);
  assert.equal(tab1.values.has(INSTALL), false, "no install, no marker");
  const bound = tab1.adapter.names.as(tab1.adapter.metadata.bind());
  await tab2.restoreAs(ownerA);
  assert.equal(typeof tab1.values.get(INSTALL), "string", "the install wrote a marker");
  assert.equal(idb.get("latest").install, tab1.values.get(INSTALL), "shared with the keyfile");
  await assert.rejects(bound.collect("max"), walletChanged);
});

// IndexedDB carries the marker in the same record, and the same put, as the
// keyfile: a tab whose localStorage never heard of the install still finds it.
test("the install marker reaches a tab through IndexedDB with its keyfile", async () => {
  const { tab1, tab2 } = await twoTabs({ idb: new Map() });
  const stale = [KEYFILE, "glass_keyfile_seq", INSTALL].map(key => [key, tab1.values.get(key)]);
  const bound = tab1.adapter.names.as(tab1.adapter.metadata.bind());
  await tab2.restoreAs(ownerB);
  await tab2.restoreAs(ownerA);
  const latest = tab2.idb.get("latest");
  assert.equal(latest.install, tab1.values.get(INSTALL));
  // Tab 2's localStorage writes never reached tab 1: only IndexedDB has them.
  for (const [key, value] of stale) value === undefined ? tab1.values.delete(key) : tab1.values.set(key, value);
  await assert.rejects(bound.collect("max"), walletChanged);
  assert.equal(tab1.values.get(INSTALL), latest.install, "the marker came in with the keyfile");
  assert.deepEqual(tab1.nameCalls, []);
});

// A wallet restored where the network has a names service is asked once
// which X handle it linked (main.jsx): the question is saved in the
// restored wallet's own metadata as the restore finishes, so a reload
// before it is answered asks again. A wallet made here is never asked, nor
// is any where the network has no names service.
const RESTORE = "glass_x_restore";
for (const [label, restore] of [["words", app => app.adapter.initialize("other words")], ["a wallet file", app => app.restoreAs(ownerB)]]) {
  test(`a wallet restored from ${label} is asked about its X handle`, async () => {
    const app = harness({ names: "https://names.test" });
    await app.adapter.unlockStored();
    await restore(app);
    assert.equal(app.adapter.metadata.identity, ownerB);
    const question = JSON.parse(app.adapter.metadata.getItem(RESTORE));
    assert.deepEqual(question, { state: "ask", install: app.values.get(INSTALL) }, "asked under the restore's install marker");
    assert.match(question.install, /^[0-9a-f]{32}$/);
    const view = app.adapter.metadata.bind();
    assert.equal(app.adapter.names.install(view), question.install, "the marker installed now, which the saved question must name to stand");
    assert.equal(app.adapter.names.install({ owner: view.owner, epoch: view.epoch - 1 }), null, "for no earlier session");
    assert.equal(app.adapter.names.install({ owner: ownerA, epoch: view.epoch }), null, "nor another wallet");
    assert.deepEqual(app.nameCalls, [], "nothing is asked of the names service");
  });
  test(`a wallet restored from ${label} with no names service is not asked`, async () => {
    const app = harness();
    await app.adapter.unlockStored();
    await restore(app);
    assert.equal(app.adapter.metadata.getItem(RESTORE), null);
  });
}

// A question the restore cannot save is not dropped: the page holds it for
// that wallet's session (`names.heldAsk`), which main.jsx shows and writes
// once storage takes it, and forgets once written.
test("a restore whose question cannot be saved holds it for the wallet's session", async () => {
  const app = harness({ names: "https://names.test" });
  await app.adapter.unlockStored();
  app.blockRestoreWrites(true);
  await app.adapter.initialize("other words");
  const view = app.adapter.metadata.bind();
  assert.equal(app.adapter.metadata.getItem(RESTORE), null, "not saved");
  assert.deepEqual(app.adapter.names.heldAsk(view), { state: "ask", install: app.values.get(INSTALL) }, "held for the restored wallet, under its install marker");
  assert.equal(app.adapter.names.heldAsk({ owner: ownerA, epoch: view.epoch }), null, "for no other wallet");
  app.adapter.names.forgetAsk(view);
  assert.equal(app.adapter.names.heldAsk(view), null);
});

// The couriers a recovery names (bundles its own key signed) are pulled
// from, kept with the wallet that recovered them (its metadata); a recovery
// whose couriers cannot be kept is not counted done.
test("a recovery keeps the couriers its uploads named among those pulled from", async () => {
  const own = "https://own-courier.test";
  const app = harness({ names: "https://names.test", nameAnswers: { recover_issued: { moved: true, couriers: [own, "javascript:alert(1)"] } } });
  await app.adapter.unlockStored();
  app.blockCouriersWrites(true);
  await assert.rejects(app.adapter.names.recover());
  assert.ok(app.adapter.courier().known.includes(own), "pulled from for this page");
  app.blockCouriersWrites(false);
  assert.equal(await app.adapter.names.recover(), true);
  assert.deepEqual(JSON.parse(app.adapter.metadata.getItem("glass_x_couriers")), [own]);
  assert.equal(app.values.get("glass_couriers"), undefined, "not among the couriers chosen in this browser");
  assert.ok(!app.adapter.courier().known.some((c) => c.startsWith("javascript:")));
});

// The couriers saved are read before the new ones are added: a read that
// fails writes nothing over them, and the recovery, not counted done, adds
// its couriers to the saved ones when it runs again.
test("a recovery whose saved couriers cannot be read keeps them", async () => {
  const earlier = "https://earlier-courier.test";
  const found = "https://found-courier.test";
  const app = harness({ names: "https://names.test", nameAnswers: { recover_issued: { moved: true, couriers: [found] } } });
  await app.adapter.unlockStored();
  await app.adapter.metadata.bind().transact((tx) => tx.setItem("glass_x_couriers", JSON.stringify([earlier])));
  app.blockCouriersReads(true);
  await assert.rejects(app.adapter.names.recover());
  app.blockCouriersReads(false);
  assert.deepEqual(JSON.parse(app.adapter.metadata.getItem("glass_x_couriers")), [earlier], "nothing written over them");
  assert.ok(app.adapter.courier().known.includes(found), "pulled from for this page meanwhile");
  assert.equal(await app.adapter.names.recover(), true);
  assert.deepEqual(JSON.parse(app.adapter.metadata.getItem("glass_x_couriers")), [found, earlier]);
});

// A recovered courier is the recovering wallet's alone: another wallet
// installed here neither pulls from it (which would show that courier the
// other wallet's addresses) nor lists it in its settings, whether it was
// saved or held for the page. The wallet that recovered it, once replaced,
// is restored again as any replaced wallet is, its metadata gone with it,
// and recovers them afresh.
for (const saved of [true, false]) {
  test(`a courier wallet A recovered${saved ? "" : ", held unsaved,"} is not wallet B's`, async () => {
    const theirs = "https://a-courier.test";
    const app = harness({ names: "https://names.test", nameAnswers: { recover_issued: { moved: true, couriers: [theirs] } } });
    await app.adapter.unlockStored();
    app.blockCouriersWrites(!saved);
    if (saved) assert.equal(await app.adapter.names.recover(), true);
    else await assert.rejects(app.adapter.names.recover());
    app.blockCouriersWrites(false);
    assert.ok(app.adapter.courier().known.includes(theirs), "wallet A pulls from it");
    await app.restoreAs(ownerB);
    assert.equal(app.adapter.metadata.identity, ownerB);
    assert.ok(!app.adapter.courier().known.includes(theirs), "wallet B does not");
    // Choosing a courier by hand keeps only the couriers chosen by hand.
    await app.adapter.setCourier("https://chosen.test");
    assert.ok(!JSON.parse(app.values.get("glass_couriers")).includes(theirs));
    await app.restoreAs(ownerA);
    assert.equal(app.adapter.metadata.identity, ownerA);
    assert.ok(!app.adapter.courier().known.includes(theirs), "a new session of wallet A, its metadata retired when B replaced it");
    assert.equal(await app.adapter.names.recover(), true);
    assert.ok(app.adapter.courier().known.includes(theirs), "until it recovers them again");
  });
}

test("a wallet made here is not asked about an X handle", async () => {
  const app = harness({ stored: false, names: "https://names.test" });
  await app.adapter.createWallet({ mint: false });
  assert.equal(app.adapter.metadata.identity, ownerA);
  assert.equal(app.adapter.metadata.getItem(RESTORE), null);
});

// A failed install replaced nothing: the marker it wrote first is put back
// while the keyfile is unchanged, and the other tab's work goes through.
test("a refused restore in another tab leaves the install marker and tab 1's work alone", async () => {
  const { tab1, tab2 } = await twoTabs();
  const marker = tab1.values.get(INSTALL);
  let refused = null;
  const registering = queuedBehind(tab1, tab2, [() => tab2.restoreAs(new Error("keyfile is not a valid wallet")).catch(error => { refused = error; })],
    () => tab1.adapter.names.register("AbCdEfGh12345", false));
  await registering;
  assert.match(refused?.message ?? "", /not a valid wallet/, "tab 2's restore was refused");
  assert.equal(tab1.values.get(INSTALL), marker);
  assert.equal(tab1.nameCalls.length, 1);
});

// The X sign-in's mark (`metadata.mark()`) crosses a page reload: the same
// wallet with no install in between is the same, registry or not.
for (const [label, installed] of [["with no install in between", false], ["after another tab installed the same wallet again", true]]) {
  for (const blocked of [false, true]) {
    test(`the sign-in mark across a reload ${label}${blocked ? " while the registry cannot be saved" : ""}`, async () => {
      const { tab1, tab2 } = await twoTabs();
      tab1.blockRegistryWrites(blocked); tab2.blockRegistryWrites(blocked);
      await tab1.adapter.getBalance();
      const mark = JSON.parse(JSON.stringify(tab1.adapter.metadata.mark()));
      if (installed) await tab2.restoreAs(ownerA);
      const reloaded = harness({ sharedValues: tab1.values, lock: tab1.lock });
      reloaded.blockRegistryWrites(blocked);
      await reloaded.adapter.unlockStored();
      assert.equal(reloaded.adapter.metadata.identity, ownerA);
      assert.equal(reloaded.adapter.metadata.sameAs(mark), !installed);
    });
  }
}
