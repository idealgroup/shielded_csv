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
const fixtureWalletStates = new WeakMap();

function harness({ stored = true, sharedValues = null, currentOwner = ownerA, courier = null, chosenCourier = null } = {}) {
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
  let registryWritesBlocked = false;
  let registryReadsBlocked = false;
  let claimReadsBlocked = false, claimWritesBlocked = false, requestFailure = null;
  const locks = [];
  const courierCalls = [], contactCouriers = [];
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
      return values.get(key) ?? null;
    },
    setItem(key, value) {
      if (registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new DOMException("Wallet registry is full", "QuotaExceededError");
      if (claimWritesBlocked && key.startsWith("glass_faucet_claim_request:")) throw new DOMException("Claim cache is full", "QuotaExceededError");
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
    new_request: async () => {
      assert.ok(holding, "receiving addresses are issued under the wallet lock");
      if (requestFailure) { const error = requestFailure; requestFailure = null; throw error; }
      const value = `fixture-request-${++fixture.nextRequest}`;
      requestOwners.set(value, identity);
      return value;
    },
    addresses: () => [...requestOwners].filter(([, owner]) => owner === identity).map(([request]) => request),
    with_courier: (value, courier) => { courierCalls.push({ value, courier }); return value; },
    with_terms: (value) => value,
    set_contacts_courier: async (id, courier) => { contactCouriers.push({ id, courier }); },
    history: () => fixture.history.get(identity) ?? [],
    incoming: () => fixture.incoming.get(identity) ?? [],
    reopen: async () => instance(current),
  });
  const GlassWallet = {
    exists: () => values.has(KEYFILE),
    stored_mnemonic: () => "fixture words",
    open: async () => instance(current),
    create: async () => { storage.setItem(KEYFILE, "fixture-created-keyfile"); return { wallet: instance(current), mnemonic: "fixture words" }; },
    clear_keyfile: () => storage.removeItem(KEYFILE),
    import_keyfile() { current = ownerB; storage.setItem(KEYFILE, "fixture-restored-keyfile"); },
    parse_request: (network, value) => ({ address: value }),
  };
  const context = {
    module: { exports: {} }, URL, Date, Math, JSON, Promise, Uint8Array,
    location: { origin: "https://wallet.test", hostname: "wallet.test" },
    document: { visibilityState: "hidden", getElementById: () => ({ textContent: JSON.stringify({ chain: "local", publisher_key: "publisher", validator: "validator", sequencing: "l1", courier }) }) },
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
      if (name === "./faucet-providers.js") return require("../client/src/faucet-providers.js");
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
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
    adapter: context.module.exports, observed, storage, values, locks, courierCalls, contactCouriers, requestOwners, metadataWrites, runLocked,
    blockRegistryWrites(blocked) { registryWritesBlocked = blocked; },
    blockRegistryReads(blocked) { registryReadsBlocked = blocked; },
    blockClaimReads(blocked) { claimReadsBlocked = blocked; },
    blockClaimWrites(blocked) { claimWritesBlocked = blocked; },
    failNextRequest(error = new Error("Could not save the issued address")) { requestFailure = error; },
    receive(request) { fixture.history.set(current, [...(fixture.history.get(current) ?? []), { direction: "received", counterparty: request }]); },
    preconfirm(request) { fixture.incoming.set(current, [...(fixture.incoming.get(current) ?? []), { address: request }]); },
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
  assert.equal(adapter.metadata.getItem("glass_payees"), null);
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
  fresh.setItem("glass_requests", '["fresh-a"]'); fresh.setItem("glass_payees", "fresh-card");
  app.replaceInAnotherTab(ownerA);
  app.blockRegistryWrites(false);
  const locksBefore = app.locks.length;
  const recovered = await adapter.cleanupMetadata();
  assert.equal(recovered.failures.length, 0);
  assert.equal(app.locks.length, locksBefore + 1);
  assert.equal(app.locks.at(-1), "glass-wallet");
  assert.equal(adapter.metadata.identity, ownerA);
  assert.equal(adapter.metadata.getItem("glass_requests"), '["fresh-a"]');
  assert.equal(adapter.metadata.getItem("glass_payees"), "fresh-card");
  assert.equal((await adapter.cleanupMetadata()).failures.length, 0);
  assert.equal(fresh.getItem("glass_requests"), '["fresh-a"]');
});

test("cleanup survives a page reload when recording the replacement failed", async () => {
  const first = harness();
  await first.adapter.unlockStored();
  await first.adapter.metadata.bind().transact(view => view.setItem("glass_requests", '["old-a"]'));
  await first.adapter.metadata.bind().transact(view => view.setItem("glass_payees", '"old-card"'));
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
  await adapter.metadata.bind().transact(view => view.setItem("glass_payees", "{}"));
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

test("choosing a courier tells every contact, rewrites the requests issued ahead and keeps the contact calls in the wallet's queue", async () => {
  const app = harness({ courier: "https://network-courier.test" });
  await app.adapter.unlockStored();
  const ahead = app.adapter.takeIssuedRequest();
  assert.ok(ahead, "requests are issued ahead as the wallet opens");
  await app.adapter.setCourier("https://chosen-courier.test/");
  assert.equal(JSON.stringify(app.contactCouriers), '[{"courier":"https://chosen-courier.test"}]', "all contacts at once, as the wallet's own");
  assert.equal(app.courierCalls.at(-1).courier, "https://chosen-courier.test", "the requests issued ahead name it too");
  await app.adapter.contactBook.setCourier(7, "https://contact-courier.test/");
  assert.equal(JSON.stringify(app.contactCouriers.at(-1)), '{"id":7,"courier":"https://contact-courier.test"}', "one contact alone");
  await app.adapter.setCourier(null);
  assert.equal(app.contactCouriers.at(-1).courier, undefined, "no courier names none");
});
