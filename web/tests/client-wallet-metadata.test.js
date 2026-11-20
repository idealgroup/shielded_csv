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

function harness({ stored = true, sharedValues = null, currentOwner = ownerA, courier = null, chosenCourier = null, previousNetwork = false, sharedDb = null, share = null, tabSession = null } = {}) {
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
  const courierCalls = [];
  const values = sharedValues ?? new Map(stored ? [[KEYFILE, "fixture-keyfile-a"]] : []);
  if (!fixtureWalletStates.has(values)) fixtureWalletStates.set(values, { nextRequest: 0, requestOwners: new Map(), history: new Map(), incoming: new Map(), keyfileOwners: new Map() });
  const fixture = fixtureWalletStates.get(values);
  // Whose wallet each keyfile text is; one not named is the wallet stored
  // when it is first asked about.
  const keyfileOwners = fixture.keyfileOwners;
  if (values.has(KEYFILE) && !keyfileOwners.has(values.get(KEYFILE))) keyfileOwners.set(values.get(KEYFILE), currentOwner);
  const requestOwners = fixture.requestOwners;
  if (chosenCourier) values.set("glass_courier", JSON.stringify({ courier: chosenCourier }));
  // `tabSession`: this tab's sessionStorage, which outlives a reload.
  const session = tabSession ?? new Map();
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
  // The contents of each keyfile handed over as a file.
  const exported = [];
  const instance = (identity) => ({
    identity: () => identity,
    set_clock() {
      assert.equal(manager.identity, identity, "metadata must bind before wallet callbacks can run");
      observed.push(identity);
    },
    subscribe() {}, free() {}, back_up: async () => {}, balance: () => 5,
    send_request: async (to, request) => {
      assert.equal(holding, true);
      return { to, request };
    },
    new_request: async () => {
      assert.ok(holding, "receiving addresses are issued under the wallet lock");
      if (requestFailure) { const error = requestFailure; requestFailure = null; throw error; }
      const value = `fixture-request-${++fixture.nextRequest}`;
      requestOwners.set(value, identity);
      return value;
    },
    addresses: () => [...requestOwners].filter(([, owner]) => owner === identity).map(([request]) => request),
    history: () => fixture.history.get(identity) ?? [],
    incoming: () => fixture.incoming.get(identity) ?? [],
    reopen: async () => instance(current),
  });
  // Whether the wasm is in: nothing of it can be called before.
  let wasmIn = false;
  const GlassWallet = {
    exists: () => values.has(KEYFILE),
    // The owner of the keyfile `stored`, when it is a wallet of this network.
    keyfile_owner: (network, stored) => {
      if (!wasmIn) throw new TypeError("wasm is not loaded");
      if (previousNetwork) return undefined;
      if (!keyfileOwners.has(stored)) keyfileOwners.set(stored, current);
      return keyfileOwners.get(stored);
    },
    // The addresses the keyfile `stored` has issued, when it is a wallet of
    // this network: every request its wallet issued, unless the test has
    // said which (`keyfileAddresses`, by keyfile text).
    keyfile_addresses: (network, stored) => {
      if (!wasmIn) throw new TypeError("wasm is not loaded");
      if (previousNetwork) return undefined;
      if (fixture.keyfileAddresses?.has(stored)) return fixture.keyfileAddresses.get(stored);
      const owner = keyfileOwners.get(stored) ?? current;
      return [...requestOwners].filter(([, o]) => o === owner).map(([request]) => request);
    },
    stored_mnemonic: () => "fixture words",
    // `previousNetwork`: the stored keyfile reads but was made on another
    // network, so it does not open.
    open: async () => { if (previousNetwork) throw new Error("this wallet was made on network a"); return instance(current); },
    stored_on_other_network: () => previousNetwork && values.has(KEYFILE),
    previous_network_keyfile: (network, stored) => (previousNetwork ? new TextEncoder().encode(stored) : undefined),
    create: async () => { storage.setItem(KEYFILE, "fixture-created-keyfile"); return { wallet: instance(current), mnemonic: "fixture words" }; },
    clear_keyfile: () => storage.removeItem(KEYFILE),
    import_keyfile() { current = ownerB; storage.setItem(KEYFILE, "fixture-restored-keyfile"); },
    with_courier: (network, value, courier) => { courierCalls.push({ value, courier }); return value; },
    with_terms: (network, value) => value,
    parse_request: (network, value) => ({ address: value }),
  };
  const context = {
    module: { exports: {} }, URL, File: class extends File { constructor(parts, ...rest) { super(parts, ...rest); exported.push(new TextDecoder().decode(parts[0])); } }, Date, Math, JSON, Promise, Uint8Array,
    location: { origin: "https://wallet.test", hostname: "wallet.test" },
    document: { visibilityState: "hidden", createElement: () => ({ click() {} }), getElementById: () => ({ textContent: JSON.stringify({ chain: "local", publisher_key: "publisher", validator: "validator", sequencing: "l1", courier }) }) },
    localStorage: storage,
    sessionStorage: { getItem: key => session.get(key) ?? null, setItem: (key, value) => session.set(key, value), removeItem: key => session.delete(key) },
    // `share`: the device's share sheet, taking every file.
    navigator: { locks: { request(name, body) { locks.push(name); return runLocked(body); } }, ...(share ? { canShare: () => true, share } : {}) }, addEventListener() {}, setTimeout: () => 1, clearTimeout() {},
    // `sharedDb`: the keyfile store shared between tabs, as a Map; its
    // `failReads` count makes that many reads fail, and its `failOpens`
    // count that many opens. Without it the browser has no IndexedDB.
    indexedDB: sharedDb ? { open() {
      // `failOpens`: that many opens of the store fail.
      if (sharedDb.failOpens > 0) {
        sharedDb.failOpens -= 1;
        const pending = { error: new Error("shared store did not open") };
        queueMicrotask(() => pending.onerror());
        return pending;
      }
      const db = { transaction(name, mode) {
        const tx = {};
        const done = (result, error) => {
          const req = { result };
          queueMicrotask(() => { if (error) { tx.error = error; tx.onerror(); } else tx.oncomplete(); });
          return req;
        };
        tx.objectStore = () => ({
          get: key => {
            // `readPlan`: whether each coming read succeeds, in order; then `failReads`.
            const planned = mode === "readonly" && sharedDb.readPlan?.length ? sharedDb.readPlan.shift() : null;
            const fails = planned === null ? mode === "readonly" && sharedDb.failReads > 0 && (sharedDb.failReads -= 1, true) : !planned;
            return fails ? done(undefined, new Error("shared copy unreadable")) : done(sharedDb.get(key));
          },
          put: (value, key) => { sharedDb.set(key, value); return done(key); },
          delete: key => { sharedDb.delete(key); return done(undefined); },
        });
        return tx;
      } };
      const pending = { result: db };
      queueMicrotask(() => pending.onsuccess());
      return pending;
    } } : undefined,
    require(name) {
      if (name === "../pkg/glass_wallet.js") return { __esModule: true, default: async () => { wasmIn = true; }, GlassWallet };
      if (name.endsWith(".wasm")) return { __esModule: true, default: "/fixture.wasm" };
      if (name === "./demo.js") return { startingBalance: () => 0 };
      if (name === "./faucet-providers.js") return require("../client/src/faucet-providers.js");
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./metrics.js") return { milestone() {} };
      if (name === "./previous-network.js") return require("../client/src/previous-network.js");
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
    adapter: context.module.exports, observed, exported, storage, values, session, locks, courierCalls, requestOwners, metadataWrites, runLocked,
    blockRegistryWrites(blocked) { registryWritesBlocked = blocked; },
    blockRegistryReads(blocked) { registryReadsBlocked = blocked; },
    blockClaimReads(blocked) { claimReadsBlocked = blocked; },
    blockClaimWrites(blocked) { claimWritesBlocked = blocked; },
    failNextRequest(error = new Error("Could not save the issued address")) { requestFailure = error; },
    // The addresses the keyfile text `stored` holds, as a file saved before
    // others were issued would.
    keyfileHolds(stored, addresses) { (fixture.keyfileAddresses ??= new Map()).set(stored, addresses); },
    receive(request) { fixture.history.set(current, [...(fixture.history.get(current) ?? []), { direction: "received", counterparty: request }]); },
    preconfirm(request) { fixture.incoming.set(current, [...(fixture.incoming.get(current) ?? []), { address: request }]); },
    replaceInAnotherTab(identity) { current = identity; keyfileOwners.set(`fixture-keyfile-${identity[0]}`, identity); storage.setItem(KEYFILE, `fixture-keyfile-${identity[0]}`); },
    // Another tab replaced the wallet and shared its keyfile between tabs,
    // and this tab's localStorage has not heard: it still reads the old one.
    shareFromAnotherTab(identity) {
      current = identity;
      const hex = `fixture-keyfile-${identity[0]}-shared`;
      keyfileOwners.set(hex, identity);
      sharedDb.set("latest", { hex, seq: (sharedDb.get("latest")?.seq ?? 0) + 5 });
    },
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

test("a previous network's wallet is removed only at the revision the user saved or was warned about", async () => {
  const CHANGED = /wallet has changed/;
  const sharedDb = new Map();
  const app = harness({ previousNetwork: true, sharedDb });
  const { adapter, values } = app;
  await assert.rejects(adapter.unlockStored(), /before the network was restarted/);
  assert.equal(adapter.storedIsOtherNetwork(), true);

  // No warning shown: nothing is removed.
  await assert.rejects(adapter.discardPreviousNetworkWallet(), CHANGED);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a");

  // Saved, then a tab still on the old build saves a newer revision, which
  // may hold pending signed payments the saved file lacks.
  await adapter.savePreviousNetworkKeyfile();
  values.set(KEYFILE, "fixture-keyfile-a-newer");
  assert.throws(() => adapter.askToDiscardPreviousNetworkWallet(), CHANGED);
  await assert.rejects(adapter.discardPreviousNetworkWallet(), CHANGED);
  // Trying again does not stand in for saving the newer revision.
  assert.throws(() => adapter.askToDiscardPreviousNetworkWallet(), CHANGED);
  await assert.rejects(adapter.discardPreviousNetworkWallet(), CHANGED);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newer");

  // Saved again and warned, and it changes once more before the removal
  // holds the lock.
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();
  values.set(KEYFILE, "fixture-keyfile-a-newest");
  await assert.rejects(adapter.discardPreviousNetworkWallet(), CHANGED);
  assert.throws(() => adapter.askToDiscardPreviousNetworkWallet(), CHANGED);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newest");
  assert.equal(adapter.storedIsOtherNetwork(), true);

  // The revision saved and warned about is removed, with its shared copy.
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();
  await adapter.discardPreviousNetworkWallet();
  assert.equal(values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
  assert.equal(adapter.storedIsOtherNetwork(), false);
});

test("a previous network's wallet is not removed while its shared copy is newer or cannot be read", async () => {
  const UNREAD = (error) => error.code === "WalletUnreconciled";
  // This tab's storage holds an older revision than the copy shared between
  // tabs, and has not heard of the newer one.
  const sharedDb = new Map([["latest", { hex: "fixture-keyfile-a-newer", seq: 5 }]]);
  const app = harness({ previousNetwork: true, sharedDb });
  const { adapter, values } = app;
  // While the shared copy cannot be read nothing is opened, and this tab's
  // copy, which may not be the latest, is not judged.
  sharedDb.failReads = 3;
  await assert.rejects(adapter.unlockStored(), UNREAD);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a", "the failed read brought nothing in");
  assert.equal(adapter.storedIsOtherNetwork(), false);

  // A read that fails is tried again: the newer revision comes into this
  // tab's storage, and is the one found to be the previous network's.
  sharedDb.failReads = 2;
  await assert.rejects(adapter.unlockStored(), /before the network was restarted/);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newer");
  assert.equal(adapter.storedIsOtherNetwork(), true);
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();

  // Another tab saves a newer revision still, which this tab's storage has
  // not heard of. The removal finds it under the lock: nothing is removed.
  sharedDb.set("latest", { hex: "fixture-keyfile-a-newest", seq: 9 });
  await assert.rejects(adapter.discardPreviousNetworkWallet(), /wallet has changed/);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newest");
  assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-a-newest");
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();

  // While the shared copy cannot be read, nothing is removed: not when the
  // lock cannot read it, and not when the lock can and the removal cannot.
  sharedDb.failReads = 3;
  await assert.rejects(adapter.discardPreviousNetworkWallet(), UNREAD);
  sharedDb.readPlan = [true, false];
  await assert.rejects(adapter.discardPreviousNetworkWallet(), /Could not check for a newer copy/);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newest");
  assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-a-newest");

  // Read, the revision saved and warned about is the one removed.
  await adapter.discardPreviousNetworkWallet();
  assert.equal(values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
});

test("a share sheet the user closes does not count as saving a previous network's wallet", async () => {
  const CHANGED = /wallet has changed/;
  let outcome = "shared";
  const share = async () => {
    if (outcome === "cancelled") throw Object.assign(new Error("Share canceled"), { name: "AbortError" });
    if (outcome === "failed") throw Object.assign(new Error("Share failed"), { name: "DataError" });
  };
  const sharedDb = new Map();
  const { adapter, values } = harness({ previousNetwork: true, sharedDb, share });
  await assert.rejects(adapter.unlockStored(), /before the network was restarted/);

  // Revision a is shared; a newer one is stored, and its share is closed.
  await adapter.savePreviousNetworkKeyfile();
  values.set(KEYFILE, "fixture-keyfile-a-newer");
  outcome = "cancelled";
  await adapter.savePreviousNetworkKeyfile();
  assert.throws(() => adapter.askToDiscardPreviousNetworkWallet(), CHANGED);
  await assert.rejects(adapter.discardPreviousNetworkWallet(), CHANGED);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newer");

  // A share that fails falls back to a download, which hands the file over.
  outcome = "failed";
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();
  await adapter.discardPreviousNetworkWallet();
  assert.equal(values.has(KEYFILE), false);
});

test("the revision recorded as saved is the one in the exported file", async () => {
  const sharedDb = new Map();
  const app = harness({ previousNetwork: true, sharedDb });
  const { adapter, values, storage, exported } = app;
  await assert.rejects(adapter.unlockStored(), /before the network was restarted/);

  // Another tab writes a newer keyfile right after this tab's first read of
  // the entry: a second read would see another revision than the first.
  const read = storage.getItem;
  let reads = 0;
  storage.getItem = (key) => {
    const value = read.call(storage, key);
    if (key === KEYFILE && (reads += 1) === 1) values.set(KEYFILE, "fixture-keyfile-a-newer");
    return value;
  };
  await adapter.savePreviousNetworkKeyfile();
  storage.getItem = read;
  assert.equal(reads, 1, "the entry is read once for the export");
  assert.deepEqual(exported, ["fixture-keyfile-a"]);

  // The file holds revision a, so the newer one stored now is not removed.
  assert.throws(() => adapter.askToDiscardPreviousNetworkWallet(), /wallet has changed/);
  await assert.rejects(adapter.discardPreviousNetworkWallet(), /wallet has changed/);
  assert.equal(values.get(KEYFILE), "fixture-keyfile-a-newer");
});

test("requests issued ahead are handed out only by the wallet that issued them", async () => {
  const NEXT = "glass_next_request";
  const kept = (session) => JSON.parse(session.get(NEXT));
  // A tab opens wallet a and issues its requests ahead, under its identity.
  const sharedDb = new Map();
  const first = harness({ sharedDb });
  await first.adapter.unlockStored();
  const ofA = kept(first.session);
  assert.equal(ofA.owner, ownerA);
  assert.ok(ofA.requests.length > 0);
  assert.ok(ofA.requests.every((request) => first.requestOwners.get(request) === ownerA));

  // Another tab replaces the wallet with b and opens it. This tab's storage
  // still holds the requests of a.
  first.replaceInAnotherTab(ownerB);
  const other = harness({ sharedValues: first.values, currentOwner: ownerB, sharedDb });
  await other.adapter.unlockStored();

  // Reloaded, and before it has opened the wallet, this tab hands out none
  // of them, and drops them.
  const reloaded = harness({ sharedValues: first.values, currentOwner: ownerB, tabSession: first.session, sharedDb });
  assert.equal(await reloaded.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.has(NEXT), false);

  // Nor once it has opened wallet b: what it then keeps and hands out is b's.
  first.session.set(NEXT, JSON.stringify(ofA));
  await reloaded.adapter.unlockStored();
  const ofB = kept(first.session);
  assert.equal(ofB.owner, ownerB);
  assert.ok(ofB.requests.every((request) => reloaded.requestOwners.get(request) === ownerB));
  const handed = await reloaded.adapter.takeIssuedRequest();
  assert.equal(reloaded.requestOwners.get(handed), ownerB);

  // Requests kept by a build that recorded no owner are dropped as well
  // (once the request issued behind the one just handed out is kept).
  await reloaded.adapter.createLightningInvoice();
  first.session.set(NEXT, JSON.stringify({ requests: ofA.requests, courier: ofA.courier, chain: ofA.chain }));
  assert.equal(await reloaded.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.has(NEXT), false);

  // The same wallet's requests survive a reload, and are handed out before
  // this tab has opened it, once its keyfile is read as that wallet's.
  const againDb = new Map();
  const again = harness({ sharedDb: againDb });
  await again.adapter.unlockStored();
  const own = kept(again.session).requests;
  const same = harness({ sharedValues: again.values, tabSession: again.session, sharedDb: againDb });
  assert.equal(await same.adapter.takeIssuedRequest(), own[0]);
  // Two takers at once get two requests.
  const both = await Promise.all([same.adapter.takeIssuedRequest(), same.adapter.takeIssuedRequest()]);
  assert.deepEqual(both, [own[1], own[2]]);

  // Where the copy shared between tabs cannot be read, the wallet stored
  // cannot be told from a newer one there: nothing is handed out, and
  // nothing is dropped.
  const unreadDb = new Map();
  const unread = harness({ sharedDb: unreadDb });
  await unread.adapter.unlockStored();
  const before = unread.session.get(NEXT);
  unreadDb.failReads = 3;
  assert.equal(await unread.adapter.takeIssuedRequest(), null);
  assert.equal(unread.session.get(NEXT), before);
  const next = kept(unread.session).requests[0];
  assert.equal(await unread.adapter.takeIssuedRequest(), next);
});

test("a tab with a wallet open hands out no request of a wallet another tab has replaced", async () => {
  const NEXT = "glass_next_request";
  for (const heard of [true, false]) {
    const sharedDb = new Map();
    const open = harness({ sharedDb });
    await open.adapter.unlockStored();
    const ofA = JSON.parse(open.session.get(NEXT)).requests;
    assert.ok(ofA.length > 1);

    // Another tab saves the same wallet: its keyfile is other bytes, the
    // wallet the same one, and its requests are still handed out.
    open.values.set(KEYFILE, "fixture-keyfile-a-newer");
    assert.equal(await open.adapter.takeIssuedRequest(), ofA[0]);

    // Another tab replaces the wallet with b. Nothing has told this tab,
    // which still has a open: the keyfile itself says whose it is. With
    // `heard` the replacement shows in this tab's localStorage. Without, it
    // is only in the copy shared between tabs, which is the newer, as the
    // wallet's lock would find. Either way none of a's requests is handed
    // out, and they are dropped.
    // The other tab writes under the wallet's lock, as every tab does.
    await open.runLocked(async () => (heard ? open.replaceInAnotherTab(ownerB) : open.shareFromAnotherTab(ownerB)));
    assert.equal(open.adapter.metadata.identity, ownerA);
    assert.equal(await open.adapter.takeIssuedRequest(), null);
    assert.equal(open.session.has(NEXT), false);
    assert.equal(await open.adapter.storedOwner(), ownerB);

    // Its next wallet call opens b, whose requests it then issues and hands out.
    await open.adapter.createLightningInvoice();
    assert.equal(open.adapter.metadata.identity, ownerB);
    const handed = await open.adapter.takeIssuedRequest();
    assert.equal(open.requestOwners.get(handed), ownerB);
  }
});

test("a request issued ahead and the owner it is shown for come from one check", async () => {
  const sharedDb = new Map();
  const open = harness({ sharedDb });
  await open.adapter.unlockStored();
  const ahead = JSON.parse(open.session.get("glass_next_request")).requests;

  // The check reads the stored wallet once. Taking a request afterwards
  // reads nothing more: with the shared copy unreadable, and with another
  // wallet stored since, it still gives the request of the owner checked.
  const check = await open.adapter.checkStored();
  assert.equal(check.owner, ownerA);
  await open.runLocked(async () => open.shareFromAnotherTab(ownerB));
  sharedDb.failReads = 100;
  const taken = check.take();
  assert.equal(taken, ahead[0]);
  assert.equal(open.requestOwners.get(taken), ownerA);
  sharedDb.failReads = 0;

  // The next check finds wallet b, and gives none of a's: nothing, or a
  // request b has issued since.
  const next = await open.adapter.checkStored();
  assert.equal(next.owner, ownerB);
  assert.notEqual(open.requestOwners.get(next.take()), ownerA);

  // A check that could not tell the owner gives nothing to take.
  sharedDb.failReads = 100;
  const unknown = await open.adapter.checkStored();
  assert.equal(unknown.owner, undefined);
  assert.equal(unknown.take(), null);
});

test("no request of a wallet made before the network restarted is handed out", async () => {
  const NEXT = "glass_next_request";
  // A tab opens the wallet and issues its requests ahead.
  const sharedDb = new Map();
  const first = harness({ sharedDb });
  await first.adapter.unlockStored();
  const ofA = first.session.get(NEXT);
  assert.ok(JSON.parse(ofA).requests.length > 0);

  // The deployment restarts as another network: the same keyfile is stored,
  // the same wallet with the same chain and courier, and its addresses are
  // the abandoned network's. Reloaded, the tab hands out none of them
  // before it tries to open the wallet, and drops them.
  const restarted = harness({ sharedValues: first.values, tabSession: first.session, sharedDb, previousNetwork: true });
  assert.equal(await restarted.adapter.storedOwner(), null);
  assert.equal(await restarted.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.has(NEXT), false);

  // Nor after the open has refused the keyfile.
  first.session.set(NEXT, ofA);
  await assert.rejects(restarted.adapter.unlockStored());
  assert.equal(await restarted.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.has(NEXT), false);
});

test("no wallet call runs while the copy shared between tabs cannot be read", async () => {
  const UNREAD = (error) => error.code === "WalletUnreconciled";
  // This tab has wallet a open, and its faucet requests kept. Another tab
  // has replaced a with b and shared b's keyfile; this tab's localStorage
  // still reads a's.
  const stale = async () => {
    const sharedDb = new Map();
    const open = harness({ sharedDb });
    await open.adapter.unlockStored();
    const welcome = await open.adapter.faucetRequest();
    const claim = await open.adapter.faucetRequest({ provider: "github" });
    assert.equal(open.requestOwners.get(welcome), ownerA);
    assert.equal(open.requestOwners.get(claim), ownerA);
    await open.runLocked(async () => open.shareFromAnotherTab(ownerB));
    assert.equal(open.adapter.metadata.identity, ownerA);
    const issued = () => open.requestOwners.size;
    return { sharedDb, open, issued, before: issued(), ofB: sharedDb.get("latest"), kept: open.values.get(KEYFILE) };
  };
  const calls = {
    "a call on the wallet": (adapter) => adapter.getBalance(),
    "a new request": (adapter) => adapter.createRequest(5, "note"),
    "an invoice": (adapter) => adapter.createLightningInvoice(),
    "the kept welcome request": (adapter) => adapter.faucetRequest(),
    "a kept claim request": (adapter) => adapter.faucetRequest({ provider: "github" }),
  };

  // While the shared copy cannot be read, no call runs on wallet a: nothing
  // is signed or saved from it, no address of it is issued, and none it
  // kept is handed out. Neither copy is touched.
  for (const [name, call] of Object.entries(calls)) {
    const { sharedDb, open, issued, before, ofB, kept } = await stale();
    sharedDb.failReads = 100;
    await assert.rejects(call(open.adapter), UNREAD, name);
    assert.equal(await open.adapter.takeIssuedRequest(), null, name);
    assert.equal(issued(), before, name);
    assert.equal(open.values.get(KEYFILE), kept, name);
    assert.deepEqual(sharedDb.get("latest"), ofB, name);
    assert.equal(open.adapter.metadata.identity, ownerA, name);
  }

  // A read that fails and then succeeds is tried again within the call: the
  // copies are settled, wallet b is opened, and what the call gives is b's.
  for (const [name, call] of Object.entries(calls).slice(1)) {
    const { sharedDb, open, ofB } = await stale();
    sharedDb.failReads = 2;
    const given = await call(open.adapter);
    assert.equal(open.requestOwners.get(given.encoded_invoice ?? given), ownerB, name);
    assert.equal(open.adapter.metadata.identity, ownerB, name);
    assert.equal(open.values.get(KEYFILE), ofB.hex, name);
  }

  // A stored wallet does not open while the shared copy cannot be read, and
  // does once it can.
  const unreadDb = new Map();
  const first = harness({ sharedDb: unreadDb });
  unreadDb.failReads = 100;
  await assert.rejects(first.adapter.unlockStored(), UNREAD);
  assert.equal(first.requestOwners.size, 0);
  assert.equal(first.session.has("glass_next_request"), false);
  unreadDb.failReads = 0;
  await first.adapter.unlockStored();
  assert.equal(first.adapter.metadata.identity, ownerA);
});

test("a store that does not open is tried again, and is not taken for a browser without one", async () => {
  const NEXT = "glass_next_request";
  const UNREAD = (error) => error.code === "WalletUnreconciled";
  // A tab opens wallet a and issues its requests ahead. Another tab then
  // saves wallet b in the shared store; localStorage still reads a's.
  const sharedDb = new Map();
  const first = harness({ sharedDb });
  await first.adapter.unlockStored();
  const ofA = first.session.get(NEXT);
  await first.runLocked(async () => first.shareFromAnotherTab(ownerB));

  // Reloaded, the tab cannot open the store. That is not a browser without
  // one: this tab's copy is not taken for the latest, none of a's requests
  // is handed out, and the wallet does not open.
  const reloaded = harness({ sharedValues: first.values, currentOwner: ownerB, tabSession: first.session, sharedDb });
  sharedDb.failOpens = 100;
  assert.equal(await reloaded.adapter.storedOwner(), undefined);
  assert.equal(await reloaded.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.get(NEXT), ofA);
  await assert.rejects(reloaded.adapter.unlockStored(), UNREAD);

  // An open that fails and then succeeds is tried again: wallet b is found,
  // a's requests are dropped, and b opens.
  sharedDb.failOpens = 2;
  assert.equal(await reloaded.adapter.storedOwner(), ownerB);
  assert.equal(await reloaded.adapter.takeIssuedRequest(), null);
  assert.equal(first.session.has(NEXT), false);
  sharedDb.failOpens = 1;
  await reloaded.adapter.unlockStored();
  assert.equal(reloaded.adapter.metadata.identity, ownerB);
  assert.equal(reloaded.requestOwners.get(await reloaded.adapter.takeIssuedRequest()), ownerB);

  // A browser with no IndexedDB has one copy, its own: the wallet opens
  // from it, and its requests are issued and handed out.
  const alone = harness();
  await alone.adapter.unlockStored();
  const ahead = JSON.parse(alone.session.get(NEXT)).requests;
  assert.equal(await alone.adapter.takeIssuedRequest(), ahead[0]);
  assert.equal(alone.requestOwners.get(await alone.adapter.createRequest(5, "note")), ownerA);
});

test("a request issued ahead is not handed out once an older file of its wallet is stored", async () => {
  const NEXT = "glass_next_request";
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const ahead = JSON.parse(app.session.get(NEXT)).requests;
  assert.ok(ahead.length > 1);
  // Another tab restores an older file of the same wallet: it holds only
  // the first of these addresses.
  app.keyfileHolds("fixture-keyfile-older", [ahead[0]]);
  app.values.set(KEYFILE, "fixture-keyfile-older");
  const check = await app.adapter.checkStored();
  assert.equal(check.owner, ownerA);
  assert.equal(check.holds(ahead[0]), true);
  assert.equal(check.holds(ahead[1]), false);
  // The one it holds is handed out; the others are dropped, not handed out.
  assert.equal(check.take(), ahead[0]);
  const kept = JSON.parse(app.session.get(NEXT) ?? "null");
  assert.ok(!kept || kept.requests.every((request) => !ahead.slice(1).includes(request)));
});

test("contact asks send only receiving addresses held by the reconciled wallet", async () => {
  const app = harness({ sharedDb: new Map() });
  await app.adapter.unlockStored();
  const { encoded_invoice: request } = await app.adapter.createLightningInvoice();
  assert.deepEqual(await app.adapter.sendRequest("contact", request), { to: "contact", request });
  app.shareFromAnotherTab(ownerB);
  await assert.rejects(app.adapter.sendRequest("contact", request), { code: "RequestAddressMissing" });
});
