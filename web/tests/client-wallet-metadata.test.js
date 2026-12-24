import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { readTipBatch, tipBatchTotal } from "../client/src/tip-batch.js";
import { createWalletMetadata, formerNetworkScopes, TIP_BATCH_KEY } from "../client/src/wallet-metadata.js";
import { requireView, sameView, walletChanged } from "../client/src/wallet-view.js";

// The view of the wallet `adapter` has open, as a screen reads it with the
// balance: what its wallet-scoped calls take.
const viewOf = async (adapter) => (await adapter.getBalance()).view;

const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8"), { loader: "js", format: "cjs" }).code;
const KEYFILE = "glass_wallet_keyfile";
const ownerA = "a".repeat(64);
const ownerB = "b".repeat(64);
const ownerC = "c".repeat(64);
const scope = ["local", "fixture-network-id"];
const HANDOFF_FILE_LIMIT = 512;
const fixtureWalletStates = new WeakMap();

// The names service's calls a fixture wallet answers, each recorded with
// the identity of the wallet asked (`nameCalls`).
const NAME_CALLS = ["names_status", "resolve_handle", "forget_handle", "tips", "refresh_tips", "take_back", "name_login_url", "register_name", "name_account", "top_up_bundles", "recover_issued", "waiting_tips", "claim_tips", "collect_payouts", "collect_owed", "tip"];

// `driver`: "real" runs the app's own wallet driver (wallet-driver.js), as
// tips need, over the fixture's lock; otherwise a stand-in runs each call.
// Another tab of the same browser is a harness given the first one's
// `sharedValues` (its localStorage), `lock` (the Web Lock both take) and,
// where the test has one, `sharedDb` (the keyfile store shared between
// tabs; none: the browser has no IndexedDB). `morps`: the network's
// `morps_key`, with `keysUrl`, the key directory's address a build defines
// (`MORPS_KEYS_URL`; none: the app runs unbuilt); the keys it installs are
// recorded in `morpsKeys`.
function harness({ stored = true, sharedValues = null, currentOwner = ownerA, courier = null, chosenCourier = null, previousNetwork = false, sharedDb = null, share = null, desktop = false, tabSession = null, restoredOwner = ownerB, driver = null, lock: sharedLock = null, names = null, nameAnswers = {}, blockStorageRemove = false, blockSession = false, failLocks = null, blockLocalStorage = false, initError = null, runTimers = [], morps = null } = {}) {
  const lock = sharedLock ?? { tail: Promise.resolve(), holding: false };
  // The files whose download was started (`downloadHandoff`), by name.
  const downloads = [];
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
  let failSequenceWrite = 0;
  // Whether a write of this keyfile text fails, for a full localStorage.
  let failKeyfileWrite = null;
  // Reads of the keyfile that fail, and how many are set to fail once a
  // restore's keyfile has been checked (the next read is the lock's own).
  let failKeyfileReads = 0;
  let failReadsAfterCheck = 0;
  let refuseHeld = false;
  let failKeyfileReadAt = null;
  let persistRequests = false;
  let claimReadsBlocked = false, claimWritesBlocked = false, requestFailure = null, sessionFull = false;
  let restoreWritesBlocked = false, couriersWritesBlocked = false, couriersReadsBlocked = false;
  // The identities the next restores give, in turn (else `restoredOwner`);
  // whether the next names call also saves a revision of the keyfile.
  const imports = [];
  let reviseNext = false;
  const locks = [];
  const courierCalls = [], contactCouriers = [], fetched = [], morpsKeys = [];
  const nameCalls = [];
  const values = sharedValues ?? new Map(stored ? [[KEYFILE, "fixture-keyfile-a"]] : []);
  if (!fixtureWalletStates.has(values)) fixtureWalletStates.set(values, { nextRequest: 0, requestOwners: new Map(), history: new Map(), incoming: new Map(), keyfileOwners: new Map(), keyfileCopies: new Map(), appData: new Map(), walletCalls: [] });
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
      if (key === KEYFILE && failKeyfileReadAt !== null && --failKeyfileReadAt === 0) {
        failKeyfileReadAt = null;
        throw new DOMException("Local storage read failed", "SecurityError");
      }
      if (key === KEYFILE && failKeyfileReads > 0) {
        failKeyfileReads -= 1;
        throw new DOMException("Local storage read failed", "SecurityError");
      }
      if (registryReadsBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new Error("Registry reads blocked");
      if (claimReadsBlocked && key.startsWith("glass_faucet_claim_request:")) throw new Error("Claim cache reads blocked");
      if (couriersReadsBlocked && key.includes("glass_x_couriers")) throw new Error("Courier reads blocked");
      return values.get(key) ?? null;
    },
    setItem(key, value) {
      if (key === KEYFILE && failKeyfileWrite?.(String(value))) throw new DOMException("Local storage is full", "QuotaExceededError");
      if (failSequenceWrite && key === "glass_keyfile_seq") {
        failSequenceWrite -= 1;
        throw new DOMException("Local storage is full", "QuotaExceededError");
      }
      if (registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) throw new DOMException("Wallet registry is full", "QuotaExceededError");
      if (claimWritesBlocked && key.startsWith("glass_faucet_claim_request:")) throw new DOMException("Claim cache is full", "QuotaExceededError");
      if (restoreWritesBlocked && key.includes("glass_x_restore")) throw new DOMException("Metadata is full", "QuotaExceededError");
      if (couriersWritesBlocked && (key === "glass_couriers" || key.includes("glass_x_couriers"))) throw new DOMException("Couriers are full", "QuotaExceededError");
      if (key.startsWith("glass_wallet_metadata:v1:")) metadataWrites.push({ key, holding: lock.holding });
      values.set(key, String(value));
    },
    removeItem: key => {
      if (blockStorageRemove) throw new DOMException("Storage removal blocked", "SecurityError");
      values.delete(key);
    },
  };
  let manager;
  const observed = [];
  // The contents of each keyfile handed over as a file.
  const exported = [];
  const timers = [];
  const receivedHandoffs = [];
  const storedOwner = () => keyfileOwners.get(values.get(KEYFILE)) ?? current;
  // Which copy of its wallet each keyfile is (`knowKeyfile`'s `copy`):
  // another tab's restore of the same words, or an import of its file, is
  // another copy, of the same identity. Shared by the tabs of a browser, as
  // the keyfile is.
  const keyfileCopies = fixture.keyfileCopies;
  const storedCopy = () => keyfileCopies.get(values.get(KEYFILE)) ?? "copy-1";
  const instance = (identity, copy = storedCopy()) => ({
    identity: () => identity,
    instance: () => copy,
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
      if (persistRequests) {
        const hex = `fixture-keyfile-after-${value}`;
        keyfileOwners.set(hex, identity);
        storage.setItem(KEYFILE, hex);
      }
      return value;
    },
    addresses: () => [...requestOwners].filter(([, owner]) => owner === identity).map(([request]) => request),
    with_courier: (value, courier) => { courierCalls.push({ value, courier }); return value; },
    with_terms: (value) => value,
    set_contacts_courier: async (id, courier) => { contactCouriers.push({ id, courier }); },
    set_collect_couriers: () => {},
    contacts_courier: () => undefined,
    contacts: () => [],
    // The wallet's app data, by identity; `walletCalls` records its writes
    // and the exports, in order.
    app_data: () => fixture.appData.get(identity) ?? "",
    // `failAppData`: the wallet's storage refuses the update, and it is rolled back.
    set_app_data: async (data) => {
      if (fixture.failAppData) throw new Error("storage refused the update");
      fixture.walletCalls.push({ set_app_data: data }); fixture.appData.set(identity, data);
    },
    // The calls a stale view must never reach, each recorded.
    mnemonic: () => { fixture.walletCalls.push({ mnemonic: identity }); return "fixture words"; },
    rename_contact: (id, name) => { fixture.walletCalls.push({ rename_contact: [id, name] }); },
    send_contact_request: async (id) => { fixture.walletCalls.push({ send_contact_request: id }); return { request: "sent", hash: "hash" }; },
    prepare_handoff: async (id) => { fixture.walletCalls.push({ prepare_handoff: String(id) }); return "sealed"; },
    mark_handoff_shared: (id) => { fixture.walletCalls.push({ mark_handoff_shared: String(id) }); },
    faucet_tokens: () => { fixture.walletCalls.push({ faucet_tokens: identity }); return []; },
    withdrawal_states: () => { fixture.walletCalls.push({ withdrawal_states: identity }); return []; },
    export_keyfile: () => { fixture.walletCalls.push({ export_keyfile: fixture.appData.get(identity) ?? "" }); return new TextEncoder().encode(values.get(KEYFILE)); },
    history: () => fixture.history.get(identity) ?? [],
    tip_batch_ids: () => [],
    tip_many: async (id, rows) => {
      assert.ok(lock.holding, "batch spending runs under the wallet lock");
      nameCalls.push([identity, "tip_many", id, rows]);
      return [1];
    },
    incoming: () => fixture.incoming.get(identity) ?? [],
    failed_incoming: () => [],
    receive: async (text) => {
      assert.ok(lock.holding, "handoffs are received under the wallet lock");
      receivedHandoffs.push(text);
      // `receiveError`: the wallet refuses the handoff with this message.
      if (fixture.receiveError) throw new Error(fixture.receiveError);
      return { received: [] };
    },
    reopen: async () => { if (!values.has(KEYFILE)) throw new Error("no wallet at localStorage[glass_wallet_keyfile]"); return instance(storedOwner()); },
    ...Object.fromEntries(NAME_CALLS.map(call => [call, async (...args) => {
      assert.ok(lock.holding, "names calls run under the wallet lock");
      nameCalls.push([identity, call, ...args]);
      // An ordinary save of the same wallet's next revision.
      if (reviseNext) {
        reviseNext = false;
        const hex = `${values.get(KEYFILE)}'`;
        keyfileOwners.set(hex, identity);
        storage.setItem(KEYFILE, hex);
      }
      if (call in nameAnswers) return nameAnswers[call];
      return call === "tips" ? [] : call === "tip" ? { ids: [1] } : { ok: true };
    }])),
  });
  // A restore's keyfile: the next identity `imports` names, as its own
  // keyfile, else `restoredOwner`'s. An Error there is a file the wasm
  // refuses. An entry `{ identity, copy }` is a restore of that wallet as
  // another copy of it: a keyfile of its own, under a new instance.
  const restoredKeyfile = () => {
    const next = imports.shift();
    if (next instanceof Error) throw next;
    const identity = typeof next === "object" && next ? next.identity : next;
    const copy = typeof next === "object" && next ? next.copy : null;
    const hex = identity ? `fixture-keyfile-${identity[0]}${copy ? `-${copy}` : ""}` : "fixture-restored-keyfile";
    keyfileOwners.set(hex, identity ?? restoredOwner);
    if (copy) keyfileCopies.set(hex, copy);
    return hex;
  };
  // Whether the wasm is in: nothing of it can be called before.
  let wasmIn = false;
  // The page's own listeners, by event type.
  const windowListeners = {};
  // What the adapter gives the gift claims, `signSweep` among them.
  let giftDeps = null;
  const GlassWallet = {
    exists: () => values.has(KEYFILE),
    set_morps_keys: (keys) => morpsKeys.push(keys),
    load_prover() {},
    // Whose wallet the keyfile `stored` is, whatever network it was made on.
    keyfile_identity: (stored) => {
      if (!wasmIn) throw new TypeError("wasm is not loaded");
      if (!keyfileOwners.has(stored)) keyfileOwners.set(stored, current);
      return keyfileOwners.get(stored);
    },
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
    // `keyfileWords`: the words of a keyfile that has its own.
    stored_mnemonic: () => {
      // `null` words: a keyfile that does not parse.
      const words = fixture.keyfileWords?.get(values.get(KEYFILE));
      if (words === null) throw new Error("keyfile is not a valid wallet");
      return words ?? "fixture words";
    },
    // `previousNetwork`: the stored keyfile reads but was made on another
    // network, so it does not open.
    open: async () => {
      if (!values.has(KEYFILE)) throw new Error("no wallet at localStorage[glass_wallet_keyfile]");
      if (previousNetwork) throw new Error("this wallet was made on network a");
      return instance(storedOwner());
    },
    network_id: () => scope[1],
    stored_on_other_network: () => previousNetwork && values.has(KEYFILE),
    previous_network_keyfile: (network, stored) => (previousNetwork ? new TextEncoder().encode(stored) : undefined),
    create: async () => {
      keyfileOwners.set("fixture-created-keyfile", current);
      storage.setItem(KEYFILE, "fixture-created-keyfile");
      return { wallet: instance(current), mnemonic: "fixture words" };
    },
    clear_keyfile: () => storage.removeItem(KEYFILE),
    // A restore's keyfile, checked and handed back as text: nothing is
    // stored. The adapter commits it before it replaces the stored one.
    checked_keyfile(_network, _bytes, replace) {
      // As the wasm, where a test asks: a wallet stored here is replaced
      // only when unused.
      if (refuseHeld && values.has(KEYFILE) && !replace) throw new Error("this browser holds a wallet already");
      failKeyfileReads = failReadsAfterCheck;
      failReadsAfterCheck = 0;
      return restoredKeyfile();
    },
    restored_keyfile: async (_network, _words, replace) => {
      if (refuseHeld && values.has(KEYFILE) && !replace) throw new Error("this browser holds a wallet already");
      return restoredKeyfile();
    },
    parse_request: (network, value) => ({ address: value }),
    gift_address: (network, secret) => `addr-${secret}`,
    max_handoff_file_bytes: () => HANDOFF_FILE_LIMIT,
  };
  const pageListeners = {};
  const context = {
    fetch: async url => { fetched.push(url); return { ok: true, text: async () => "OK", arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer }; }, AbortSignal,
    ...(morps?.keysUrl ? { MORPS_KEYS_URL: morps.keysUrl } : {}),
    module: { exports: {} }, URL, crypto: globalThis.crypto, File: class extends File { constructor(parts, ...rest) { super(parts, ...rest); exported.push(typeof parts[0] === "string" ? parts[0] : new TextDecoder().decode(parts[0])); } }, Date, Math, JSON, Promise, Uint8Array, TextDecoder,
    location: { origin: "https://wallet.test", hostname: "wallet.test" },
    // Shown, unless a test hides it (`page.show`): a hidden tab's calls
    // wait until it is shown (wallet-lock.js).
    document: { visibilityState: "visible", addEventListener(type, listener) { (pageListeners[type] ??= new Set()).add(listener); }, removeEventListener(type, listener) { pageListeners[type]?.delete(listener); }, createElement: () => ({ click() { downloads.push(this.download); } }), getElementById: () => ({ textContent: JSON.stringify({ chain: "local", publisher_key: "publisher", validator: "validator", sequencing: "l1", courier, ...(names ? { names } : {}), ...(morps ? { morps_key: morps.key } : {}) }) }) },
    localStorage: storage,
    // `sessionFull`: this tab's sessionStorage takes no more writes.
    sessionStorage: {
      getItem: key => { if (blockSession) throw new DOMException("Session storage blocked", "SecurityError"); return session.get(key) ?? null; },
      setItem: (key, value) => { if (blockSession) throw new DOMException("Session storage blocked", "SecurityError"); if (sessionFull) throw new DOMException("Session storage is full", "QuotaExceededError"); session.set(key, value); },
      removeItem: key => { if (blockSession) throw new DOMException("Session storage blocked", "SecurityError"); session.delete(key); },
    },
    // `share`: the device's share sheet, taking every file; on a phone or
    // tablet (a coarse pointer) unless `desktop`.
    navigator: { locks: { request(name, ...args) { if (failLocks) return Promise.reject(failLocks()); locks.push(name); return runLocked(args.at(-1)); } }, ...(share ? { canShare: () => true, share } : {}) },
    matchMedia: (query) => ({ matches: query === "(pointer: coarse)" && !desktop }), addEventListener(type, listener) { (windowListeners[type] ??= []).push(listener); },
    // Timers are recorded, never run: `timers` holds each one's delay.
    // `runTimers`: the delays whose timers run at once, as if waited out.
    setTimeout: (fn, ms) => { timers.push(ms); if (runTimers.includes(ms)) setImmediate(fn); return timers.length; }, clearTimeout() {},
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
      // A transaction runs its requests in order, each calling its
      // `onsuccess`, and completes once none is left; a request that fails
      // aborts it, and nothing it wrote stays.
      const db = { transaction(name, mode) {
        const tx = {};
        const queue = [];
        const snapshot = new Map(sharedDb);
        let failed = false;
        let scheduled = false;
        const run = () => {
          while (queue.length && !failed) {
            const { op, req } = queue.shift();
            try {
              req.result = op();
              req.onsuccess?.();
            } catch (error) {
              failed = true;
              for (const key of [...sharedDb.keys()]) if (!snapshot.has(key)) sharedDb.delete(key);
              for (const [key, value] of snapshot) sharedDb.set(key, value);
              tx.error = error;
              queueMicrotask(() => tx.onerror?.());
              return;
            }
          }
          queueMicrotask(() => (queue.length ? run() : tx.oncomplete?.()));
        };
        const enqueue = (op) => {
          const req = {};
          queue.push({ op, req });
          if (!scheduled) {
            scheduled = true;
            queueMicrotask(run);
          }
          return req;
        };
        // `writePlan`: whether each coming write succeeds, in order; then `failWrites`.
        const writeFails = () => (sharedDb.writePlan?.length ? !sharedDb.writePlan.shift() : sharedDb.failWrites > 0 && (sharedDb.failWrites -= 1, true));
        tx.objectStore = () => ({
          get: key => enqueue(() => {
            // `readPlan`: whether each coming read succeeds, in order; then `failReads`.
            const planned = mode === "readonly" && sharedDb.readPlan?.length ? sharedDb.readPlan.shift() : null;
            const fails = planned === null ? mode === "readonly" && sharedDb.failReads > 0 && (sharedDb.failReads -= 1, true) : !planned;
            if (fails) throw new Error("shared copy unreadable");
            // A read-only transaction reads the store as it was when it
            // began. `onRead`: what another tab does right after this read.
            const value = (mode === "readonly" ? snapshot : sharedDb).get(key);
            sharedDb.onRead?.(key);
            return value;
          }),
          // `failWrites`: that many writes fail.
          // `rejectKeyfile`: the keyfile is not kept, and small records are.
          put: (value, key) => enqueue(() => { if ((key === "latest" && sharedDb.rejectKeyfile) || writeFails()) throw new Error("shared copy unwritable"); sharedDb.set(key, value); return key; }),
          delete: key => enqueue(() => { if (writeFails()) throw new Error("shared copy unwritable"); sharedDb.delete(key); }),
        });
        return tx;
      } };
      const pending = { result: db };
      queueMicrotask(() => pending.onsuccess());
      return pending;
    } } : undefined,
    require(name) {
      if (name === "./wallet-proxy.js") return { __esModule: true, default: async () => { const error = initError?.(); if (error) throw error; wasmIn = true; }, GlassWallet };
      if (name.endsWith(".wasm")) return { __esModule: true, default: "/fixture.wasm" };
      if (name === "./demo.js") return { startingBalance: () => 0 };
      if (name === "./faucet-providers.js") return require("../client/src/faucet-providers.js");
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./tip-batch.js") return require("../client/src/tip-batch.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./metrics.js") return { milestone() {} };
      if (name === "./previous-network.js") return require("../client/src/previous-network.js");
      if (name === "./publication-retry.js") return { createPublicationRetries: () => ({}) };
      if (name === "./app-data.js") return require("../client/src/app-data.js");
      if (name === "./given-gifts.js") return require("../client/src/given-gifts.js");
      if (name === "./gift-claims.js") return { createGiftClaims: (deps) => { giftDeps = deps; return {}; }, isGiftSecret: () => false };
      if (name === "./wallet-metadata.js") return { formerNetworkScopes, TIP_BATCH_KEY, createWalletMetadata(options) { manager = createWalletMetadata(options); return manager; } };
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./wallet-lock.js") return require("../client/src/wallet-lock.js");
      if (name === "./wallet-driver.js" && driver === "real") return require("../client/src/wallet-driver.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./wallet-driver.js") return { createWalletDriver({ locked, getWallet, viewOf }) {
        // `bound` as the driver's: the turn runs only while the wallet open
        // is the one the view names.
        const bound = (view, fn) => {
          let expected;
          try { expected = requireView(view); } catch (e) { return Promise.reject(e); }
          return locked(() => {
            const w = getWallet();
            if (!w) throw new Error("Wallet is locked");
            if (!sameView(viewOf(w), expected)) throw walletChanged();
            return fn(w);
          });
        };
        return { serialized: fn => locked(fn), bound, requireWallet: () => getWallet(), cycle: async () => {} };
      } };
      return require(name);
    },
  };
  vm.createContext(context);
  // `failAccess`: that many reads of `indexedDB` itself throw. (Defined
  // inside the context: a getter on the sandbox object that throws reads
  // there as `undefined`.)
  if (sharedDb?.failAccess) {
    context.__failAccess = () => {
      if (sharedDb.failAccess > 0) { sharedDb.failAccess -= 1; throw new DOMException("The operation is insecure", "SecurityError"); }
    };
    vm.runInContext("{ const db = indexedDB; const gate = __failAccess; Object.defineProperty(globalThis, 'indexedDB', { configurable: true, get() { gate(); return db; } }); }", context);
  }
  // `blockLocalStorage`: reaching for `localStorage` throws, as in a browser
  // that blocks website storage.
  if (blockLocalStorage) {
    context.__blockStorage = () => { throw new DOMException("The operation is insecure.", "SecurityError"); };
    vm.runInContext("{ const block = __blockStorage; Object.defineProperty(globalThis, 'localStorage', { configurable: true, get() { block(); } }); }", context);
  }
  vm.runInContext(code, context);
  return {
    downloads,
    adapter: context.module.exports, observed, exported, storage, values, session, locks, courierCalls, contactCouriers, fetched, morpsKeys, requestOwners, metadataWrites, runLocked, fixture, timers, nameCalls, lock, sharedDb,
    receivedHandoffs,
    isLocked: () => lock.holding,
    // The tab shown or hidden, as the browser tells it.
    page: {
      show(shown) {
        context.document.visibilityState = shown ? "visible" : "hidden";
        for (const listener of [...(pageListeners.visibilitychange ?? [])]) listener();
      },
    },
    blockRestoreWrites(blocked) { restoreWritesBlocked = blocked; },
    blockCouriersWrites(blocked) { couriersWritesBlocked = blocked; },
    blockCouriersReads(blocked) { couriersReadsBlocked = blocked; },
    // Restore `identity` from a keyfile through this tab's adapter; with
    // `copy`, as another copy of that wallet (a new keyfile instance).
    restoreAs(identity, copy = null) { imports.push(copy && !(identity instanceof Error) ? { identity, copy } : identity); return context.module.exports.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) }); },
    reviseOnNextCall() { reviseNext = true; },
    // The wallet another tab installed, as this tab's next reopen finds it.
    follow(identity) { current = identity; },
    blockRegistryWrites(blocked) { registryWritesBlocked = blocked; },
    blockRegistryReads(blocked) { registryReadsBlocked = blocked; },
    blockClaimReads(blocked) { claimReadsBlocked = blocked; },
    blockClaimWrites(blocked) { claimWritesBlocked = blocked; },
    failNextSequenceWrite(times = 1) { failSequenceWrite = times; },
    failKeyfileWrites(matching) { failKeyfileWrite = matching; },
    failKeyfileReadsAfterCheck(times = 1) { failReadsAfterCheck = times; },
    refuseHeldRestores() { refuseHeld = true; },
    // The nth read of the keyfile from now fails, once.
    failKeyfileReadAt(n) { failKeyfileReadAt = n; },
    keyfileWords(hex, words) { (fixture.keyfileWords ??= new Map()).set(hex, words); },
    persistIssuedRequests() { persistRequests = true; },
    // Another tab changed localStorage: `key`, or the whole store with null.
    storageEvent(key) { for (const listener of windowListeners.storage ?? []) listener({ key }); },
    signSweep: (...args) => giftDeps.signSweep(...args),
    knowKeyfile(hex, owner, copy) { keyfileOwners.set(hex, owner); if (copy) keyfileCopies.set(hex, copy); },
    failNextRequest(error = new Error("Could not save the issued address")) { requestFailure = error; },
    fillSession(full = true) { sessionFull = full; },
    // The addresses the keyfile text `stored` holds, as a file saved before
    // others were issued would.
    keyfileHolds(stored, addresses) { (fixture.keyfileAddresses ??= new Map()).set(stored, addresses); },
    receive(request) { fixture.history.set(current, [...(fixture.history.get(current) ?? []), { direction: "received", counterparty: request }]); },
    preconfirm(request) { fixture.incoming.set(current, [...(fixture.incoming.get(current) ?? []), { address: request }]); },
    // Another tab replaced the wallet, as every tab saves: in localStorage,
    // which this tab has heard, and in the copy shared between tabs.
    // `copy`: another copy of that wallet (a restore of its words, an
    // import of its file), the same identity under a new keyfile instance.
    replaceInAnotherTab(identity, { copy = null } = {}) {
      current = identity;
      const hex = `fixture-keyfile-${identity[0]}${copy ? `-${copy}` : ""}`;
      keyfileOwners.set(hex, identity);
      if (copy) keyfileCopies.set(hex, copy);
      storage.setItem(KEYFILE, hex);
      if (sharedDb?.has("latest")) sharedDb.set("latest", { hex, seq: sharedDb.get("latest").seq + 1 });
    },
    // Another tab replaced the wallet and shared its keyfile between tabs,
    // and this tab's localStorage has not heard: it still reads the old one.
    // `copy`: another copy of that wallet (a restore of its words, an
    // import of its file), the same identity.
    shareFromAnotherTab(identity, copy) {
      current = identity;
      const hex = `fixture-keyfile-${identity[0]}-shared${copy ? `-${copy}` : ""}`;
      keyfileOwners.set(hex, identity);
      if (copy) keyfileCopies.set(hex, copy);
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
  const earlier = await app.adapter.createRequest(await viewOf(app.adapter));
  await app.adapter.getBalance();
  const before = app.requestOwners.size;
  assert.equal(await app.adapter.faucetRequest({ provider: "github", reuse: earlier }), earlier);
  assert.equal(app.storage.getItem("glass_faucet_claim_request:github"), earlier);
  assert.equal(app.requestOwners.size, before);

  const newerHint = await app.adapter.createRequest(await viewOf(app.adapter));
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
  const ahead = await app.adapter.takeIssuedRequest();
  assert.ok(ahead, "requests are issued ahead as the wallet opens");
  await app.adapter.setCourier(await viewOf(app.adapter), "https://chosen-courier.test/");
  assert.equal(JSON.stringify(app.contactCouriers), '[{"courier":"https://chosen-courier.test"}]', "all contacts at once, as the wallet's own");
  assert.equal(app.courierCalls.at(-1).courier, "https://chosen-courier.test", "the requests issued ahead name it too");
  await app.adapter.contactBook.setCourier(await viewOf(app.adapter), 7, "https://contact-courier.test/");
  assert.equal(JSON.stringify(app.contactCouriers.at(-1)), '{"id":7,"courier":"https://contact-courier.test"}', "one contact alone");
  const calls = app.contactCouriers.length;
  await app.adapter.setCourier(await viewOf(app.adapter), null);
  assert.equal(JSON.stringify(app.contactCouriers.slice(calls)), '[{}]', "none: the cards name no courier, and every contact is told");
  assert.equal(app.courierCalls.at(-1).courier, undefined, "the wallet's own courier is cleared");
});

test("a courier is checked by its health route, which needs no signature", async () => {
  const app = harness({ courier: "https://network-courier.test" });
  await app.adapter.checkCourier("https://chosen-courier.test/");
  assert.deepEqual(app.fetched, ["https://chosen-courier.test/health"]);
});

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
  // (The lock reads the keyfile, the removals on record and the unused
  // mark.)
  sharedDb.readPlan = [true, true, true, false, false, false];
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

test("a browser handoff import passes unmodified text to the shared wire parser", async () => {
  const { adapter, receivedHandoffs, fixture } = harness();
  await adapter.unlockStored();
  const handoff = `glass-handoff-v1:${"ab".repeat(128)}`;
  const inputs = [handoff, `${handoff}\r\n`, `\ufeff${handoff}`, ` ${handoff}`, `${handoff}\n\n`];
  for (const input of inputs) {
    await adapter.importProof(await viewOf(adapter), new File([input], "any-name.bin"));
  }
  // A placeholder an earlier build shared is recognised, and never parsed.
  const placeholder = new File(["Shielded CSV coin proof for transfer 1\nPlaceholder: recursive proofs are stubs, so this file proves nothing.\n...."], "shielded-csv-coin-proof-1.txt");
  assert.equal((await adapter.importProof(await viewOf(adapter), placeholder)).placeholder, true);
  // A courier payment's proof file for a coin the courier already brought:
  // the wallet refuses it, and the import says so rather than failing.
  fixture.receiveError = "coin already received";
  const again = await adapter.importProof(await viewOf(adapter), new File([handoff], "again.txt"));
  assert.deepEqual([again.alreadyReceived, again.received.length], [true, 0]);
  fixture.receiveError = "handoff is malformed";
  await assert.rejects(adapter.importProof(await viewOf(adapter), new File([handoff], "bad.txt")), /malformed/);
  fixture.receiveError = null;
  inputs.push(handoff, handoff);
  await assert.rejects(adapter.importProof(await viewOf(adapter), new File([new Uint8Array([0xff])], "invalid.txt")), /utf-8/i);
  await assert.rejects(adapter.importProof(await viewOf(adapter), {
    size: HANDOFF_FILE_LIMIT + 1,
    arrayBuffer() { assert.fail("an oversized file must be refused before reading"); },
  }), /Coin proof file is too large/);
  assert.deepEqual(receivedHandoffs, inputs);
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
    // (Saved as every tab saves: shared between tabs too.)
    open.values.set(KEYFILE, "fixture-keyfile-a-newer");
    sharedDb.set("latest", { hex: "fixture-keyfile-a-newer", seq: sharedDb.get("latest").seq + 1 });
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

test("every wallet-scoped call is refused once another copy of the same wallet is put in place", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const issued = app.requestOwners.size;
  const courier = adapter.courier().current;
  // Another tab restores an older backup of the same words: the identity
  // and its metadata stay, the copy does not.
  await app.runLocked(async () => app.shareFromAnotherTab(ownerA, "copy-2"));
  fixture.walletCalls.length = 0;
  const handoff = new File(["glass-handoff-v1:sealed"], "glass-handoff.txt");
  const calls = {
    "the default courier": () => adapter.setCourier(view, "https://other-courier.test"),
    "a contact's courier": () => adapter.contactBook.setCourier(view, 1, "https://other-courier.test"),
    "a new request": () => adapter.createRequest(view, 5, "note"),
    "a handoff file's import": () => adapter.importProof(view, handoff),
    "the backup words": () => adapter.backupWords(view),
    "the wallet file": () => adapter.saveKeyfile(view),
    "a contact's rename": () => adapter.contactBook.rename(view, 1, "Bob"),
    "a contact's request": () => adapter.contactBook.sendRequest(view, 1, 5, "lunch"),
    "a handoff's preparation": () => adapter.prepareHandoff(view, 3),
    "the faucet's tokens": () => adapter.faucetTokens.finish(view, "issuer", "github", [], []),
    "the withdrawals": () => adapter.withdrawals.states(view),
    "a request's status": () => adapter.requestStatus(view, ["fixture-request-1"]),
  };
  for (const [name, call] of Object.entries(calls)) {
    await assert.rejects(call(), (e) => e.walletChanged === true, name);
  }
  assert.deepEqual(fixture.walletCalls, [], "none reached the copy now open");
  assert.deepEqual(app.contactCouriers, []);
  assert.equal(app.requestOwners.size, issued);
  assert.deepEqual(app.receivedHandoffs, []);
  assert.equal(adapter.courier().current, courier, "the courier stays as it was");
  // An unbound call is a mistake, not a call to whichever wallet is open.
  await assert.rejects(adapter.backupWords(), TypeError);
  await assert.rejects(adapter.contactBook.rename(undefined, 1, "Bob"), TypeError);
  // The view read now is the new copy's, and its calls go ahead.
  const now = await viewOf(adapter);
  assert.equal(now.identity, view.identity);
  assert.notEqual(now.instance, view.instance);
  assert.equal(await adapter.backupWords(now), "fixture words");
});

for (const copy of [false, true]) {
  test(`a gift claim begun in one wallet signs nothing once ${copy ? "another copy of it" : "another wallet"} is installed before its signature`, async () => {
    const sharedDb = new Map();
    const app = harness({ sharedDb });
    await app.adapter.unlockStored();
    // The claim began in wallet a, which issued its destination.
    const view = await viewOf(app.adapter);
    const issued = [...app.requestOwners].find(([, owner]) => owner === ownerA)[0];
    // Another tab installs another wallet before the claim's signing turn.
    await app.runLocked(async () => (copy ? app.shareFromAnotherTab(ownerA, "copy-2") : app.shareFromAnotherTab(ownerB)));
    const before = app.requestOwners.size;
    const signed = [];
    await assert.rejects(app.signSweep(view, issued, null, async (destination) => { signed.push(destination); }), (e) => e.walletChanged === true);
    assert.deepEqual(signed, [], "nothing is signed");
    assert.equal(app.requestOwners.size, before, "no destination is chosen in the wallet open now");
    // A claim begun in the wallet open now signs to it.
    await app.signSweep(await viewOf(app.adapter), issued, null, async (destination) => { signed.push(destination); });
    assert.equal(signed.length, 1);
  });
}

test("a prepared handoff is handed out only while the wallet it was prepared in is open", async () => {
  const shared = [];
  const share = async ({ files }) => { shared.push(files[0].name); };
  const sharedDb = new Map();
  const app = harness({ sharedDb, share });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const handoff = await adapter.prepareHandoff(view, 3, { handOver: true });
  // Another tab restores an older backup of the same words: the screen's
  // view and the handoff's still match each other, and name a wallet no
  // longer open.
  await app.runLocked(async () => app.shareFromAnotherTab(ownerA, "copy-2"));
  fixture.walletCalls.length = 0;
  await assert.rejects(adapter.shareHandoff(view, 3, handoff), (e) => e.walletChanged === true);
  assert.deepEqual(shared, [], "the handoff is neither shared nor saved");
  assert.deepEqual(fixture.walletCalls, [], "nor marked shared");
  // Without a prepared handoff nothing is shared: there is no placeholder.
  const now = await viewOf(adapter);
  await adapter.shareHandoff(now, 3);
  assert.deepEqual(shared, [], "nothing is shared without a prepared handoff");
  assert.deepEqual(fixture.walletCalls, [], "nor marked shared");
  // Prepared in the wallet open now, it is shared and marked.
  await adapter.shareHandoff(now, 3, await adapter.prepareHandoff(now, 3, { handOver: true }));
  assert.deepEqual(shared.map((name) => name.replace(/\d{4}-\d{2}-\d{2}/, "<date>")), ["shielded-csv-coin-proof-<date>.txt"]);
  assert.deepEqual(fixture.walletCalls.map((call) => Object.keys(call)[0]), ["prepare_handoff", "mark_handoff_shared"]);
});

test("a courier payment's proof file is the wallet's sealed handoff, and sharing it leaves its delivery alone", async () => {
  const shared = [];
  const share = async ({ files }) => { shared.push({ name: files[0].name, text: await files[0].text() }); };
  const app = harness({ sharedDb: new Map(), share });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  fixture.walletCalls.length = 0;
  const handoff = await adapter.prepareHandoff(view, 3);
  assert.equal(handoff.handOver, false);
  await adapter.shareHandoff(view, 3, handoff);
  assert.deepEqual(shared.map(({ name, text }) => [name.replace(/\d{4}-\d{2}-\d{2}/, "<date>"), text]), [["shielded-csv-coin-proof-<date>.txt", "sealed"]], "the real sealed handoff, not a placeholder");
  assert.deepEqual(fixture.walletCalls.map((call) => Object.keys(call)[0]), ["prepare_handoff"], "the payment is not marked delivered");
  // A handoff prepared for another payment is not shared under this one.
  await adapter.shareHandoff(view, 4, handoff);
  assert.equal(shared.length, 1);
});

test("a desktop browser saves the proof file, even where it offers a share sheet", async () => {
  const shared = [];
  const app = harness({ sharedDb: new Map(), share: async () => { shared.push(true); }, desktop: true });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const handoff = await adapter.prepareHandoff(view, 3, { handOver: true });
  fixture.walletCalls.length = 0;
  await adapter.shareHandoff(view, 3, handoff);
  assert.deepEqual(shared, [], "no share sheet");
  assert.deepEqual(app.downloads.map((file) => file.replace(/\d{4}-\d{2}-\d{2}/, "<date>")), ["shielded-csv-coin-proof-<date>.txt"]);
  assert.deepEqual(fixture.walletCalls.map((call) => Object.keys(call)[0]), ["mark_handoff_shared"], "the download is the delivery");
});

test("a courier payment's share is waited for until its share sheet has closed, outside the wallet's turns", async () => {
  let close;
  const share = () => new Promise((resolve) => { close = resolve; });
  const app = harness({ sharedDb: new Map(), share });
  const { adapter } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const handoff = await adapter.prepareHandoff(view, 3);
  let settled = false;
  const sharing = adapter.shareHandoff(view, 3, handoff).then(() => { settled = true; });
  // The sheet is open: the wallet takes other turns meanwhile.
  await adapter.prepareHandoff(view, 3);
  assert.equal(settled, false, "the hand-out is under way while the sheet is open");
  close();
  await sharing;
  assert.equal(settled, true);
});

test("a share the browser refuses is saved instead, and one the user closes is not", async () => {
  for (const [name, saved] of [["NotAllowedError", true], ["AbortError", false]]) {
    const share = async () => { throw new DOMException("refused", name); };
    const app = harness({ sharedDb: new Map(), share });
    const { adapter, fixture } = app;
    await adapter.unlockStored();
    const view = await viewOf(adapter);
    const handoff = await adapter.prepareHandoff(view, 3, { handOver: true });
    fixture.walletCalls.length = 0;
    await adapter.shareHandoff(view, 3, handoff);
    assert.deepEqual(app.downloads.map((file) => file.replace(/\d{4}-\d{2}-\d{2}/, "<date>")), saved ? ["shielded-csv-coin-proof-<date>.txt"] : [], `${name}: ${saved ? "downloaded" : "nothing saved"}`);
    assert.deepEqual(fixture.walletCalls.map((call) => Object.keys(call)[0]), saved ? ["mark_handoff_shared"] : []);
  }
});

test("a share that fails after another copy of the wallet is put in place saves nothing", async () => {
  let fail;
  const share = () => new Promise((_, reject) => { fail = () => reject(new Error("Share failed")); });
  const app = harness({ sharedDb: new Map(), share });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const handoff = await adapter.prepareHandoff(view, 3, { handOver: true });
  const sharing = adapter.shareHandoff(view, 3, handoff);
  // The share sheet is open while another tab restores the same words.
  await new Promise((resolve) => setTimeout(resolve, 0));
  await app.runLocked(async () => app.shareFromAnotherTab(ownerA, "copy-2"));
  fixture.walletCalls.length = 0;
  fail();
  await sharing;
  assert.deepEqual(app.downloads, [], "the old copy's handoff is not saved instead");
  assert.deepEqual(fixture.walletCalls, [], "nor marked shared");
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
    "a new request": async (adapter) => adapter.createRequest(await viewOf(adapter), 5, "note"),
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
  assert.equal(alone.requestOwners.get(await alone.adapter.createRequest(await viewOf(alone.adapter), 5, "note")), ownerA);
});

test("a tab that has not heard of a wallet's removal does not bring it back", async () => {
  // Three tabs hold the previous network's wallet, each with its own view
  // of localStorage here: the others have not heard what the first does.
  // The third still runs that network: for it the wallet opens.
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  const stale = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(stale.adapter.unlockStored(), /before the network was restarted/);
  const old = harness({ sharedDb });
  await old.adapter.unlockStored();
  assert.equal(old.adapter.metadata.identity, ownerA);
  assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-a");

  // The first removes the wallet: the shared keyfile goes, and the removal
  // is recorded with the wallet's identity and the count of its last save.
  // This tab counts on from one past it.
  const last = sharedDb.get("latest").seq;
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  assert.equal(first.values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
  assert.deepEqual({ ...sharedDb.get("removals") }, { [ownerA]: last });
  assert.equal(Number(first.values.get("glass_keyfile_seq")), last + 1);

  // The second still reads the keyfile, and finds none shared. Its next
  // call does not take its own for the only copy and share it back: the
  // wallet is removed there too, and is not the stored wallet meanwhile.
  assert.equal(stale.values.get(KEYFILE), "fixture-keyfile-a");
  assert.equal(await stale.adapter.storedOwner(), null);
  await assert.rejects(stale.adapter.getBalance());
  assert.equal(sharedDb.has("latest"), false, "the removed wallet was shared back");
  assert.equal(stale.values.has(KEYFILE), false);

  // Nor does the tab on the old network, which knows the keyfile for a
  // wallet of its own and has it open: the record names that wallet. Its
  // calls stop, and nothing it saves comes back to block Create here.
  await assert.rejects(old.adapter.createLightningInvoice());
  await assert.rejects(old.adapter.getBalance());
  assert.equal(sharedDb.has("latest"), false, "the tab on the old network shared the wallet back");
  assert.equal(old.values.has(KEYFILE), false);

  // A wallet made after the removal is past the record, and another
  // wallet: no tab takes it for the one removed.
  const fresh = harness({ sharedValues: first.values, currentOwner: ownerC, sharedDb });
  await fresh.adapter.createWallet();
  const made = sharedDb.get("latest");
  assert.equal(made.hex, "fixture-created-keyfile");
  assert.ok(made.seq > sharedDb.get("removals")[ownerA]);
  await fresh.adapter.getBalance();
  assert.equal(fresh.values.get(KEYFILE), "fixture-created-keyfile");
  assert.deepEqual(sharedDb.get("latest"), made);
});

test("a removal on record erases no wallet but the one removed", async () => {
  const removal = async () => {
    const sharedDb = new Map();
    const first = harness({ previousNetwork: true, sharedDb });
    await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
    await first.adapter.savePreviousNetworkKeyfile();
    first.adapter.askToDiscardPreviousNetworkWallet();
    await first.adapter.discardPreviousNetworkWallet();
    return { sharedDb, first };
  };

  // A tab saves a replacement wallet and closes before it has counted the
  // save or shared the keyfile: the keyfile stands at the count the removal
  // left. A tab configured for another network, to which that keyfile is
  // not a wallet of its own, opens next. The keyfile is not the wallet the
  // record names: it stays, and is shared as the latest.
  {
    const { sharedDb, first } = await removal();
    first.values.set(KEYFILE, "fixture-keyfile-b");
    const other = harness({ sharedValues: first.values, previousNetwork: true, currentOwner: ownerB, sharedDb });
    assert.equal(await other.adapter.storedOwner(), null);
    await assert.rejects(other.adapter.unlockStored(), /before the network was restarted/);
    assert.equal(first.values.get(KEYFILE), "fixture-keyfile-b");
    assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-b");
  }

  // The removed wallet itself, restored from its saved file in a tab still
  // on its own network, is the user's again: its record is forgotten, and a
  // tab of this network leaves it stored.
  {
    const { sharedDb, first } = await removal();
    const old = harness({ sharedValues: first.values, sharedDb, restoredOwner: ownerA });
    await old.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
    assert.equal(sharedDb.has("removals"), false);
    const other = harness({ sharedValues: first.values, previousNetwork: true, sharedDb });
    await assert.rejects(other.adapter.unlockStored(), /before the network was restarted/);
    assert.equal(first.values.get(KEYFILE), "fixture-restored-keyfile");
    assert.equal(sharedDb.get("latest").hex, "fixture-restored-keyfile");
  }
});

test("each wallet removed keeps its own record", async () => {
  // Two tabs on the old network hold wallet A. The browser's wallet A is
  // removed; then wallet B, made since and also of the previous network, is
  // removed too. The record of A stands beside B's.
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  const stale = harness({ sharedDb });
  await stale.adapter.unlockStored();
  const lastA = sharedDb.get("latest").seq;
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  first.values.set(KEYFILE, "fixture-keyfile-b");
  const second = harness({ sharedValues: first.values, previousNetwork: true, currentOwner: ownerB, sharedDb });
  await assert.rejects(second.adapter.unlockStored(), /before the network was restarted/);
  await second.adapter.savePreviousNetworkKeyfile();
  second.adapter.askToDiscardPreviousNetworkWallet();
  await second.adapter.discardPreviousNetworkWallet();
  assert.deepEqual(Object.keys(sharedDb.get("removals")).sort(), [ownerA, ownerB]);
  assert.equal(sharedDb.get("removals")[ownerA], lastA);

  // The stale tab, which has heard of neither, resumes with A: it removes
  // its copy instead of sharing it back, and Create is not blocked.
  await assert.rejects(stale.adapter.getBalance());
  assert.equal(sharedDb.has("latest"), false, "the stale tab shared wallet A back");
  assert.equal(stale.values.has(KEYFILE), false);
});

test("a wallet removed is removed again when a tab of the previous build puts it back", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  const removedAt = sharedDb.get("removals")[ownerA];

  // A tab still running the build from before the records ignores them: it
  // saves the wallet it holds open, counted past the removal, and shares it.
  const seq = removedAt + 3;
  first.values.set(KEYFILE, "fixture-keyfile-a");
  first.values.set("glass_keyfile_seq", String(seq));
  sharedDb.set("latest", { hex: "fixture-keyfile-a", seq });

  // This build sees the wallet removed: not the stored one, and removed
  // again by its next call, from both copies.
  assert.equal(await first.adapter.storedOwner(), null);
  const fresh = harness({ sharedValues: first.values, previousNetwork: true, sharedDb });
  await assert.rejects(fresh.adapter.unlockStored(), /removed from this browser/);
  assert.equal(first.values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
  assert.ok(Number(first.values.get("glass_keyfile_seq")) > seq);

  // A new wallet made then, of this network, is not taken for it.
  const made = harness({ sharedValues: first.values, currentOwner: ownerC, sharedDb });
  await made.adapter.createWallet();
  await made.adapter.getBalance();
  assert.equal(first.values.get(KEYFILE), "fixture-created-keyfile");
});

test("a previous network's wallet is removed in a browser without IndexedDB", async () => {
  const { adapter, values } = harness({ previousNetwork: true });
  await assert.rejects(adapter.unlockStored(), /before the network was restarted/);
  await adapter.savePreviousNetworkKeyfile();
  adapter.askToDiscardPreviousNetworkWallet();
  await adapter.discardPreviousNetworkWallet();
  assert.equal(values.has(KEYFILE), false);
  assert.equal(adapter.storedIsOtherNetwork(), false);
});

test("a restore whose removal record cannot be forgotten restores nothing", async () => {
  // Wallet a, of the previous network, is removed. Its file is restored in
  // a tab still on its network, while the shared store takes no writes.
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  const old = harness({ sharedValues: first.values, sharedDb, restoredOwner: ownerA });
  sharedDb.failWrites = 1;
  await assert.rejects(old.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /Nothing was restored/);
  // Nothing restored is stored or shared, and the record stands.
  assert.equal(first.values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
  assert.ok(ownerA in sharedDb.get("removals"));
  // Tried again with the store writable, it is restored and stays.
  await old.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  assert.equal(sharedDb.has("removals"), false);
  assert.equal(sharedDb.get("latest").hex, "fixture-restored-keyfile");
});

test("a removed wallet put back by the previous build is removed again on its own network too", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  // The previous build shares the wallet back, counted past the record.
  const seq = sharedDb.get("removals")[ownerA] + 3;
  first.values.set(KEYFILE, "fixture-keyfile-a");
  first.values.set("glass_keyfile_seq", String(seq));
  sharedDb.set("latest", { hex: "fixture-keyfile-a", seq });
  // A tab of this build on the wallet's own network, where it would open,
  // does not take it back: only a restore here forgets the record.
  const own = harness({ sharedValues: first.values, sharedDb });
  assert.equal(await own.adapter.storedOwner(), null);
  await assert.rejects(own.adapter.getBalance());
  assert.equal(first.values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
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
  sharedDb.set("latest", { hex: "fixture-keyfile-older", seq: sharedDb.get("latest").seq + 1 });
  const check = await app.adapter.checkStored();
  assert.equal(check.owner, ownerA);
  assert.equal(check.holds(ahead[0]), true);
  assert.equal(check.holds(ahead[1]), false);
  // The one it holds is handed out; the others are dropped, not handed out.
  assert.equal(check.take(), ahead[0]);
  const kept = JSON.parse(app.session.get(NEXT) ?? "null");
  assert.ok(!kept || kept.requests.every((request) => !ahead.slice(1).includes(request)));
});

test("a full session cache does not keep the stored wallet from opening", async () => {
  const app = harness();
  app.fillSession();
  assert.equal((await app.adapter.unlockStored()).unlocked, true);
  // Requests are made directly under the lock instead.
  const made = await app.adapter.createLightningInvoice();
  assert.equal(made.owner, ownerA);
});

test("a restore whose keyfile cannot be shared beside its record restores nothing", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  const old = harness({ sharedValues: first.values, sharedDb, restoredOwner: ownerA });
  // The record is forgotten, and then the keyfile's write fails: both are
  // one transaction, so neither stands, and the restore says so.
  sharedDb.writePlan = [true, false];
  await assert.rejects(old.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /Nothing was restored/);
  assert.equal(first.values.has(KEYFILE), false);
  assert.equal(sharedDb.has("latest"), false);
  assert.ok(ownerA in sharedDb.get("removals"));
});

test("a restore after a rejected copy is counted past it", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  // A tab of the previous build shares the removed wallet back, far past
  // the removal's count. A tab of this build rejects it.
  const rejected = sharedDb.get("removals")[ownerA] + 50;
  sharedDb.set("latest", { hex: "fixture-keyfile-a", seq: rejected });
  const own = harness({ sharedValues: first.values, sharedDb });
  await assert.rejects(own.adapter.getBalance());
  assert.equal(sharedDb.has("latest"), false);
  assert.ok(sharedDb.get("removals")[ownerA] >= rejected);
  assert.ok(Number(first.values.get("glass_keyfile_seq")) > rejected);
  // The user restores the wallet in a tab whose count is still low. The
  // restore is counted past the rejected copy, so a tab still holding that
  // copy takes the restore for the newer, not its own.
  first.values.set("glass_keyfile_seq", "1");
  const restorer = harness({ sharedValues: first.values, sharedDb, restoredOwner: ownerA });
  await restorer.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  assert.ok(sharedDb.get("latest").seq > rejected);
  assert.equal(sharedDb.has("removals"), false);
});

test("discarding a newer local revision still reconciles the live shared wallet", async () => {
  const sharedDb = new Map();
  const remover = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(remover.adapter.unlockStored(), /before the network was restarted/);
  const stale = harness({ sharedDb });
  await stale.adapter.unlockStored();
  stale.persistIssuedRequests();
  sharedDb.failWrites = 100;
  for (let i = 0; i < 5; i++) await stale.adapter.createLightningInvoice();
  sharedDb.failWrites = 0;

  // The remover has not heard the local saves that could not be shared.
  await remover.adapter.savePreviousNetworkKeyfile();
  remover.adapter.askToDiscardPreviousNetworkWallet();
  await remover.adapter.discardPreviousNetworkWallet();
  const restorer = harness({ sharedValues: remover.values, sharedDb, restoredOwner: ownerB });
  await restorer.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  const restored = sharedDb.get("latest");
  stale.knowKeyfile(restored.hex, ownerB);
  assert.ok(Number(stale.values.get("glass_keyfile_seq")) > restored.seq);
  assert.equal(await stale.adapter.storedOwner(), ownerB);

  // Create is reachable from the login screen in a tab with no local file.
  // A stale counter with no file must never outrank the shared wallet.
  const login = harness({ stored: false, sharedDb });
  login.values.set("glass_keyfile_seq", stale.values.get("glass_keyfile_seq"));
  login.knowKeyfile(restored.hex, ownerB);
  await login.adapter.createWallet({ mint: false });
  assert.equal(login.adapter.metadata.identity, ownerB);
  assert.equal(await login.adapter.storedOwner(), ownerB);
  assert.equal(sharedDb.get("latest").hex, restored.hex);

  await stale.adapter.getBalance();
  assert.equal(stale.adapter.metadata.identity, ownerB);
  assert.equal(stale.values.get(KEYFILE), restored.hex);
});

test("a failed restore leaves the prior wallet's metadata active and intact", async () => {
  const sharedDb = new Map();
  const { adapter, values } = harness({ sharedDb, stored: false });
  await adapter.createWallet({ ahead: true, mint: false });
  const requests = '[{"request":"wallet-a"}]';
  await adapter.metadata.bind().transact(view => view.setItem("glass_requests", requests));
  sharedDb.failWrites = 1;
  await assert.rejects(adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /Nothing was restored/);
  assert.equal(values.get(KEYFILE), "fixture-created-keyfile");
  assert.equal(sharedDb.get("latest").hex, "fixture-created-keyfile");
  assert.equal(adapter.metadata.identity, ownerA);
  assert.equal(adapter.metadata.getItem("glass_requests"), requests);
});

test("a committed restore remains authoritative if its local sequence mirror is full", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  app.failNextSequenceWrite();
  await app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  const restored = sharedDb.get("latest");
  assert.equal(app.values.get(KEYFILE), "fixture-restored-keyfile");
  assert.equal(restored.hex, "fixture-restored-keyfile");
  assert.equal(app.adapter.metadata.identity, ownerB);
  assert.equal(sharedDb.has("unused"), false);
  assert.ok(Number(app.values.get("glass_keyfile_seq")) < restored.seq);

  app.persistIssuedRequests();
  const invoice = await app.adapter.createLightningInvoice();
  assert.equal(invoice.owner, ownerB);
  assert.ok(sharedDb.get("latest").seq > restored.seq);
});

test("a save after a restore is kept when its count cannot be written either", async () => {
  for (const sharedFails of [false, true]) {
    const sharedDb = new Map();
    const app = harness({ sharedDb, stored: false });
    await app.adapter.createWallet({ ahead: true, mint: false });
    app.persistIssuedRequests();
    // The restore commits between tabs, and its count cannot be mirrored in
    // a full localStorage.
    app.failNextSequenceWrite();
    await app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
    await app.adapter.getBalance();
    const restored = sharedDb.get("latest");
    // The wallet then saves a newer keyfile, and the count fails again;
    // in the second pass the shared copy cannot be written either.
    app.failNextSequenceWrite(100);
    if (sharedFails) sharedDb.failWrites = 1;
    const invoice = await app.adapter.createLightningInvoice();
    const newer = app.values.get(KEYFILE);
    assert.notEqual(newer, restored.hex);
    // Even a different tab with no private recovery state prefers the
    // newer saved keyfile and can share it when its storage works again.
    const next = harness({ sharedDb, sharedValues: app.values });
    await next.adapter.unlockStored();
    assert.equal(app.values.get(KEYFILE), newer, `shared write ${sharedFails ? "failed" : "worked"}`);
    assert.equal(sharedDb.get("latest").hex, newer);
    assert.ok(sharedDb.get("latest").seq > restored.seq);
    assert.ok((await app.adapter.checkStored()).holds(invoice.encoded_invoice));
  }
});

test("a mutation waits for a committed restore's sequence to be mirrored", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  app.failNextSequenceWrite(100);
  await app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  const restored = sharedDb.get("latest");
  assert.ok(Number(app.values.get("glass_keyfile_seq")) < restored.seq);

  app.persistIssuedRequests();
  await assert.rejects(app.adapter.createLightningInvoice(), { code: "WalletUnreconciled" });
  assert.equal(app.values.get(KEYFILE), restored.hex);
  assert.deepEqual(sharedDb.get("latest"), restored);

  app.failNextSequenceWrite(0);
  const invoice = await app.adapter.createLightningInvoice();
  assert.equal(invoice.owner, ownerB);
  assert.ok(sharedDb.get("latest").seq > restored.seq);
  assert.ok((await app.adapter.checkStored()).holds(invoice.encoded_invoice));
});

test("matching shared keyfile bytes preserve a higher local sequence", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const latest = sharedDb.get("latest");
  assert.equal(latest.hex, app.values.get(KEYFILE));

  const higher = latest.seq + 5;
  app.values.set("glass_keyfile_seq", String(higher));
  app.persistIssuedRequests();
  await app.adapter.createLightningInvoice();
  assert.equal(sharedDb.get("latest").seq, higher + 1);
});

test("a check of the stored wallet reads the shared keyfile and the removals as one", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  const stale = harness({ sharedDb });
  await stale.adapter.unlockStored();
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  assert.equal(await stale.adapter.storedOwner(), null);
  // Another tab restores the wallet while this tab, still holding the
  // removed copy, checks: the restore commits right after the check has
  // read that no keyfile is shared. The check does not then read the
  // removals as they are after it, and take its old copy for the wallet.
  sharedDb.onRead = (key) => {
    if (key !== "latest") return;
    sharedDb.onRead = null;
    sharedDb.set("latest", { hex: "fixture-restored-keyfile", seq: 99 });
    sharedDb.delete("removals");
  };
  assert.equal(await stale.adapter.storedOwner(), null);
});

test("a refused restore says why in plain words and replaces nothing", async () => {
  const app = harness();
  const refused = (message) => app.restoreAs(new Error(message));
  await assert.rejects(refused("keyfile is not a valid wallet"), /^Error: This file can't be opened\. .* before the network was restarted\.$/);
  await assert.rejects(refused("this wallet was made on network a, but the configured network is b"), /^Error: This wallet is from another network, .* can't be used on this network\.$/);
  await assert.rejects(refused("localStorage read failed"), /^Error: localStorage read failed$/);
  assert.equal(app.values.get(KEYFILE), "fixture-keyfile-a");
});

test("a restore that cannot commit never replaces the stored keyfile", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  const unused = sharedDb.get("latest");
  // The commit fails. The restored keyfile was only staged: no write of the
  // stored keyfile is attempted at all, so none can fail or be left behind.
  const written = [];
  app.failKeyfileWrites((hex) => { written.push(hex); return false; });
  sharedDb.failWrites = 1;
  await assert.rejects(app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /Nothing was restored/);
  assert.deepEqual(written, []);
  assert.equal(app.values.get(KEYFILE), unused.hex);
  assert.deepEqual({ ...sharedDb.get("latest") }, { ...unused });
  assert.equal(sharedDb.get("unused"), true);
  // The next call still runs on the wallet stored before, and shares it.
  await app.adapter.getBalance();
  assert.equal(app.values.get(KEYFILE), unused.hex);
  assert.equal(sharedDb.get("latest").hex, unused.hex);
});

test("a restore committed between tabs stands when this tab cannot store it", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  const unused = sharedDb.get("latest");
  // The commit succeeds; then this tab's localStorage has no room for the
  // restored keyfile. The restore is not undone and not reported as failed.
  app.failKeyfileWrites((hex) => hex === "fixture-restored-keyfile");
  await assert.rejects(app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /was restored, but this browser's storage is full/);
  assert.equal(sharedDb.get("latest").hex, "fixture-restored-keyfile");
  assert.ok(sharedDb.get("latest").seq > unused.seq);
  assert.equal(sharedDb.has("unused"), false);
  assert.equal(app.values.get(KEYFILE), unused.hex);
  // With room again, the next call takes the restored wallet from the
  // shared copy; the unused one stored here does not win.
  app.failKeyfileWrites(null);
  await app.adapter.getBalance();
  assert.equal(app.values.get(KEYFILE), "fixture-restored-keyfile");
  assert.equal(app.adapter.metadata.identity, ownerB);
});

test("a tab with the wallet open releases it once its storage has heard of the removal", async () => {
  const sharedDb = new Map();
  const own = harness({ sharedDb });
  await own.adapter.unlockStored();
  const events = [];
  own.adapter.subscribeEvents((event) => events.push(event.type));
  // Another tab, on the new network, removes the wallet; this tab's
  // localStorage (shared here) shows the keyfile gone at once.
  const remover = harness({ previousNetwork: true, sharedValues: own.values, sharedDb });
  await assert.rejects(remover.adapter.unlockStored(), /before the network was restarted/);
  await remover.adapter.savePreviousNetworkKeyfile();
  remover.adapter.askToDiscardPreviousNetworkWallet();
  await remover.adapter.discardPreviousNetworkWallet();
  // Its next call does not try to reopen a wallet from nothing: the wallet
  // is released, the app is told, and the call fails as with no wallet.
  await assert.rejects(own.adapter.getBalance(), (error) => !/no wallet at localStorage/.test(error.message));
  assert.ok(events.includes("wallet_changed"));
  assert.equal(await own.adapter.storedOwner(), null);
});

test("Create in a tab still holding a removed wallet's copy makes the wallet", async () => {
  const sharedDb = new Map();
  const first = harness({ previousNetwork: true, sharedDb });
  await assert.rejects(first.adapter.unlockStored(), /before the network was restarted/);
  // A second tab's localStorage has not heard of what the first does next.
  const staleValues = new Map(first.values);
  fixtureWalletStates.set(staleValues, fixtureWalletStates.get(first.values));
  await first.adapter.savePreviousNetworkKeyfile();
  first.adapter.askToDiscardPreviousNetworkWallet();
  await first.adapter.discardPreviousNetworkWallet();
  const stale = harness({ sharedValues: staleValues, sharedDb, currentOwner: ownerC });
  await stale.adapter.createWallet({ mint: false });
  assert.equal(staleValues.get(KEYFILE), "fixture-created-keyfile");
  assert.equal(sharedDb.get("latest").hex, "fixture-created-keyfile");
});

test("a restore that fails after its check is not committed by a later call", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  const unused = sharedDb.get("latest");
  // The restored keyfile is checked and staged; then the lock's own read of
  // the stored keyfile fails, and the restore is rejected.
  app.failKeyfileReadsAfterCheck();
  await assert.rejects(app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }));
  assert.deepEqual({ ...sharedDb.get("latest") }, { ...unused });
  // The staged keyfile went with that call: a later balance read commits
  // nothing, and the wallet stored before is still the one stored.
  await app.adapter.getBalance();
  assert.equal(app.values.get(KEYFILE), unused.hex);
  assert.equal(sharedDb.get("latest").hex, unused.hex);
  assert.equal(sharedDb.get("unused"), true);
  assert.equal(app.adapter.metadata.identity, ownerA);
});

test("a tab holding an unshared newer copy of the wallet a restore replaced discards it", async () => {
  // Two login tabs hold the unused wallet made ahead. Each has its own view
  // of localStorage here: neither has heard what the other does next.
  const sharedDb = new Map();
  const parked = harness({ sharedDb, stored: false });
  await parked.adapter.createWallet({ ahead: true, mint: false });
  const restorerValues = new Map(parked.values);
  fixtureWalletStates.set(restorerValues, fixtureWalletStates.get(parked.values));
  const made = sharedDb.get("latest");
  // The parked tab saves a newer revision of the unused wallet, counts it,
  // and cannot share it.
  parked.persistIssuedRequests();
  sharedDb.failWrites = 1;
  await parked.adapter.createLightningInvoice();
  const newer = parked.values.get(KEYFILE);
  assert.notEqual(newer, made.hex);
  assert.deepEqual({ ...sharedDb.get("latest") }, { ...made });
  // The other tab restores a wallet over the unused one. Its restore lands
  // at the count the parked tab's unshared copy stands at.
  const restorer = harness({ sharedDb, sharedValues: restorerValues });
  await restorer.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) });
  const restored = sharedDb.get("latest");
  assert.equal(restored.hex, "fixture-restored-keyfile");
  assert.equal(restored.seq, Number(parked.values.get("glass_keyfile_seq")));
  assert.ok(ownerA in sharedDb.get("removals"), "the replaced wallet is on record");
  // The parked tab resumes. Its copy of the replaced wallet does not win the
  // tie and go back over the restore: it is discarded, and the restored
  // wallet is the one this tab opens.
  await parked.adapter.getBalance().catch(() => {});
  await parked.adapter.getBalance();
  assert.deepEqual({ ...sharedDb.get("latest") }, { ...restored });
  assert.equal(parked.values.get(KEYFILE), "fixture-restored-keyfile");
  assert.equal(parked.adapter.metadata.identity, ownerB);
});

test("a wallet whose unused mark cannot be read is not taken as the user's", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  assert.equal(sharedDb.get("unused"), true);
  // Create takes the wallet made ahead. The lock reads the shared state;
  // then the mark's own read fails each time it is tried. The take fails:
  // it does not report a wallet with no mark while the mark still stands.
  sharedDb.readPlan = [true, true, true, false, false, false];
  await assert.rejects(app.adapter.takeWallet(), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.get("unused"), true);
  // A mark read and not cleared fails the take the same way, so that what
  // waits on the wallet's opening tries again.
  sharedDb.failWrites = 1;
  await assert.rejects(app.adapter.takeWallet(), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.get("unused"), true);
  // Tried again with the store reading, the mark is cleared, and a restore
  // in another tab no longer replaces the wallet.
  assert.equal(await app.adapter.takeWallet(), true);
  assert.equal(sharedDb.has("unused"), false);
  const other = harness({ sharedDb, sharedValues: app.values });
  other.refuseHeldRestores();
  await assert.rejects(other.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /holds a wallet already/);
  assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE));
});

test("a wallet is taken as the user's only once its keyfile is shared between tabs", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  // The store keeps the mark of the wallet made ahead, and not its keyfile.
  sharedDb.rejectKeyfile = true;
  await app.adapter.createWallet({ ahead: true, mint: false });
  assert.equal(sharedDb.get("unused"), true);
  assert.equal(sharedDb.has("latest"), false);
  // Create takes it. The mark alone could be cleared, and is not: that
  // would leave nothing in the store of the wallet just taken. The take
  // fails with the mark standing.
  await assert.rejects(app.adapter.takeWallet(), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.get("unused"), true);
  assert.equal(sharedDb.has("latest"), false);
  // Taken once the store keeps the keyfile, it is there with the mark
  // gone, for a tab whose own localStorage has not heard of the wallet: its
  // restore finds the wallet, and does not replace it.
  sharedDb.rejectKeyfile = false;
  assert.equal(await app.adapter.takeWallet(), true);
  assert.equal(sharedDb.has("unused"), false);
  assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE));
  const late = harness({ sharedDb, stored: false });
  late.refuseHeldRestores();
  await assert.rejects(late.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /holds a wallet already/);
  assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE));
  assert.equal(late.values.get(KEYFILE), app.values.get(KEYFILE));
});

test("a wallet made while the shared store took no writes is not taken until its keyfile is shared", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  // Create, not ahead, with the store reading and refusing every write: the
  // wallet is made with no unused mark and no shared keyfile.
  sharedDb.failWrites = 100;
  await app.adapter.createWallet({ ahead: false, mint: false });
  assert.equal(sharedDb.has("unused"), false);
  assert.equal(sharedDb.has("latest"), false);
  // The take is not reported while nothing of the wallet is shared.
  await assert.rejects(app.adapter.takeWallet(), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.has("latest"), false);
  // Writes recover. The take shares the keyfile, and a tab whose own
  // localStorage has not heard of the wallet does not restore over it.
  sharedDb.failWrites = 0;
  await app.adapter.takeWallet();
  assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE));
  const late = harness({ sharedDb, stored: false });
  late.refuseHeldRestores();
  await assert.rejects(late.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(1) }), /holds a wallet already/);
  assert.equal(late.values.get(KEYFILE), app.values.get(KEYFILE));
});

test("a wallet is not taken while the shared keyfile is another wallet's", async () => {
  // This tab saved its wallet past the shared copy, which still holds the
  // keyfile of another wallet, and the store does not keep this one's.
  const values = new Map([[KEYFILE, "fixture-other-wallet"]]);
  harness({ sharedValues: values, currentOwner: ownerB });
  values.set(KEYFILE, "fixture-keyfile-a");
  values.set("glass_keyfile_seq", "5");
  const sharedDb = new Map([["latest", { hex: "fixture-other-wallet", seq: 1 }]]);
  sharedDb.rejectKeyfile = true;
  const app = harness({ sharedDb, sharedValues: values });
  await assert.rejects(app.adapter.takeWallet(), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.get("latest").hex, "fixture-other-wallet");
  sharedDb.rejectKeyfile = false;
  await app.adapter.takeWallet();
  assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-a");
});

test("a gift is not signed for a fresh address the shared keyfile lacks", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  app.persistIssuedRequests();
  await app.adapter.unlockStored();
  const view = await viewOf(app.adapter);
  const before = sharedDb.get("latest").hex;
  // The request the gift was prepared with is not this wallet's (another
  // tab replaced the wallet meanwhile), so a fresh address is issued; the
  // store does not keep the keyfile that holds it. Nothing is signed.
  sharedDb.rejectKeyfile = true;
  const signed = [];
  const sign = async (destination) => { signed.push([destination, sharedDb.get("latest").hex]); };
  await assert.rejects(app.signSweep(view, "fixture-request-of-another-wallet", null, sign), (error) => error.code === "WalletUnreconciled");
  assert.deepEqual(signed, []);
  assert.equal(sharedDb.get("latest").hex, before);
  // With the store keeping it, the keyfile is shared before the signature.
  sharedDb.rejectKeyfile = false;
  await app.signSweep(view, "fixture-request-of-another-wallet", null, sign);
  assert.equal(signed.length, 1);
  assert.equal(signed[0][1], app.values.get(KEYFILE));
});

test("a wallet still marked unused hands out no address, whichever tab made it", async () => {
  const sharedDb = new Map();
  // One tab makes a wallet ahead on its login screen: it is marked unused,
  // and requests are issued ahead for it.
  const maker = harness({ sharedDb, stored: false });
  maker.persistIssuedRequests();
  await maker.adapter.createWallet({ ahead: true, mint: false });
  assert.equal(sharedDb.get("unused"), true);
  // Another tab, whose own opening found no wallet, checks what is stored:
  // the check reads that wallet, and hands out nothing for it. A restore in
  // any tab may still replace it.
  const other = harness({ sharedDb, sharedValues: maker.values, tabSession: maker.session });
  for (const tab of [maker, other]) {
    const check = await tab.adapter.checkStored();
    assert.equal(check.owner, undefined);
    assert.equal(check.take(), null);
    assert.equal(await tab.adapter.takeIssuedRequest(), null);
  }
  // Taken as the user's, it is checked as any wallet is.
  assert.equal(await maker.adapter.takeWallet(), true);
  const check = await other.adapter.checkStored();
  assert.equal(check.owner, ownerA);
});

const UNUSED_HINT = "glass_wallet_unused";

test("a reload or a second tab does not take a wallet still marked unused, and Create takes it at once", async () => {
  const sharedDb = new Map();
  const maker = harness({ sharedDb, stored: false });
  maker.persistIssuedRequests();
  await maker.adapter.createWallet({ ahead: true, mint: false });
  // Made ahead, marked unused, and a page opening the browser's storage
  // does not take it: not this tab reloaded, nor a tab opened meanwhile.
  assert.equal(maker.values.get(UNUSED_HINT), "1");
  assert.equal(maker.adapter.hasStoredWallet(), true);
  assert.equal(maker.adapter.hasTakenWallet(), false);
  const reloaded = harness({ sharedDb, sharedValues: maker.values, tabSession: maker.session });
  const second = harness({ sharedDb, sharedValues: maker.values });
  for (const tab of [reloaded, second]) {
    assert.equal(tab.adapter.hasTakenWallet(), false);
    assert.equal(await tab.adapter.stillUnused(), true);
    // The login's wallet made ahead opens the wallet stored and takes nothing:
    // the mark stands, and nothing is handed out for it.
    await tab.adapter.createWallet({ ahead: true, mint: false });
    assert.equal(sharedDb.get("unused"), true);
    const check = await tab.adapter.checkStored();
    assert.equal(check.owner, undefined);
    assert.equal(check.take(), null);
    assert.equal(await tab.adapter.takeIssuedRequest(), null);
  }
  // Create in the reloaded tab takes the wallet already made: the same one.
  const keyfile = maker.values.get(KEYFILE);
  assert.equal(await reloaded.adapter.takeWallet(), true);
  assert.equal(maker.values.get(KEYFILE), keyfile);
  assert.equal(sharedDb.has("unused"), false);
  assert.equal(maker.values.get(UNUSED_HINT), "0");
  // Taken, it opens on every reload and in every tab.
  for (const tab of [maker, reloaded, second, harness({ sharedDb, sharedValues: maker.values })]) {
    assert.equal(tab.adapter.hasTakenWallet(), true);
  }
});

test("a restore after a reload replaces the wallet still marked unused", async () => {
  const sharedDb = new Map();
  const maker = harness({ sharedDb, stored: false });
  await maker.adapter.createWallet({ ahead: true, mint: false });
  const reloaded = harness({ sharedDb, sharedValues: maker.values, restoredOwner: ownerB });
  assert.equal(reloaded.adapter.hasTakenWallet(), false);
  await reloaded.adapter.restoreKeyfile(FILE);
  assert.equal(sharedDb.get("latest").hex, "fixture-restored-keyfile");
  assert.equal(sharedDb.has("unused"), false);
  assert.equal(maker.values.get(UNUSED_HINT), "0");
  assert.equal((await reloaded.adapter.checkStored()).owner, ownerB);
});

test("a copy of the mark whose mark is gone is removed, and a mark that cannot be read counts as standing", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  sharedDb.readPlan = [true, true, true, false, false, false];
  assert.equal(await app.adapter.stillUnused(), true);
  assert.equal(app.values.get(UNUSED_HINT), "1");
  // The take cleared the mark and was cut short before the copy went.
  sharedDb.delete("unused");
  assert.equal(await app.adapter.stillUnused(), false);
  assert.equal(app.values.get(UNUSED_HINT), "0");
  assert.equal(app.adapter.hasTakenWallet(), true);
});

test("a stored wallet with no copy of the mark is looked at once: a mark standing writes the copy, a taken wallet opens", async () => {
  // A wallet an earlier build made ahead: the mark in IndexedDB, no copy.
  const sharedDb = new Map([["unused", true]]);
  const old = harness({ sharedDb });
  assert.equal(old.values.has(UNUSED_HINT), false);
  assert.equal(old.adapter.hasTakenWallet(), true);
  assert.equal(await old.adapter.settleUnusedHint(), true);
  assert.equal(old.values.get(UNUSED_HINT), "1");
  assert.equal(old.adapter.hasTakenWallet(), false);
  // Nothing was taken: the mark stands, and the copy is there for the next page.
  assert.equal(sharedDb.get("unused"), true);
  assert.equal(await old.adapter.settleUnusedHint(), false);
  // A wallet taken by an earlier build has no mark and no copy: it opens, and the copy says so.
  const taken = harness({ sharedDb: new Map() });
  assert.equal(await taken.adapter.settleUnusedHint(), false);
  assert.equal(taken.values.get(UNUSED_HINT), "0");
  assert.equal(taken.adapter.hasTakenWallet(), true);
});

test("a mark standing whose copy cannot be written is told apart by the copy still missing", async () => {
  const sharedDb = new Map([["unused", true]]);
  const old = harness({ sharedDb });
  const setItem = old.storage.setItem;
  old.storage.setItem = (key, value) => {
    if (key === UNUSED_HINT) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(old.storage, key, value);
  };
  // The mark stands, but a load again would find no copy once more: the
  // page sees the copy missing (`hasTakenWallet` still true) and shows the
  // login in place, and nothing takes the wallet.
  assert.equal(await old.adapter.settleUnusedHint(), true);
  assert.equal(old.values.has(UNUSED_HINT), false);
  assert.equal(old.adapter.hasTakenWallet(), true);
  assert.equal(sharedDb.get("unused"), true);
});

test("a mark that cannot be read, with no copy, counts as standing: the wallet is not taken and the copy is written", async () => {
  const sharedDb = new Map([["unused", true]]);
  const old = harness({ sharedDb });
  sharedDb.failReads = 100;
  assert.equal(await old.adapter.settleUnusedHint(), true);
  assert.ok(sharedDb.failReads < 100, "the read was tried and failed");
  assert.equal(old.values.get(UNUSED_HINT), "1");
  assert.equal(old.adapter.hasTakenWallet(), false);
});

const FILE = { arrayBuffer: async () => new ArrayBuffer(1) };

test("a restore clears a mark of an unused wallet left with no wallet stored", async () => {
  // The mark outlived its wallet (a wallet made ahead that was never
  // stored, or a removal that could not clear it).
  const sharedDb = new Map([["unused", true]]);
  const app = harness({ sharedDb, stored: false });
  await app.adapter.restoreKeyfile(FILE);
  assert.equal(sharedDb.has("unused"), false);
  // The restored wallet is checked as the user's, and no later restore in
  // another tab replaces it.
  assert.equal((await app.adapter.checkStored()).owner, ownerB);
  const other = harness({ sharedDb, sharedValues: app.values, restoredOwner: ownerC });
  other.refuseHeldRestores();
  await assert.rejects(other.adapter.restoreKeyfile(FILE), /holds a wallet already/);
  assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE));
});

test("a restore is not refused for good over the unused wallet because its mark could not be read", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  await app.adapter.createWallet({ ahead: true, mint: false });
  app.refuseHeldRestores();
  // The lock's three reads succeed; the restore's own read of the mark fails
  // each time it is tried. The restore fails as an unread store does, to be
  // tried again: it is not told the browser holds a wallet, whose reload
  // would take the unused one as the user's.
  sharedDb.readPlan = [true, true, true, false, false, false];
  await assert.rejects(app.adapter.restoreKeyfile(FILE), (error) => error.code === "WalletUnreconciled");
  assert.equal(sharedDb.get("unused"), true);
  await app.adapter.restoreKeyfile(FILE);
  assert.equal(sharedDb.get("latest").hex, "fixture-restored-keyfile");
  assert.equal(sharedDb.has("unused"), false);
});

test("words are matched against the keyfile the lock opens, not this tab's copy from before it", async () => {
  // This tab's storage holds wallet a, and has not heard that another tab
  // has since put wallet b, with other words, in its place.
  const sharedDb = new Map([["latest", { hex: "fixture-keyfile-b", seq: 9 }]]);
  const app = harness({ sharedDb });
  app.knowKeyfile("fixture-keyfile-b", ownerB);
  app.keyfileWords("fixture-keyfile-b", "the words of wallet b");
  app.refuseHeldRestores();
  // The user types wallet a's words. They are not those of the wallet the
  // lock opens: it is not opened and reported unlocked by them. They go to
  // the backup restore, which a wallet in use refuses.
  await assert.rejects(app.adapter.initialize("fixture words"), /holds a wallet already/);
  assert.equal(app.values.get(KEYFILE), "fixture-keyfile-b");
  assert.equal(app.observed.length, 0, "no wallet was opened");
  // Wallet b's own words open it.
  const { restored } = await app.adapter.initialize("the words of wallet b");
  assert.equal(restored, false);
  assert.equal(app.adapter.metadata.identity, ownerB);
});

test("words typed reach the backup restore where the shared keyfile does not parse", async () => {
  // Nothing is stored in this tab, and the keyfile shared between tabs is
  // one this app cannot read.
  const sharedDb = new Map([["latest", { hex: "fixture-keyfile-unreadable", seq: 3 }]]);
  const app = harness({ sharedDb, stored: false });
  app.keyfileWords("fixture-keyfile-unreadable", null);
  const { restored } = await app.adapter.initialize("the words of a backup");
  assert.equal(restored, true);
  assert.equal(app.adapter.metadata.identity, ownerB);
  // With no words typed there is nothing to open, and the failure shows.
  const other = harness({ sharedDb: new Map([["latest", { hex: "fixture-keyfile-unreadable", seq: 3 }]]), stored: false });
  other.keyfileWords("fixture-keyfile-unreadable", null);
  await assert.rejects(other.adapter.initialize(""), /not a valid wallet/);
});

test("an address is not handed out for a keyfile saved here and not yet shared", async () => {
  const sharedDb = new Map();
  const a = harness({ sharedDb });
  await a.adapter.unlockStored();
  const shared = sharedDb.get("latest");
  // Tab a issues an address: the keyfile is saved here, and the write that
  // shares it fails.
  a.persistIssuedRequests();
  sharedDb.failWrites = 1;
  const made = await a.adapter.createLightningInvoice();
  const mine = a.values.get(KEYFILE);
  assert.notEqual(mine, shared.hex);
  assert.deepEqual({ ...sharedDb.get("latest") }, { ...shared });
  // Tab b, from the keyfile shared before, saves another at the same count
  // and shares it. It does not hold the address tab a issued.
  const other = "fixture-keyfile-saved-by-tab-b";
  a.knowKeyfile(other, ownerA);
  a.keyfileHolds(other, []);
  sharedDb.set("latest", { hex: other, seq: Number(a.values.get("glass_keyfile_seq")) });
  // Tab a hands out nothing on the strength of its own unshared keyfile:
  // not the address it made, and none of those it issued ahead.
  const check = await a.adapter.checkStored();
  assert.equal(check.owner, undefined);
  assert.equal(check.holds(made.encoded_invoice), false);
  assert.equal(check.take(), null);
  assert.equal(await a.adapter.takeIssuedRequest(), null);
  // Its next call settles which keyfile stands and shares it; the check
  // then answers for that keyfile.
  await a.adapter.getBalance();
  assert.equal(sharedDb.get("latest").hex, a.values.get(KEYFILE));
  assert.equal((await a.adapter.checkStored()).owner, ownerA);
});

test("a wallet made ahead never clears one another tab has restored, whichever read of it fails", async () => {
  // A login tab with nothing stored makes a wallet ahead. Another tab has
  // restored wallet b meanwhile; the lock brings it into this tab's storage.
  // One read of the keyfile fails, at each point in turn: the restored
  // wallet is never taken for none and cleared.
  for (let n = 1; n <= 8; n++) {
    const sharedDb = new Map([["latest", { hex: "fixture-keyfile-b", seq: 4 }]]);
    const login = harness({ sharedDb, stored: false });
    login.knowKeyfile("fixture-keyfile-b", ownerB);
    login.failKeyfileReadAt(n);
    await login.adapter.createWallet({ ahead: true, mint: false }).catch(() => {});
    assert.equal(sharedDb.get("latest").hex, "fixture-keyfile-b", `read ${n}: the shared copy`);
    assert.notEqual(login.values.get(KEYFILE), "fixture-created-keyfile", `read ${n}: this tab's copy`);
    assert.equal(sharedDb.has("unused"), false, `read ${n}: no unused mark`);
  }
});

test("a tab whose first access to IndexedDB throws does not take the shared store for absent", async () => {
  // Another tab has committed wallet b; this tab's localStorage still holds
  // wallet a, and its first read of `indexedDB` itself throws.
  const sharedDb = new Map([["latest", { hex: "fixture-keyfile-b", seq: 7 }]]);
  sharedDb.failAccess = 1;
  const app = harness({ sharedDb });
  app.knowKeyfile("fixture-keyfile-b", ownerB);
  // The store is tried again: the check answers for wallet b, not for the
  // copy of wallet a this tab would otherwise take for the only one.
  assert.equal((await app.adapter.checkStored()).owner, ownerB);
  await app.adapter.unlockStored();
  assert.equal(app.values.get(KEYFILE), "fixture-keyfile-b");
  assert.equal(app.adapter.metadata.identity, ownerB);
});

test("the app is told of a replacement the lock saw even when this tab cannot take it in", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  // Another tab shares a newer keyfile, which this tab's localStorage has
  // not heard of: an older file of the same wallet, without its addresses.
  const newer = "fixture-keyfile-shared-by-another-tab";
  app.knowKeyfile(newer, ownerA);
  app.keyfileHolds(newer, []);
  sharedDb.set("latest", { hex: newer, seq: sharedDb.get("latest").seq + 3 });
  // This tab's next call sees it, and cannot write it to localStorage.
  app.failKeyfileWrites((hex) => hex === newer);
  await assert.rejects(app.adapter.getBalance());
  // The app is told at once, so that what it shows comes off the screen;
  // and the check it then makes answers for the newer keyfile.
  assert.ok(events.includes("wallet_changed"), `events: ${events}`);
  app.failKeyfileWrites(null);
});

test("the app is told when both stored copies already hold a replacement and the lock's own read fails", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  // Another tab's replacement is in the shared copy and in this tab's
  // localStorage alike; the wallet open here was loaded from the keyfile
  // before it.
  const newer = "fixture-keyfile-shared-by-another-tab";
  app.knowKeyfile(newer, ownerA);
  app.keyfileHolds(newer, []);
  sharedDb.set("latest", { hex: newer, seq: sharedDb.get("latest").seq + 3 });
  app.values.set(KEYFILE, newer);
  app.values.set("glass_keyfile_seq", String(sharedDb.get("latest").seq));
  // The call reads the replacement, and its second read of localStorage fails.
  app.failKeyfileReadAt(2);
  await assert.rejects(app.adapter.getBalance());
  assert.ok(events.includes("wallet_changed"), `events: ${events}`);
});

test("the app is told, once, when the lock cannot read this tab's stored copies", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  // Both stored copies hold another tab's replacement; the call reads the
  // keyfile, and its read of the count of saves then fails.
  const newer = "fixture-keyfile-shared-by-another-tab";
  app.knowKeyfile(newer, ownerA);
  sharedDb.set("latest", { hex: newer, seq: sharedDb.get("latest").seq + 3 });
  app.values.set(KEYFILE, newer);
  const read = app.storage.getItem.bind(app.storage);
  app.storage.getItem = (key) => {
    if (key === "glass_keyfile_seq") throw new DOMException("Local storage read failed", "SecurityError");
    return read(key);
  };
  await assert.rejects(app.adapter.getBalance());
  assert.deepEqual(events.filter((type) => type === "wallet_changed"), ["wallet_changed"]);
  // While the failure lasts the app is not told again at every call: its
  // refresh follows the event, and would call again without end.
  await assert.rejects(app.adapter.getBalance());
  await assert.rejects(app.adapter.getBalance());
  assert.equal(events.filter((type) => type === "wallet_changed").length, 1);
  // A call that reconciles ends the run, and reopens from the replacement.
  app.storage.getItem = read;
  await app.adapter.getBalance().catch(() => {});
  assert.ok(events.includes("wallet_reloaded"), `events: ${events}`);
});

test("a wallet call that finds the store back at the open wallet's keyfile tells the app of addresses checked since", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const opened = app.values.get(KEYFILE);
  const issued = JSON.parse(app.session.get("glass_next_request")).requests;
  app.keyfileHolds(opened, issued);
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  const changes = () => events.filter((type) => type === "wallet_changed").length;
  // Another tab saves a newer keyfile of this wallet, with one more
  // address. A view here checks it, and may show that address; no wallet
  // call has taken the keyfile in.
  app.knowKeyfile("fixture-keyfile-a-newer", ownerA);
  app.keyfileHolds("fixture-keyfile-a-newer", [...issued, "issued-in-another-tab"]);
  sharedDb.set("latest", { hex: "fixture-keyfile-a-newer", seq: sharedDb.get("latest").seq + 3 });
  const check = await app.adapter.checkStored();
  assert.equal(check.holds("issued-in-another-tab"), true);
  assert.equal(changes(), 0);
  // The backup this tab opened is restored: the store is back at the open
  // wallet's own keyfile, which lacks that address. A wallet call finds
  // nothing changed for the open wallet, and tells the app all the same.
  sharedDb.set("latest", { hex: opened, seq: sharedDb.get("latest").seq + 3 });
  await app.adapter.getBalance();
  assert.equal(changes(), 1);
  await app.adapter.getBalance();
  assert.equal(changes(), 1);
  // The same again, with the call failing as it takes the change in (its
  // count cannot be written): the app is told all the same, since the
  // views show addresses of the keyfile checked, not of the open wallet's.
  sharedDb.set("latest", { hex: "fixture-keyfile-a-newer", seq: sharedDb.get("latest").seq + 3 });
  await app.adapter.checkStored();
  sharedDb.set("latest", { hex: opened, seq: sharedDb.get("latest").seq + 3 });
  const before = changes();
  app.failNextSequenceWrite();
  await assert.rejects(app.adapter.getBalance());
  assert.equal(changes(), before + 1);
});

test("Copy and Share start under the lock only for an address the stored wallet holds at the press", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  app.persistIssuedRequests();
  await app.adapter.unlockStored();
  const request = (await app.adapter.createLightningInvoice()).encoded_invoice;
  const current = app.values.get(KEYFILE);
  app.keyfileHolds(current, [request]);
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  const changes = () => events.filter((type) => type === "wallet_changed").length;
  // Held: the hand-out starts while the lock is held, and what it starts
  // (a clipboard write that never settles, here) is not waited for.
  let started = 0;
  await app.adapter.handOutRequest(request, () => { assert.equal(app.isLocked(), true); started += 1; return new Promise(() => {}); });
  assert.equal(started, 1);
  assert.equal(changes(), 0);
  // The stored copies cannot be read: nothing starts.
  sharedDb.failReads = 100;
  await assert.rejects(app.adapter.handOutRequest(request, () => { started += 1; }), (error) => error.code === "WalletUnreconciled");
  assert.equal(started, 1);
  // Nor on a second press, which fails before the check is reached, as the
  // first did: the app is told each time, so the views check again.
  let told = changes();
  await assert.rejects(app.adapter.handOutRequest(request, () => { started += 1; }), (error) => error.code === "WalletUnreconciled");
  sharedDb.failReads = 0;
  assert.equal(started, 1);
  assert.ok(changes() > told);
  // The lock reconciles, and the check made under it cannot read the
  // store: nothing starts, and the app is told, so the views check again.
  told = changes();
  sharedDb.readPlan = [true, true, true, false, false, false];
  await assert.rejects(app.adapter.handOutRequest(request, () => { started += 1; }), (error) => error.code === "WalletUnreconciled");
  sharedDb.readPlan = null;
  assert.equal(started, 1);
  assert.equal(changes(), told + 1);
  // Another tab restores an older file of the same wallet, without the
  // address, and this tab hears nothing of it before the press. Nothing
  // starts, and the app is told.
  app.knowKeyfile("fixture-keyfile-a-older", ownerA);
  app.keyfileHolds("fixture-keyfile-a-older", []);
  sharedDb.set("latest", { hex: "fixture-keyfile-a-older", seq: sharedDb.get("latest").seq + 3 });
  const before = changes();
  await assert.rejects(app.adapter.handOutRequest(request, () => { started += 1; }), (error) => error.code === "RequestAddressMissing");
  assert.equal(started, 1);
  assert.ok(changes() > before);
});

test("nothing is handed out for a wallet still marked unused", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb, stored: false });
  app.persistIssuedRequests();
  await app.adapter.createWallet({ ahead: true, mint: false });
  const request = (await app.adapter.createLightningInvoice()).encoded_invoice;
  app.keyfileHolds(app.values.get(KEYFILE), [request]);
  let started = 0;
  await assert.rejects(app.adapter.handOutRequest(request, () => { started += 1; }), (error) => error.code === "RequestAddressMissing");
  await app.adapter.takeWallet();
  await app.adapter.handOutRequest(request, () => { started += 1; });
  assert.equal(started, 1);
});

test("a tab that has released its wallet is still told when a check finds the stored one gone or unreadable", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const keyfile = app.values.get(KEYFILE);
  const shared = { ...sharedDb.get("latest") };
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  const changes = () => events.filter((type) => type === "wallet_changed").length;
  const clear = () => { app.values.delete(KEYFILE); sharedDb.delete("latest"); };
  // The browser's storage is cleared, and this tab's next call releases
  // the wallet it had open.
  clear();
  await app.adapter.getBalance().catch(() => {});
  await assert.rejects(app.adapter.getBalance());
  // Another tab restores the same backup, and a view here checks it: the
  // app, which remembers its unlock, may show an address of it again.
  app.values.set(KEYFILE, keyfile);
  sharedDb.set("latest", { hex: keyfile, seq: shared.seq + 3 });
  assert.equal((await app.adapter.checkStored()).owner, ownerA);
  // The stored wallet goes again. The check that finds it gone tells the
  // app, though no wallet is open here for it to have replaced.
  let before = changes();
  clear();
  assert.equal((await app.adapter.checkStored()).owner, null);
  assert.equal(changes(), before + 1);
  // A wallet call that finds it gone tells the app as well. Restored and
  // checked once more, then removed, with no check in between this time.
  app.values.set(KEYFILE, keyfile);
  sharedDb.set("latest", { hex: keyfile, seq: shared.seq + 4 });
  assert.equal((await app.adapter.checkStored()).owner, ownerA);
  before = changes();
  clear();
  await assert.rejects(app.adapter.getBalance());
  assert.equal(changes(), before + 1);
  // Told once: the app's refresh calls again, and is not told at each call.
  await assert.rejects(app.adapter.getBalance());
  assert.equal(changes(), before + 1);
  // Another tab's change of the keyfile, or its clearing of the whole
  // store (an event with no key), is passed on too; other keys are not.
  before = changes();
  app.storageEvent(KEYFILE);
  app.storageEvent(null);
  app.storageEvent("glass_contacts");
  assert.equal(changes(), before + 2);
  // So does a check that cannot read the stored copies at all.
  app.values.set(KEYFILE, keyfile);
  sharedDb.set("latest", { hex: keyfile, seq: shared.seq + 6 });
  await app.adapter.checkStored();
  before = changes();
  sharedDb.failReads = 100;
  assert.equal(await app.adapter.storedOwner(), undefined);
  assert.equal(changes(), before + 1);
});

test("a read-only check that finds the open wallet replaced tells the app, once", async () => {
  const NEXT = "glass_next_request";
  const fresh = async () => {
    const sharedDb = new Map();
    const app = harness({ sharedDb });
    await app.adapter.unlockStored();
    const events = [];
    app.adapter.subscribeEvents((event) => events.push(event.type));
    const share = (hex, owner, addresses) => {
      app.knowKeyfile(hex, owner);
      if (addresses) app.keyfileHolds(hex, addresses);
      sharedDb.set("latest", { hex, seq: sharedDb.get("latest").seq + 3 });
    };
    const changes = () => events.filter((type) => type === "wallet_changed").length;
    return { app, share, changes, issued: JSON.parse(app.session.get(NEXT)).requests };
  };
  // Another tab puts another wallet in place. One view's check finds it:
  // every view is told, and a second check of the same keyfile says no more.
  {
    const { app, share, changes } = await fresh();
    share("fixture-keyfile-b", ownerB);
    assert.equal((await app.adapter.checkStored()).owner, ownerB);
    assert.equal(changes(), 1);
    await app.adapter.checkStored();
    await app.adapter.storedOwner();
    assert.equal(changes(), 1);
  }
  // An older file of the same wallet, without an address the open wallet's
  // keyfile holds, is a replacement too.
  {
    const { app, share, changes, issued } = await fresh();
    share("fixture-keyfile-a-older", ownerA, issued.slice(0, 1));
    await app.adapter.checkStored();
    assert.equal(changes(), 1);
    // This tab takes that file in, and the wallet issues addresses again.
    app.persistIssuedRequests();
    const later = (await app.adapter.createLightningInvoice()).encoded_invoice;
    assert.notEqual(app.values.get(KEYFILE), "fixture-keyfile-a-older");
    const before = changes();
    // The same backup is restored a second time. It is a replacement of the
    // wallet as it is now, lacking the address issued since: told again.
    share("fixture-keyfile-a-older", ownerA, issued.slice(0, 1));
    const check = await app.adapter.checkStored();
    assert.equal(check.holds(later), false);
    assert.equal(changes(), before + 1);
    await app.adapter.checkStored();
    assert.equal(changes(), before + 1);
  }
  // A check has verified an address another tab issued, which the wallet
  // open here was never loaded with. An older file restored after it lacks
  // that address: told, though the file is the one this wallet was loaded
  // from.
  {
    const { app, share, changes, issued } = await fresh();
    const loadedFrom = app.values.get(KEYFILE);
    app.keyfileHolds(loadedFrom, issued);
    share("fixture-keyfile-a-newer", ownerA, [...issued, "issued-in-another-tab"]);
    assert.equal((await app.adapter.checkStored()).holds("issued-in-another-tab"), true);
    assert.equal(changes(), 0);
    share(loadedFrom, ownerA, issued);
    assert.equal((await app.adapter.checkStored()).holds("issued-in-another-tab"), false);
    assert.equal(changes(), 1);
  }
  // The same backup and the same later keyfile both recur, byte for byte:
  // each time the backup comes back after the later one was checked, the
  // address has gone again, and the app is told again.
  {
    const { app, share, changes, issued } = await fresh();
    const loadedFrom = app.values.get(KEYFILE);
    app.keyfileHolds(loadedFrom, issued);
    for (let round = 1; round <= 2; round++) {
      share("fixture-keyfile-a-later", ownerA, [...issued, "issued-since"]);
      await app.adapter.checkStored();
      assert.equal(changes(), round - 1);
      share(loadedFrom, ownerA, issued);
      await app.adapter.checkStored();
      assert.equal(changes(), round);
    }
  }
  // A keyfile of the same wallet that only adds addresses is its own save,
  // made in another tab: nothing is taken off the screen for it.
  {
    const { app, share, changes, issued } = await fresh();
    share("fixture-keyfile-a-newer", ownerA, [...issued, "an-address-issued-since"]);
    await app.adapter.checkStored();
    assert.equal(changes(), 0);
  }
});

test("a read-only check that cannot tell the stored wallet tells the app, once for a run of failures", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  const changes = () => events.filter((type) => type === "wallet_changed").length;
  // One view's check reads the stored copies, and its read of the count of
  // saves fails: it cannot tell the wallet, and the other views are told.
  const read = app.storage.getItem.bind(app.storage);
  const failing = (key) => {
    if (key === "glass_keyfile_seq") throw new DOMException("Local storage read failed", "SecurityError");
    return read(key);
  };
  app.storage.getItem = failing;
  assert.equal((await app.adapter.checkStored()).owner, undefined);
  assert.equal(changes(), 1);
  // The checks they then make fail too, and say nothing more.
  await app.adapter.checkStored();
  await app.adapter.storedOwner();
  assert.equal(changes(), 1);
  // A check that answers ends the run; a later failure is told again.
  app.storage.getItem = read;
  assert.equal((await app.adapter.checkStored()).owner, ownerA);
  assert.equal(changes(), 1);
  app.storage.getItem = failing;
  await app.adapter.checkStored();
  assert.equal(changes(), 2);
});

test("a replacement is told whatever the number of addresses compared", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const events = [];
  app.adapter.subscribeEvents((event) => events.push(event.type));
  // More addresses than a call takes arguments.
  const many = Array.from({ length: 150_000 }, (_, index) => `address-${index}`);
  app.keyfileHolds(app.values.get(KEYFILE), many);
  app.knowKeyfile("fixture-keyfile-a-older", ownerA);
  app.keyfileHolds("fixture-keyfile-a-older", many.slice(0, 10));
  sharedDb.set("latest", { hex: "fixture-keyfile-a-older", seq: sharedDb.get("latest").seq + 3 });
  assert.equal((await app.adapter.checkStored()).owner, ownerA);
  assert.equal(events.filter((type) => type === "wallet_changed").length, 1);
});

test("a saved wallet file holds the app data as it is now, and a gift this browser could not store stays in it", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const app = harness();
  const { adapter, storage, fixture } = app;
  // The wallet paid the gift, and its app data (from a restore) holds the gift's only copy of the secret.
  fixture.history.set(ownerA, [{ direction: "sent", counterparty: `addr-${SECRET}` }]);
  fixture.appData.set(ownerA, JSON.stringify({ v: 1, keys: { glass_given_gifts: [null, { secret: SECRET, created: "2026-11-20T10:00:00.000Z", amount: 100, status: "ready" }] } }));
  // This browser's storage takes no gift record.
  const setItem = storage.setItem;
  storage.setItem = (key, value) => {
    if (key.startsWith("glass_given_gift:")) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(storage, key, value);
  };
  await adapter.unlockStored();
  await adapter.saveKeyfile(await viewOf(adapter));
  const exportedData = fixture.walletCalls.find((call) => "export_keyfile" in call).export_keyfile;
  assert.deepEqual(JSON.parse(exportedData).keys.glass_given_gifts.map((gift) => gift.secret), [SECRET]);

  // Once the browser can store it, a gift funded here is in the next file without waiting for a backup.
  storage.setItem = setItem;
  const OTHER = "fedcba9876543210fedcba9876543210";
  storage.setItem("glass_given_gift:fresh", JSON.stringify({ secret: OTHER, created: "2026-11-21T10:00:00.000Z" }));
  fixture.history.set(ownerA, [...fixture.history.get(ownerA), { direction: "sent", counterparty: `addr-${OTHER}` }]);
  fixture.walletCalls.length = 0;
  await adapter.saveKeyfile(await viewOf(adapter));
  assert.ok("set_app_data" in fixture.walletCalls[0], "the app data is written before the file is read");
  assert.deepEqual(JSON.parse(fixture.walletCalls.at(-1).export_keyfile).keys.glass_given_gifts.map((gift) => gift.secret).sort(), [SECRET, OTHER].sort());
});

test("a wallet file whose app data could not be brought level is still given, and says it may be behind", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const app = harness();
  const { adapter, storage, fixture } = app;
  await adapter.unlockStored();
  storage.setItem("glass_given_gift:fresh", JSON.stringify({ secret: SECRET, created: "2026-11-21T10:00:00.000Z" }));
  fixture.history.set(ownerA, [{ direction: "sent", counterparty: `addr-${SECRET}` }]);
  fixture.failAppData = true;
  assert.deepEqual({ ...(await adapter.saveKeyfile(await viewOf(adapter))) }, { handed: true, stale: "storage" });
  assert.equal(app.exported.length, 1, "the keyfile is whole, so the file is given");
  fixture.failAppData = false;
  assert.deepEqual({ ...(await adapter.saveKeyfile(await viewOf(adapter))) }, { handed: true, stale: false });
});

test("gifts only the wallet's app data holds that no longer fit leave that app data as it is", async () => {
  const app = harness();
  const { adapter, storage, fixture } = app;
  const secret = (i) => i.toString(16).padStart(32, "0");
  // A restore whose gifts this browser cannot store: within what the wallet
  // takes (64 KiB), past the app's budget (60 KiB) even alone.
  const gifts = [];
  let original = "";
  while (original.length <= 61 * 1024) {
    gifts.push({ secret: secret(gifts.length), address: "a".repeat(64), created: "2026-11-20T10:00:00.000Z", amount: 100_000 });
    original = JSON.stringify({ v: 1, keys: { glass_given_gifts: gifts } });
  }
  assert.ok(original.length < 64 * 1024);
  fixture.appData.set(ownerA, original);
  const setItem = storage.setItem;
  storage.setItem = (key, value) => {
    if (key.startsWith("glass_given_gift:")) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(storage, key, value);
  };
  await adapter.unlockStored();
  assert.equal((await adapter.saveKeyfile(await viewOf(adapter))).stale, "storage");
  assert.equal(fixture.appData.get(ownerA), original);
  assert.equal(fixture.walletCalls.filter((call) => "set_app_data" in call).length, 0);
});

test("an automatic backup whose app data could not be written says it may be incomplete", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const app = harness();
  const { adapter, storage, fixture } = app;
  storage.setItem("glass_given_gift:fresh", JSON.stringify({ secret: SECRET, created: "2026-11-21T10:00:00.000Z" }));
  fixture.history.set(ownerA, [{ direction: "sent", counterparty: `addr-${SECRET}` }]);
  fixture.failAppData = true;
  // Opening starts the background cycle, which backs up once.
  await adapter.unlockStored();
  for (let i = 0; i < 20 && !adapter.backupError(); i++) await new Promise((resolve) => setImmediate(resolve));
  assert.match(adapter.backupError(), /^backed up, but the backup may not hold the newest gift links and labels/);
});

test("a stored gift trimmed from the app data for its size makes the file say it may be behind", async () => {
  const app = harness();
  const { adapter, storage, fixture } = app;
  await adapter.unlockStored();
  const secret = (i) => i.toString(16).padStart(32, "0");
  const sent = [];
  // More gifts than the budget holds, at their real size.
  for (let i = 0; i < 500; i++) {
    storage.setItem(`glass_given_gift:g${i}`, JSON.stringify({ secret: secret(i), address: `addr-${secret(i)}`, created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "ready" }));
    sent.push({ direction: "sent", counterparty: `addr-${secret(i)}` });
  }
  fixture.history.set(ownerA, sent);
  assert.equal((await adapter.saveKeyfile(await viewOf(adapter))).stale, "budget", "the size limit, not the browser's storage");
  // Claimed, their secrets are spent: leaving their records out is no warning.
  for (let i = 0; i < 500; i++) storage.setItem(`glass_given_gift:g${i}:claimed`, "1");
  assert.equal((await adapter.saveKeyfile(await viewOf(adapter))).stale, false);
});

test("an automatic backup that left gifts out for its size says so, and what helps", async () => {
  const app = harness();
  const { adapter, storage, fixture } = app;
  const secret = (i) => i.toString(16).padStart(32, "0");
  const sent = [];
  for (let i = 0; i < 500; i++) {
    storage.setItem(`glass_given_gift:g${i}`, JSON.stringify({ secret: secret(i), address: `addr-${secret(i)}`, created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "ready" }));
    sent.push({ direction: "sent", counterparty: `addr-${secret(i)}` });
  }
  fixture.history.set(ownerA, sent);
  await adapter.unlockStored();
  for (let i = 0; i < 20 && !adapter.backupError(); i++) await new Promise((resolve) => setImmediate(resolve));
  assert.match(adapter.backupError(), /^backed up, but this wallet has more unclaimed gift links than a backup holds, so some are left out: send them, or take back those no longer needed \(Take back in Activity, or paste one into Send\)/);
  assert.doesNotMatch(adapter.backupError(), /storage/);
});

test("a gift status the browser could not write is shown from the wallet's copy and written once storage recovers", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const app = harness();
  const { adapter, storage, fixture } = app;
  // Held here as ready; the wallet's app data (a restore) says claimed.
  storage.setItem("glass_given_gift:held", JSON.stringify({ secret: SECRET, address: `addr-${SECRET}`, created: "2026-11-20T10:00:00.000Z", status: "ready" }));
  fixture.history.set(ownerA, [{ direction: "sent", counterparty: `addr-${SECRET}` }]);
  fixture.appData.set(ownerA, JSON.stringify({ v: 1, keys: { glass_given_gifts: [{ secret: SECRET, address: `addr-${SECRET}`, created: "2026-11-20T10:00:00.000Z", status: "claimed" }] } }));
  const setItem = storage.setItem;
  let full = true;
  storage.setItem = (key, value) => {
    if (full && key.startsWith("glass_given_gift:")) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(storage, key, value);
  };
  await adapter.unlockStored();
  await adapter.saveKeyfile(await viewOf(adapter));
  assert.deepEqual(Array.from(adapter.carriedGifts(), (gift) => [gift.secret, gift.status]), [[SECRET, "claimed"]]);
  assert.equal(storage.getItem("glass_given_gift:held:claimed"), null);
  // Storage recovers: the next sync writes the status and carries nothing.
  full = false;
  await adapter.saveKeyfile(await viewOf(adapter));
  assert.equal(storage.getItem("glass_given_gift:held:claimed"), "1");
  assert.equal(adapter.carriedGifts().length, 0);
});

test("a hidden tab asks for the wallet's lock only once it is shown", async () => {
  const app = harness();
  const { adapter, locks, timers, page } = app;
  await adapter.unlockStored();
  // Shown, the background cycle ran and the next is scheduled.
  for (let i = 0; i < 20 && !timers.includes(4000); i++) await new Promise((resolve) => setImmediate(resolve));
  assert.ok(timers.includes(4000), "the next cycle is scheduled");
  const view = await viewOf(adapter);
  page.show(false);
  const before = locks.length;
  let read = null;
  adapter.getBalance().then((balance) => { read = balance; });
  for (let i = 0; i < 20; i++) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(locks.length, before, "no lock is asked for while hidden");
  assert.equal(read, null);
  page.show(true);
  for (let i = 0; i < 20 && !read; i++) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(locks.length, before + 1);
  assert.ok(sameView(read.view, view));
});

test("gift records still restoring that fill the app data say to free storage, not to send links", async () => {
  const app = harness();
  const { adapter, storage, fixture } = app;
  const secret = (i) => i.toString(16).padStart(32, "0");
  // One unclaimed gift stored here, funded.
  const MINE = secret(99999);
  // (Its record the size of the others, so one more of them fits where it does not.)
  storage.setItem("glass_given_gift:mine", JSON.stringify({ secret: MINE, address: "b".repeat(64), created: "2026-11-21T10:00:00.000Z", amount: 100_000, status: "ready" }));
  fixture.history.set(ownerA, [{ direction: "sent", counterparty: "b".repeat(64) }]);
  // The wallet's app data holds claimed gifts this browser cannot store, all but filling the budget.
  // Carried rows that fit alone, and not beside the gift stored here.
  const mine = JSON.parse(storage.getItem("glass_given_gift:mine"));
  const gifts = [];
  while (JSON.stringify({ v: 1, keys: { glass_given_gifts: [mine, ...gifts] } }).length <= 60 * 1024) {
    gifts.push({ secret: secret(gifts.length), address: "a".repeat(64), created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "claimed" });
  }
  assert.ok(JSON.stringify({ v: 1, keys: { glass_given_gifts: gifts } }).length <= 60 * 1024);
  fixture.appData.set(ownerA, JSON.stringify({ v: 1, keys: { glass_given_gifts: gifts } }));
  const setItem = storage.setItem;
  storage.setItem = (key, value) => {
    if (key.startsWith("glass_given_gift:")) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(storage, key, value);
  };
  await adapter.unlockStored();
  assert.equal((await adapter.saveKeyfile(await viewOf(adapter))).stale, "carried");
  for (let i = 0; i < 20 && !adapter.backupError(); i++) await new Promise((resolve) => setImmediate(resolve));
  assert.match(adapter.backupError(), /free some browser storage so this wallet's gift records can finish restoring/);
});

test("gift records still restoring beside more unclaimed gifts than fit give both steps", async () => {
  const app = harness();
  const { adapter, storage, fixture } = app;
  const secret = (i) => i.toString(16).padStart(32, "0");
  const sent = [];
  // More unclaimed gifts stored here than the app data holds.
  for (let i = 0; i < 500; i++) {
    storage.setItem(`glass_given_gift:g${i}`, JSON.stringify({ secret: secret(i), address: `addr-${secret(i)}`, created: "2026-11-20T10:00:00.000Z", amount: 100_000, status: "ready" }));
    sent.push({ direction: "sent", counterparty: `addr-${secret(i)}` });
  }
  fixture.history.set(ownerA, sent);
  // And one claimed record from the wallet's app data this browser cannot store.
  const CARRIED = secret(77777);
  fixture.appData.set(ownerA, JSON.stringify({ v: 1, keys: { glass_given_gifts: [{ secret: CARRIED, address: "c".repeat(64), created: "2026-11-19T10:00:00.000Z", amount: 100_000, status: "claimed" }] } }));
  const setItem = storage.setItem;
  storage.setItem = (key, value) => {
    if (key.startsWith("glass_given_gift:")) throw new DOMException("Local storage is full", "QuotaExceededError");
    return setItem.call(storage, key, value);
  };
  await adapter.unlockStored();
  assert.equal((await adapter.saveKeyfile(await viewOf(adapter))).stale, "both");
  for (let i = 0; i < 20 && !adapter.backupError(); i++) await new Promise((resolve) => setImmediate(resolve));
  assert.match(adapter.backupError(), /free some browser storage so this wallet's gift records can finish restoring, and send unclaimed links or paste one into Send/);
});

test("which gifts the wallet paid, and which of those payments are unsent, is read from its whole history, sent payments only, for the view's wallet", async () => {
  const app = harness({ sharedDb: new Map() });
  const { adapter, fixture } = app;
  await adapter.unlockStored();
  const view = await viewOf(adapter);
  const rows = [
    ...Array.from({ length: 30 }, (_, i) => ({ id: i, direction: "received", counterparty: `addr-other-${i}` })),
    { id: 40, direction: "sent", counterparty: "addr-gift-old", confirmation: "published" },
    { id: 41, direction: "received", counterparty: "addr-gift-in", confirmation: "pending" },
    { id: 42, direction: "sent", counterparty: "addr-gift-unsent", confirmation: "pending" },
  ];
  fixture.history.set(ownerA, rows);
  const { paid, unsent } = await adapter.giftsFunded(view, ["addr-gift-old", "addr-gift-in", "addr-gift-unsent", "addr-gift-none"]);
  assert.deepEqual([...paid], ["addr-gift-old", "addr-gift-unsent"]);
  assert.deepEqual([...unsent], ["addr-gift-unsent"], "a sent payment the publisher does not hold yet");
  // Asked of a wallet replaced since, it is refused.
  await app.runLocked(async () => app.shareFromAnotherTab(ownerA, "copy-2"));
  await assert.rejects(adapter.giftsFunded(view, ["addr-gift-old"]), (e) => e.walletChanged === true);
});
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

// The one refusal of a call whose view is no longer the wallet's
// (wallet-view.js, `walletChanged`).
const refused = error => error?.walletChanged === true && /wallet changed/i.test(error.message);

// The names calls of the wallet `app` has open now, bound to its view.
const namesNow = async app => app.adapter.names.as(await viewOf(app.adapter));

// A registration begun in wallet A, queued behind another tab's switch to
// wallet B, never registers the sign-in's code under B's name key.
test("a registration queued behind a wallet switch is refused before it reaches the new wallet", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const names = await namesNow(app);
  const registering = switchedBeforeTurn(app, ownerB, () => names.register("AbCdEfGh12345", false));
  await assert.rejects(registering, refused);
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
    const names = await namesNow(app);
    // A tip is refused by the payments' own check (wallet-driver.js), the
    // same refusal.
    await assert.rejects(switchedBeforeTurn(app, ownerB, () => start(names)), refused);
    assert.deepEqual(app.nameCalls, []);
    // The next call, made for the wallet now open, goes through.
    await start(await namesNow(app));
    assert.equal(app.nameCalls.length, 1);
    assert.equal(app.nameCalls[0][0], ownerB);
  });
}

test("a cancelled saved tip list cannot spend from another browser tab", async () => {
  const first = harness({ driver: "real", names: "https://names.test/names" });
  await first.adapter.unlockStored();
  const second = harness({ driver: "real", names: "https://names.test/names", sharedValues: first.values, lock: first.lock });
  await second.adapter.unlockStored();
  const one = first.adapter.names.as(await viewOf(first.adapter));
  const two = second.adapter.names.as(await viewOf(second.adapter));
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null, amount: 5 }] };
  // Each recipient carries its own amount, passed to the wallet as saved.
  const later = {
    id: "b".repeat(32),
    recipients: [
      { handle: "bea", route: "escrow", address: null, amount: 5 },
      { handle: "kim", route: "registered", address: "c".repeat(64), amount: 12 },
    ],
  };
  await one.saveTipBatch(draft);
  await assert.rejects(two.saveTipBatch(later), /already saved/);
  assert.deepEqual((await two.loadTipBatch()).draft, draft);
  await one.clearTipBatch(draft.id, false);
  await one.saveTipBatch(later);
  await assert.rejects(two.sendTipBatch(draft), /list changed/);
  assert.deepEqual(second.nameCalls, []);
  assert.deepEqual(await two.sendTipBatch(later), [1]);
  assert.deepEqual(second.nameCalls, [[ownerA, "tip_many", later.id, later.recipients]]);
  assert.deepEqual(second.nameCalls[0][3].map((row) => row.amount), [5, 12]);
});

test("new tip lists require per-recipient amounts and saved shared amounts are normalized", async () => {
  const id = "a".repeat(32);
  const mixed = {
    id,
    recipients: [
      { handle: "bea", route: "escrow", address: null, amount: 5 },
      { handle: "kim", route: "registered", address: "c".repeat(64), amount: 12 },
    ],
  };
  assert.equal(tipBatchTotal(mixed.recipients), 17);
  assert.deepEqual(readTipBatch(JSON.stringify({ draft: mixed, install: null })).draft, mixed);
  const legacy = {
    id,
    amount: 5,
    recipients: mixed.recipients.map(({ amount, ...row }) => row),
  };
  const raw = JSON.stringify({ draft: legacy, install: null });
  const normalized = readTipBatch(raw).draft;
  assert.deepEqual(normalized, { id, recipients: legacy.recipients.map((row) => ({ ...row, amount: 5 })) });
  assert.equal(tipBatchTotal(normalized.recipients), 10);
  assert.throws(() => readTipBatch(raw, { allowLegacy: false }), /could not be read/);
  // A registered handle shown with no address is confirmed by its account
  // and name key: the tip takes the bundle.
  const account = { id, recipients: [{ handle: "ann", route: "account", address: null, user_id: "9", key: "d".repeat(64), amount: 3 }] };
  assert.deepEqual(readTipBatch(JSON.stringify({ draft: account, install: null }), { allowLegacy: false }).draft, account);
  for (const draft of [
    { id, recipients: [{ ...account.recipients[0], user_id: "nine" }] },
    { id, recipients: [{ ...account.recipients[0], key: "d".repeat(63) }] },
    { id, recipients: [{ ...account.recipients[0], address: "c".repeat(64) }] },
    { ...mixed, amount: 5 },
    { ...legacy, amount: "5" },
    { ...legacy, amount: 0 },
    { ...legacy, amount: Number.MAX_SAFE_INTEGER },
    { id, recipients: [{ ...mixed.recipients[0], amount: 0 }] },
    { id, recipients: [{ ...mixed.recipients[0], amount: "5" }] },
    { id, recipients: [] },
  ]) {
    assert.throws(() => readTipBatch(JSON.stringify({ draft, install: null })), /could not be read/);
  }

  const app = harness({ driver: "real", names: "https://names.test/names" });
  await app.adapter.unlockStored();
  const names = app.adapter.names.as(await viewOf(app.adapter));
  await assert.rejects(names.saveTipBatch(legacy), /could not be read/);
  assert.equal((await names.loadTipBatch()).draft, null);
  assert.deepEqual(app.nameCalls, []);
});

test("a legacy tip list can reopen, retry, and clear while ordinary tips remain available", async () => {
  const origin = "https://names.test";
  const app = harness({ driver: "real", names: `${origin}/names` });
  await app.adapter.unlockStored();
  const view = await viewOf(app.adapter);
  const metadata = app.adapter.metadata.bind();
  const names = app.adapter.names.as(view);
  const legacy = {
    id: "a".repeat(32),
    amount: 5,
    recipients: [
      { handle: "bea", route: "escrow", address: null, name: "Bea" },
      { handle: "kim", route: "registered", address: "c".repeat(64) },
    ],
  };
  const raw = JSON.stringify({ draft: legacy, install: view.instance, names: origin });
  await metadata.transact((tx) => tx.setItem(TIP_BATCH_KEY, raw));

  const { draft, resumable } = await names.loadTipBatch();
  assert.equal(resumable, true);
  assert.deepEqual(draft, { id: legacy.id, recipients: legacy.recipients.map((row) => ({ ...row, amount: 5 })) });
  assert.deepEqual(app.nameCalls, []);
  assert.equal(metadata.getItem(TIP_BATCH_KEY), raw);

  await names.tip("max", 2, { route: "escrow" });
  assert.equal(app.nameCalls[0][1], "tip");
  assert.equal(metadata.getItem(TIP_BATCH_KEY), raw);
  assert.deepEqual(await names.sendTipBatch(draft), [1]);
  assert.deepEqual(app.nameCalls[1], [ownerA, "tip_many", draft.id, draft.recipients]);

  await names.clearTipBatch(draft.id, false);
  assert.equal(metadata.getItem(TIP_BATCH_KEY), null);
  assert.equal((await names.loadTipBatch()).draft, null);
});

// The App opens the list panel with the calls bound to the wallet shown
// (`names.as(view)`): every list call reads and writes that wallet's
// metadata, in its turn.
test("a tip list is saved, read, sent and cleared through the calls bound to the wallet shown", async () => {
  const app = harness({ driver: "real", names: "https://names.test/names" });
  await app.adapter.unlockStored();
  const view = await viewOf(app.adapter);
  const names = app.adapter.names.as(view);
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null, amount: 5 }] };
  assert.equal((await names.loadTipBatch()).draft, null);
  await names.saveTipBatch(draft);
  assert.deepEqual((await names.loadTipBatch()).draft, draft);
  assert.deepEqual(await names.sendTipBatch(draft), [1]);
  await names.clearTipBatch(draft.id, false);
  assert.equal((await names.loadTipBatch()).draft, null);
  // Bound to another copy of the wallet, each is refused before anything
  // is read.
  const stale = app.adapter.names.as({ ...view, instance: "another-copy" });
  await assert.rejects(stale.loadTipBatch(), (e) => e?.walletChanged === true);
  await assert.rejects(stale.saveTipBatch(draft), (e) => e?.walletChanged === true);
});

test("restoring the same wallet does not resume a tip list from its earlier installation", async () => {
  const app = harness({ driver: "real", names: "https://names.test/names" });
  await app.adapter.unlockStored();
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null, amount: 5 }] };
  await app.adapter.names.as(await viewOf(app.adapter)).saveTipBatch(draft);
  assert.equal((await app.adapter.names.as(await viewOf(app.adapter)).loadTipBatch()).resumable, true);
  // Another copy of the same wallet: a new keyfile instance.
  await app.restoreAs(ownerA, "copy-2");
  const restored = app.adapter.names.as(await viewOf(app.adapter));
  assert.equal((await restored.loadTipBatch()).resumable, false);
  await assert.rejects(restored.sendTipBatch(draft), /previous wallet installation/);
  assert.deepEqual(app.nameCalls, []);
});

// A saved tip list is sent only through the names service it was made
// with: its handles, and the X accounts a signup list names, go to no other
// service configured since. One already paid is still read back.
test("a saved tip list is sent only through the names service it was made with", async () => {
  const draft = { id: "a".repeat(32), recipients: [{ handle: "bea", route: "escrow", address: null, amount: 5 }] };
  const first = harness({ driver: "real", names: "https://old-names.test/names" });
  await first.adapter.unlockStored();
  const one = first.adapter.names.as(await viewOf(first.adapter));
  await one.saveTipBatch(draft);
  const second = harness({ driver: "real", names: "https://new-names.test/names", sharedValues: first.values, lock: first.lock });
  await second.adapter.unlockStored();
  const two = second.adapter.names.as(await viewOf(second.adapter));
  await assert.rejects(two.sendTipBatch(draft), /made with another tip service than this app uses now, so nothing was sent/);
  assert.deepEqual(second.nameCalls, []);
  assert.deepEqual((await two.loadTipBatch()).draft, draft);
  assert.deepEqual(await one.sendTipBatch(draft), [1]);
  assert.deepEqual(first.nameCalls, [[ownerA, "tip_many", draft.id, draft.recipients]]);
});

// Work begun under a view (a claim's retry, a tip pad's route) is refused
// once another wallet was installed, even after the first one came back:
// the registry recorded the switches, and the metadata generation the view
// names is not the wallet's any more.
test("names bound to an earlier generation of the same wallet are refused", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const bound = await namesNow(app);
  await bound.collect("max");
  assert.equal(app.nameCalls.length, 1, "the view's own wallet goes through");
  app.replaceInAnotherTab(ownerB);
  await app.adapter.getBalance();
  app.replaceInAnotherTab(ownerA);
  await app.adapter.getBalance();
  assert.equal(app.adapter.metadata.identity, ownerA);
  for (const start of Object.values(NAMES_CALLS)) await assert.rejects(start(bound), refused);
  assert.equal(app.nameCalls.length, 1, "nothing more was asked of the wallet");
  await (await namesNow(app)).collect("max");
  assert.equal(app.nameCalls.length, 2, "a view of the wallet open now goes through");
});

// No view names a wallet before one is open: the calls cannot be bound to
// anything else, and an unbound call is a mistake in the caller.
test("names cannot be bound before a wallet opens", async () => {
  const app = harness({ driver: "real" });
  assert.throws(() => app.adapter.names.as(app.adapter.metadata.bind()), TypeError);
  assert.throws(() => app.adapter.names.as(null), TypeError);
  await app.adapter.unlockStored();
  assert.deepEqual(app.nameCalls, []);
});

// Where the registry cannot be saved, the generation of the wallet open is
// unknown, and no view can show it is the one a screen read (wallet-view.js,
// `bound`): names calls are refused, as every wallet-scoped call is, until
// the registry records the wallet, and a view read then goes through.
test("names calls wait for the wallet registry to be saved", async () => {
  const app = harness({ driver: "real" });
  app.blockRegistryWrites(true);
  await app.adapter.unlockStored();
  assert.equal(app.adapter.metadata.generation, null);
  const unknown = await namesNow(app);
  await assert.rejects(unknown.register("AbCdEfGh12345", false), refused);
  await assert.rejects(unknown.tip("max", 5, { route: "escrow" }), refused);
  assert.deepEqual(app.nameCalls, []);
  app.blockRegistryWrites(false);
  await app.adapter.getBalance();
  assert.equal(app.adapter.metadata.generation, 1);
  await assert.rejects(unknown.register("AbCdEfGh12345", false), refused, "a view read while it was unknown names no generation");
  const names = await namesNow(app);
  await names.register("AbCdEfGh12345", false);
  await names.tip("max", 5, { route: "escrow" });
  assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"], [ownerA, "tip"]]);
});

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
// to A: A's identity and instance match again, but the registry recorded
// both switches, and the view names A's metadata generation before them.
test("a call queued in wallet A is refused after a switch to B and back to A", async () => {
  const app = harness();
  await app.adapter.unlockStored();
  const names = await namesNow(app);
  const registering = switchedAwayAndBack(app, () => names.register("AbCdEfGh12345", false));
  await assert.rejects(registering, refused);
  assert.ok(app.observed.includes(ownerB), "this tab took a turn in wallet B");
  assert.equal(app.adapter.metadata.identity, ownerA);
  assert.deepEqual(app.nameCalls, [], "no wallet was asked to register");
  // A call begun for the wallet open now goes through.
  await (await namesNow(app)).register("AbCdEfGh12345", false);
  assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
});

// Another tab installs B and then A again, recording both, while this tab
// sees neither: its keyfile is A's throughout its turns, and the registry's
// generation of A, recorded again, tells it another wallet was installed in
// between.
test("a call queued while another tab replaces the wallet and brings it back is refused", async () => {
  const app = harness({ driver: "real" });
  await app.adapter.unlockStored();
  const names = await namesNow(app);
  const otherTab = createWalletMetadata({ storage: app.storage, scope });
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  const replacing = app.runLocked(async () => {
    await waiting;
    app.replaceInAnotherTab(ownerB); otherTab.activate(ownerB);
    app.replaceInAnotherTab(ownerA); otherTab.activate(ownerA);
  });
  const claiming = names.claimTips("max");
  release();
  await replacing;
  await assert.rejects(claiming, refused);
  assert.ok(!app.observed.includes(ownerB), "this tab never opened wallet B");
  assert.deepEqual(app.nameCalls, []);
  await (await namesNow(app)).claimTips("max");
  assert.deepEqual(app.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "claim_tips"]]);
});

// Restoring a wallet over itself makes another copy of it, under a new
// keyfile instance: work begun before the restore is refused even though
// the identity is the same.
test("names bound before the same wallet is restored again are refused", async () => {
  const app = harness({ currentOwner: ownerB, driver: "real" });
  await app.adapter.unlockStored();
  const bound = await namesNow(app);
  await app.restoreAs(ownerB, "copy-2");
  assert.equal(app.adapter.metadata.identity, ownerB);
  await assert.rejects(bound.collect("max"), refused);
  assert.deepEqual(app.nameCalls, []);
});

// Two tabs of one browser, both open on wallet A: `tab1` and `tab2` share
// localStorage, the Web Lock and, with `idb`, the keyfile store shared
// between tabs (IndexedDB).
async function twoTabs({ idb = null } = {}) {
  const tab1 = harness({ sharedDb: idb });
  await tab1.adapter.unlockStored();
  const tab2 = harness({ sharedValues: tab1.values, lock: tab1.lock, sharedDb: idb });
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

// Tab 2 switches A → B → A (a restore of A: another copy of it), and tab 1,
// which never opens wallet B, does not run a registration queued in A on the
// copy it finds: the keyfile instance it reads in its turn is not the one
// its view names.
test("tab 1's queued registration is refused after tab 2 switches A → B → A", async () => {
  const { tab1, tab2 } = await twoTabs();
  const names = await namesNow(tab1);
  const registering = queuedBehind(tab1, tab2, [() => tab2.restoreAs(ownerB), () => tab2.restoreAs(ownerA, "copy-2")],
    () => names.register("AbCdEfGh12345", false));
  await assert.rejects(registering, refused);
  assert.ok(!tab1.observed.includes(ownerB), "tab 1 never opened wallet B");
  const now = await viewOf(tab1.adapter);
  assert.equal(now.identity, ownerA);
  assert.equal(now.instance, "copy-2", "another copy of A");
  assert.deepEqual(tab1.nameCalls, [], "no wallet was asked to register");
  // A call begun for the copy open now goes through.
  await tab1.adapter.names.as(now).register("AbCdEfGh12345", false);
  assert.deepEqual(tab1.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
});

// Restoring A over A in another tab makes another copy too, whatever the
// registry records.
for (const blocked of [false, true]) {
  test(`tab 1's queued call is refused after tab 2 restores the same wallet over itself${blocked ? " with registry writes blocked" : ""}`, async () => {
    const { tab1, tab2 } = await twoTabs();
    const names = await namesNow(tab1);
    tab1.blockRegistryWrites(blocked); tab2.blockRegistryWrites(blocked);
    const claiming = queuedBehind(tab1, tab2, [() => tab2.restoreAs(ownerA, "copy-2")], () => names.claimTips("max"));
    await assert.rejects(claiming, refused);
    await assert.rejects(names.collect("max"), refused, "a view taken before the restore is over too");
    assert.deepEqual(tab1.nameCalls, []);
  });
}

// An ordinary save of the same wallet's next revision keeps its instance:
// tab 1 reopens the revision and its queued call goes through.
test("tab 2 saving the same wallet's next revision does not refuse tab 1's queued call", async () => {
  const { tab1, tab2 } = await twoTabs();
  const view = await viewOf(tab1.adapter);
  const before = tab1.values.get(KEYFILE);
  tab2.reviseOnNextCall();
  const tab2Names = await namesNow(tab2);
  const registering = queuedBehind(tab1, tab2, [() => tab2Names.status()], () => tab1.adapter.names.as(view).register("AbCdEfGh12345", false));
  await registering;
  assert.notEqual(tab1.values.get(KEYFILE), before, "tab 2 saved a revision");
  assert.ok(sameView(await viewOf(tab1.adapter), view), "the same wallet, the same view");
  assert.deepEqual(tab1.nameCalls.map(([owner, call]) => [owner, call]), [[ownerA, "register_name"]]);
});

// The keyfile store shared between tabs carries the instance in the
// keyfile: a tab whose localStorage never heard of another tab's restore
// still finds the other copy, and refuses a view of the copy before.
test("another copy reaches a tab through IndexedDB with its keyfile", async () => {
  const { tab1, tab2 } = await twoTabs({ idb: new Map() });
  const stale = [KEYFILE, "glass_keyfile_seq"].map(key => [key, tab1.values.get(key)]);
  const bound = await namesNow(tab1);
  await tab2.restoreAs(ownerB);
  await tab2.restoreAs(ownerA, "copy-2");
  // Tab 2's localStorage writes never reached tab 1: only IndexedDB has them.
  for (const [key, value] of stale) value === undefined ? tab1.values.delete(key) : tab1.values.set(key, value);
  await assert.rejects(bound.collect("max"), refused);
  assert.equal(tab1.values.get(KEYFILE), "fixture-keyfile-a-copy-2", "the copy came in from the shared store");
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
    const view = await viewOf(app.adapter);
    const question = JSON.parse(app.adapter.metadata.getItem(RESTORE));
    assert.deepEqual(question, { state: "ask", install: view.instance }, "asked under the restored keyfile's instance");
    assert.equal(app.adapter.names.install(view), question.install, "the instance open now, which the saved question must name to stand");
    assert.equal(app.adapter.names.install({ owner: ownerB, epoch: 1 }), null, "for nothing that is no view");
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
// that copy of the wallet (`names.heldAsk`, by its view), which main.jsx
// shows and writes once storage takes it, and forgets once written.
test("a restore whose question cannot be saved holds it for the wallet restored", async () => {
  const app = harness({ names: "https://names.test" });
  await app.adapter.unlockStored();
  app.blockRestoreWrites(true);
  await app.adapter.initialize("other words");
  const view = await viewOf(app.adapter);
  assert.equal(app.adapter.metadata.getItem(RESTORE), null, "not saved");
  assert.deepEqual(app.adapter.names.heldAsk(view), { state: "ask", install: view.instance }, "held for the restored wallet, under its instance");
  assert.equal(app.adapter.names.heldAsk({ ...view, identity: ownerA }), null, "for no other wallet");
  assert.equal(app.adapter.names.heldAsk({ ...view, instance: "copy-2" }), null, "nor another copy of it");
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
  const names = await namesNow(app);
  app.blockCouriersWrites(true);
  await assert.rejects(names.recover());
  assert.ok(app.adapter.courier().known.includes(own), "pulled from for this page");
  app.blockCouriersWrites(false);
  assert.equal(await names.recover(), true);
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
  const names = await namesNow(app);
  await app.adapter.metadata.bind().transact((tx) => tx.setItem("glass_x_couriers", JSON.stringify([earlier])));
  app.blockCouriersReads(true);
  await assert.rejects(names.recover());
  app.blockCouriersReads(false);
  assert.deepEqual(JSON.parse(app.adapter.metadata.getItem("glass_x_couriers")), [earlier], "nothing written over them");
  assert.ok(app.adapter.courier().known.includes(found), "pulled from for this page meanwhile");
  assert.equal(await names.recover(), true);
  assert.deepEqual(JSON.parse(app.adapter.metadata.getItem("glass_x_couriers")), [found, earlier]);
});

// A recovered courier is the recovering wallet's alone: another wallet
// installed here neither pulls from it (which would show that courier the
// other wallet's addresses) nor lists it in its settings, whether it was
// saved or held for the page. The wallet that recovered it, once replaced,
// is restored again as another copy, its metadata gone with it, and
// recovers them afresh.
for (const saved of [true, false]) {
  test(`a courier wallet A recovered${saved ? "" : ", held unsaved,"} is not wallet B's`, async () => {
    const theirs = "https://a-courier.test";
    const app = harness({ names: "https://names.test", nameAnswers: { recover_issued: { moved: true, couriers: [theirs] } } });
    await app.adapter.unlockStored();
    app.blockCouriersWrites(!saved);
    if (saved) assert.equal(await (await namesNow(app)).recover(), true);
    else await assert.rejects((await namesNow(app)).recover());
    app.blockCouriersWrites(false);
    assert.ok(app.adapter.courier().known.includes(theirs), "wallet A pulls from it");
    await app.restoreAs(ownerB);
    assert.equal(app.adapter.metadata.identity, ownerB);
    assert.ok(!app.adapter.courier().known.includes(theirs), "wallet B does not");
    // Choosing a courier by hand keeps only the couriers chosen by hand.
    await app.adapter.setCourier(await viewOf(app.adapter), "https://chosen.test");
    assert.ok(!JSON.parse(app.values.get("glass_couriers")).includes(theirs));
    await app.restoreAs(ownerA, "copy-2");
    assert.equal(app.adapter.metadata.identity, ownerA);
    assert.ok(!app.adapter.courier().known.includes(theirs), "another copy of wallet A, its metadata retired when B replaced it");
    assert.equal(await (await namesNow(app)).recover(), true);
    assert.ok(app.adapter.courier().known.includes(theirs), "until it recovers them again");
  });
}

test("a wallet made here is not asked about an X handle", async () => {
  const app = harness({ stored: false, names: "https://names.test" });
  await app.adapter.createWallet({ mint: false });
  assert.equal(app.adapter.metadata.identity, ownerA);
  assert.equal(app.adapter.metadata.getItem(RESTORE), null);
});

// A refused restore replaced nothing: the other tab's work goes through.
test("a refused restore in another tab leaves tab 1's work alone", async () => {
  const { tab1, tab2 } = await twoTabs();
  const names = await namesNow(tab1);
  let refusedRestore = null;
  const registering = queuedBehind(tab1, tab2, [() => tab2.restoreAs(new Error("keyfile is not a valid wallet")).catch(error => { refusedRestore = error; })],
    () => names.register("AbCdEfGh12345", false));
  await registering;
  assert.match(refusedRestore?.message ?? "", /can't be opened/, "tab 2's restore was refused");
  assert.equal(tab1.nameCalls.length, 1);
});

// The X sign-in carries the view it was begun under across a page reload,
// as public values: the same copy of the wallet, as the registry recorded
// it, is the same after the reload, registry writes or not, and a copy
// another tab restored since is not.
for (const [label, installed] of [["with no restore in between", false], ["after another tab restored the same wallet again", true]]) {
  for (const blocked of [false, true]) {
    test(`the sign-in's view across a reload ${label}${blocked ? " while the registry cannot be saved" : ""}`, async () => {
      const { tab1, tab2 } = await twoTabs();
      tab1.blockRegistryWrites(blocked); tab2.blockRegistryWrites(blocked);
      const mark = JSON.parse(JSON.stringify(await viewOf(tab1.adapter)));
      if (installed) await tab2.restoreAs(ownerA, "copy-2");
      const reloaded = harness({ sharedValues: tab1.values, lock: tab1.lock, driver: "real" });
      reloaded.blockRegistryWrites(blocked);
      await reloaded.adapter.unlockStored();
      assert.equal(reloaded.adapter.metadata.identity, ownerA);
      const status = reloaded.adapter.names.as(mark).status();
      if (installed) await assert.rejects(status, refused);
      else await status;
      assert.equal(reloaded.nameCalls.length, installed ? 0 : 1);
    });
  }
}

// The names calls that hand the service, or a sweep, this wallet's
// addresses obey the rules of every address handed out: never for a wallet
// still marked unused, and never on a keyfile not in the copy shared
// between tabs.
for (const [name, start] of [
  ["topUp", names => names.topUp("max", "1", 1)],
  ["claimTips", names => names.claimTips("max", "1")],
  ["takeBack", names => names.takeBack("max")],
  ["refresh", names => names.refresh()],
]) {
  test(`names.${name} hands out nothing for a wallet still marked unused`, async () => {
    const sharedDb = new Map();
    const app = harness({ sharedDb });
    await app.adapter.unlockStored();
    const names = await namesNow(app);
    // Another tab made this browser's wallet ahead, and no tab has taken it.
    sharedDb.set("unused", true);
    await assert.rejects(start(names), /not in use here yet/);
    assert.deepEqual(app.nameCalls, [], "the wallet was not asked");
    sharedDb.delete("unused");
    await start(names);
    assert.equal(app.nameCalls.length, 1);
  });

  test(`names.${name} fails where the keyfile it saved cannot be shared between tabs`, async () => {
    const sharedDb = new Map();
    const app = harness({ sharedDb });
    await app.adapter.unlockStored();
    const names = await namesNow(app);
    app.reviseOnNextCall();
    sharedDb.rejectKeyfile = true;
    await assert.rejects(start(names), /Could not save the wallet/);
    assert.equal(app.nameCalls.length, 1);
    sharedDb.rejectKeyfile = false;
    await start(names);
    assert.equal(sharedDb.get("latest").hex, app.values.get(KEYFILE), "the next call shares it");
  });
}

test("createWallet explains blocked browser storage when IndexedDB or Web Locks rejects with SecurityError", async () => {
  const sharedDb = new Map();
  sharedDb.failAccess = 10;
  const blockedIdb = harness({ sharedDb, stored: false });
  await assert.rejects(
    blockedIdb.adapter.createWallet({ mint: false }),
    (error) => error.code === "WalletUnreconciled" && /Browser storage is blocked/.test(error.message),
  );

  const blockedLocks = harness({
    sharedDb: new Map(),
    stored: false,
    failLocks: () => new DOMException("The operation is insecure", "SecurityError"),
  });
  await assert.rejects(
    blockedLocks.adapter.createWallet({ mint: false }),
    (error) => error.code === "WalletUnreconciled" && /Browser storage is blocked/.test(error.message),
  );
});

test("client-wallet fails to load with a blocked-storage error where the browser blocks localStorage", () => {
  assert.throws(
    () => harness({ sharedDb: new Map(), stored: false, blockLocalStorage: true }),
    (error) => error.name === "WalletStorageBlocked" && error.cause?.name === "SecurityError",
  );
});

test("a browser whose policy refuses the wasm (an EvalError, or a CompileError naming the policy) fails Create with what to do; a module that does not compile offers a reload; neither is tried again", async () => {
  // `initError`: what loading the wasm rejects with, every time.
  const cases = [
    [() => new EvalError("Refused to create a WebAssembly object"), "WalletWasmBlocked", "This browser would not start the wallet’s WebAssembly. Safari’s Lockdown Mode or a browser policy can block it: turn Lockdown Mode off for this site, or open the wallet in another browser."],
    // WebKit refusing a valid module under the page's policy names the policy.
    [() => new WebAssembly.CompileError("Refused to create a WebAssembly object because 'unsafe-eval' or 'wasm-unsafe-eval' is not an allowed source of script in the following Content Security Policy directive: \"script-src 'self'\""), "WalletWasmBlocked", "This browser would not start the wallet’s WebAssembly. Safari’s Lockdown Mode or a browser policy can block it: turn Lockdown Mode off for this site, or open the wallet in another browser."],
    // A damaged download: nothing says the browser blocks it.
    [() => new WebAssembly.CompileError("WebAssembly.Module doesn't parse"), "WalletWasmFailed", "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing."],
    [() => new WebAssembly.LinkError("import object field is not a Function"), "WalletWasmFailed", "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing."],
  ];
  for (const [makeError, name, message] of cases) {
    let loads = 0;
    const initError = () => (loads += 1, makeError());
    const app = harness({ sharedDb: new Map(), stored: false, initError, runTimers: [1000, 2000] });
    let caught;
    await assert.rejects(app.adapter.createWallet({ mint: false }), (error) => (caught = error, true));
    assert.equal(caught.name, name);
    assert.equal(caught.message, message);
    assert.equal(caught.cause?.name, makeError().name);
    assert.equal(loads, 1, "Create waits on the load the app started, tried once");
    assert.ok(!app.timers.includes(1000), "no pause for another try");
    // Restoring by words or from a file waits on the same wasm.
    await assert.rejects(app.adapter.initialize("abandon ".repeat(12).trim()), { name });
    await assert.rejects(app.adapter.restoreKeyfile({ arrayBuffer: async () => new ArrayBuffer(0) }), { name });
    assert.equal(loads, 3, "each action loads afresh, once");
  }
});

const DOWNLOAD_FAILED = "Could not download the wallet. Check your connection and try again.";

test("a wasm download that fails is tried again after a pause, and Create goes on once it comes in", async () => {
  let loads = 0;
  // Safari's words for a body a lossy connection aborted.
  const app = harness({
    sharedDb: new Map(), stored: false, runTimers: [1000, 2000],
    initError: () => (++loads === 1 ? new TypeError("WebAssembly compilation aborted: Network error: Response body loading was aborted") : null),
  });
  await app.adapter.createWallet({ mint: false });
  assert.equal(loads, 2);
  assert.ok(app.timers.includes(1000), "paused before the second try");
  assert.ok(!app.timers.includes(2000));
  assert.equal(app.values.get(KEYFILE), "fixture-created-keyfile");
});

test("a wasm download that fails three times is told plainly, keeps its cause, and the next action tries again", async () => {
  let loads = 0;
  const app = harness({
    sharedDb: new Map(), stored: false, runTimers: [1000, 2000],
    initError: () => (++loads <= 3 ? new TypeError("Failed to fetch") : null),
  });
  // Create waits on the load the app started, which tries three times.
  let caught;
  await assert.rejects(app.adapter.createWallet({ mint: false }), (error) => (caught = error, true));
  assert.equal(caught.name, "WalletWasmDownloadFailed");
  assert.equal(caught.message, DOWNLOAD_FAILED);
  assert.equal(caught.cause?.name, "TypeError");
  assert.equal(caught.cause?.message, "Failed to fetch");
  assert.equal(loads, 3);
  assert.deepEqual(app.timers.filter((ms) => ms === 1000 || ms === 2000), [1000, 2000]);
  // Create again loads the wasm afresh.
  await app.adapter.createWallet({ mint: false });
  assert.equal(loads, 4);
  assert.equal(app.values.get(KEYFILE), "fixture-created-keyfile");
});

test("a MORPS network's proof keys are read from the address the build names by their content, or /morps-keys.bin unbuilt", async () => {
  const key = "ab".repeat(32);
  const keysFetched = (app) => app.fetched.map(String).filter((url) => url.includes("morps-keys"));
  const built = harness({ sharedDb: new Map(), stored: false, morps: { key, keysUrl: "/assets/morps-keys-0123456789abcdef.bin" } });
  await built.adapter.createWallet({ mint: false });
  assert.deepEqual(keysFetched(built), ["https://wallet.test/assets/morps-keys-0123456789abcdef.bin"]);
  assert.deepEqual(built.morpsKeys.map((keys) => [...keys]), [[1, 2, 3]]);
  const unbuilt = harness({ sharedDb: new Map(), stored: false, morps: { key } });
  await unbuilt.adapter.createWallet({ mint: false });
  assert.deepEqual(keysFetched(unbuilt), ["https://wallet.test/morps-keys.bin"]);
  // A network without MORPS fetches none.
  const mock = harness({ sharedDb: new Map(), stored: false });
  await mock.adapter.createWallet({ mint: false });
  assert.deepEqual(keysFetched(mock), []);
});

test("a SecurityError thrown inside a wallet call keeps its original error shape", async () => {
  const sharedDb = new Map();
  const app = harness({ sharedDb });
  await app.adapter.unlockStored();
  const read = app.storage.getItem.bind(app.storage);
  app.storage.getItem = (key) => {
    if (key === "glass_keyfile_seq") throw new DOMException("Local storage read failed", "SecurityError");
    return read(key);
  };
  await assert.rejects(
    app.adapter.getBalance(),
    (error) => error.name === "SecurityError" && error.code !== "WalletUnreconciled" && error.message === "Local storage read failed",
  );
});

test("client-wallet loads and creates a wallet even if legacy key cleanup or sessionStorage removal throws", async () => {
  const blockedRemove = harness({ sharedDb: new Map(), stored: false, blockStorageRemove: true, blockSession: true });
  assert.equal(typeof blockedRemove.adapter.createWallet, "function");

  const blockedSession = harness({ sharedDb: new Map(), stored: false, blockSession: true });
  await blockedSession.adapter.createWallet({ mint: false });
  assert.equal(blockedSession.values.get(KEYFILE), "fixture-created-keyfile");
});
