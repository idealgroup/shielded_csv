import assert from "node:assert/strict";
import test from "node:test";
import { createRequestHistory } from "./request-history.js";
import { createFaucetHistory } from "./faucet-history.js";
import { createWalletMetadata, removeSavedRequest, RETIRED_METADATA_KEYS, WALLET_METADATA_KEYS } from "./wallet-metadata.js";

const scope = ["local", "publisher", "validator"];
const REQUESTS = "glass_requests";
const CARD = "glass_payees";
const prefix = "glass_wallet_metadata:v1:";
const registryKey = prefix + "registry:" + JSON.stringify(scope);
const physicalKey = (owner, key) => prefix + JSON.stringify([scope, owner, key]);
function fixture() {
  const saved = new Map();
  const state = { reads: false, registryWrites: false, payloadWrites: false, removals: false };
  const calls = [];
  const storage = {
    getItem(key) { if (state.reads) throw new Error("read blocked"); return saved.get(key) ?? null; },
    setItem(key, value) {
      calls.push(["set", key]);
      if (key === registryKey ? state.registryWrites : state.payloadWrites) throw new DOMException("write blocked", "QuotaExceededError");
      saved.set(key, value);
    },
    removeItem(key) { calls.push(["remove", key]); if (state.removals) throw new Error("removal blocked"); saved.delete(key); },
  };
  return { saved, state, storage, calls, manager: () => createWalletMetadata({ storage, scope }),
    seed(owner, key, value) { saved.set(physicalKey(owner, key), value); },
    registry() { return JSON.parse(saved.get(registryKey)); },
  };
}

test("metadata cannot be saved before its initial owner registration succeeds", () => {
  const f = fixture(); f.state.registryWrites = true;
  const store = f.manager();
  assert.equal(store.getItem(REQUESTS), null);
  assert.throws(() => store.setItem(REQUESTS, "[]"), /still loading/);
  store.activate("a");
  assert.throws(() => store.setItem(REQUESTS, '["unregistered"]'), /awaiting activation/);
  assert.ok(store.cleanup().failures.length);
  assert.equal(f.saved.has(physicalKey("a", REQUESTS)), false);
  f.state.registryWrites = false;
  assert.deepEqual(store.cleanup().failures, []);
  store.setItem(REQUESTS, '["registered"]');
  assert.equal(store.getItem(REQUESTS), '["registered"]');
});

test("reopening preserves all owned metadata values until a replacement deletes them", () => {
  const f = fixture(); const store = f.manager(); store.activate("a");
  for (const key of WALLET_METADATA_KEYS) store.setItem(key, `a-${key}`);
  const view = store.bind(); const revision = store.revision; const writes = f.calls.length;
  store.activate("a");
  assert.equal(store.revision, revision);
  assert.equal(f.calls.length, writes);
  for (const key of WALLET_METADATA_KEYS) assert.equal(view.getItem(key), `a-${key}`);
  store.activate("b");
  for (const key of WALLET_METADATA_KEYS) {
    assert.equal(f.saved.has(physicalKey("a", key)), false);
    store.setItem(key, `b-${key}`);
  }
  assert.deepEqual(store.cleanup().failures, []);
  for (const key of WALLET_METADATA_KEYS) assert.equal(store.getItem(key), `b-${key}`);
  assert.throws(() => view.setItem(REQUESTS, "stale"), /Wallet changed/);
  assert.deepEqual(f.registry(), { owner: "b", generation: 2, retired: [] });
});

for (const unreadable of [false, true]) {
  test(`replacement recovery after ${unreadable ? "read and deletion" : "deletion"} failures preserves populated new-wallet data`, () => {
    const f = fixture(); f.seed("b", REQUESTS, '["saved-b"]');
    const store = f.manager(); store.activate("a"); store.setItem(REQUESTS, '["old-a"]');
    f.state.reads = unreadable; f.state.removals = true;
    store.activate("b"); const cleanup = store.cleanup(); assert.ok(cleanup.failures.length);
    f.state.reads = false; f.state.removals = false;
    assert.deepEqual(cleanup.retry().failures, []);
    assert.equal(store.getItem(REQUESTS), '["saved-b"]');
    assert.equal(f.saved.has(physicalKey("a", REQUESTS)), false);
    store.setItem(CARD, "new-card");
    assert.deepEqual(cleanup.retry().failures, []);
    assert.equal(store.getItem(CARD), "new-card");
  });
}

test("failed transition registration survives reload via the previous durable owner", () => {
  // Payloads can predate the registry. Initial activation and recovery must
  // preserve populated and unrelated namespaces without inventing an owner.
  const f = fixture(); f.seed("b", REQUESTS, '["saved-b"]'); f.seed("c", CARD, "keep-c");
  const store = f.manager(); store.activate("a");
  for (const key of WALLET_METADATA_KEYS) store.setItem(key, `old-a-${key}`);
  f.state.registryWrites = true;
  store.activate("b");
  assert.ok(store.cleanup().failures.length);
  assert.equal(f.registry().owner, "a", "failed registration must retain the durable previous owner");
  assert.throws(() => store.getItem(REQUESTS), /awaiting activation/);
  assert.throws(() => store.setItem(REQUESTS, '["wrong"]'), /awaiting activation/);
  // The page closes before retry. The replacement keyfile still selects B.
  f.state.registryWrites = false;
  const reloaded = f.manager(); reloaded.activate("b");
  assert.deepEqual(reloaded.cleanup().failures, []);
  for (const key of WALLET_METADATA_KEYS) assert.equal(f.saved.has(physicalKey("a", key)), false);
  assert.equal(reloaded.getItem(REQUESTS), '["saved-b"]');
  assert.equal(f.saved.get(physicalKey("c", CARD)), "keep-c");
});

test("failed deletion survives reload and cleanup leaves active and unrelated data intact", () => {
  const f = fixture(); f.seed("c", CARD, "keep-c");
  const first = f.manager(); first.activate("a"); first.setItem(REQUESTS, '["old-a"]');
  f.state.removals = true; first.activate("b"); first.setItem(REQUESTS, '["new-b"]');
  assert.deepEqual(f.registry().retired, ["a"]);
  const reloaded = f.manager(); reloaded.activate("b"); assert.ok(reloaded.cleanup().failures.length);
  f.state.removals = false;
  assert.deepEqual(reloaded.cleanup().failures, []);
  assert.equal(f.saved.has(physicalKey("a", REQUESTS)), false);
  assert.equal(reloaded.getItem(REQUESTS), '["new-b"]');
  assert.equal(f.saved.get(physicalKey("c", CARD)), "keep-c");
});

test("cleanup activation releases both tabs without changing the returning wallet generation", () => {
  const f = fixture(); const first = f.manager(); first.activate("a"); first.setItem(REQUESTS, '["old-a"]');
  f.state.removals = true; first.activate("b"); first.activate("a");
  const second = f.manager(); second.activate("a");
  assert.throws(() => second.setItem(REQUESTS, '["too-early"]'), /awaiting cleanup/);
  const current = second.bind();
  const revision = first.revision;
  let notices = 0; first.subscribe(() => { notices++; });
  f.state.removals = false; first.activate("a");
  assert.equal(notices, 1, "cleanup recovery must hydrate the active wallet");
  assert.equal(first.revision, revision);
  assert.equal(first.getItem(REQUESTS), null);
  first.activate("a");
  assert.equal(notices, 1, "ordinary SDK calls must not force a hydration render");
  current.setItem(REQUESTS, '["fresh-a"]');
  assert.equal(second.getItem(REQUESTS), '["fresh-a"]');
  assert.deepEqual(first.cleanup().failures, []);
  assert.equal(second.getItem(REQUESTS), '["fresh-a"]');
});

test("a failed cleanup-note update keeps a returning wallet quarantined", () => {
  const f = fixture(); const store = f.manager(); store.activate("a"); store.setItem(REQUESTS, '["old-a"]');
  f.state.removals = true; store.activate("b"); store.activate("a");
  f.state.removals = false; f.state.registryWrites = true;
  assert.ok(store.cleanup().failures.length);
  assert.throws(() => store.setItem(REQUESTS, '["too-early"]'), /awaiting cleanup/);
  f.state.registryWrites = false;
  assert.deepEqual(store.cleanup().failures, []);
  store.setItem(REQUESTS, '["fresh-a"]');
  assert.equal(store.getItem(REQUESTS), '["fresh-a"]');
});

test("unreadable registry blocks mutation without overwriting populated payloads", () => {
  const f = fixture(); const store = f.manager(); store.activate("a"); store.setItem(REQUESTS, '["saved-a"]');
  f.state.reads = true;
  assert.throws(() => store.setItem(REQUESTS, "[]"), /read blocked/);
  assert.ok(store.cleanup().failures.length);
  f.state.reads = false;
  let hydrated;
  store.subscribe(() => { hydrated = store.getItem(REQUESTS); });
  assert.deepEqual(store.cleanup().failures, []);
  assert.equal(hydrated, '["saved-a"]');
});

test("storage events are scoped to the current payloads and their registry", () => {
  const f = fixture(); const store = f.manager(); store.activate("a");
  assert.equal(store.handlesStorageEvent({ key: registryKey }, REQUESTS), true);
  assert.equal(store.handlesStorageEvent({ key: physicalKey("a", REQUESTS) }, REQUESTS), true);
  assert.equal(store.handlesStorageEvent({ key: physicalKey("b", REQUESTS) }, REQUESTS), false);
  assert.equal(store.handlesStorageEvent({ key: REQUESTS }, REQUESTS), false);
  assert.equal(store.handlesStorageEvent({ key: null }, REQUESTS), true);
  const other = createWalletMetadata({ storage: f.storage, scope: ["other"] }); other.activate("a");
  assert.equal(other.getItem(REQUESTS), null);
  assert.equal(other.handlesStorageEvent({ key: registryKey }, REQUESTS), false);
});

test("legacy cleanup keeps attempting the remaining deletions", () => {
  const dropped = [...WALLET_METADATA_KEYS, ...RETIRED_METADATA_KEYS];
  const f = fixture(); for (const key of dropped) f.saved.set(key, "legacy");
  const store = f.manager(); store.activate("a"); f.state.removals = true;
  // Every flat key, and the retired keys of the owner's own namespace.
  const cleanup = store.cleanup(); assert.equal(cleanup.failures.length, dropped.length + RETIRED_METADATA_KEYS.length);
  f.state.removals = false; assert.deepEqual(cleanup.retry().failures, []);
  for (const key of dropped) assert.equal(f.saved.has(key), false);
});

test("what older builds kept for contacts is dropped in every wallet's namespace and never read", () => {
  const f = fixture(); const store = f.manager(); store.activate("a");
  for (const key of RETIRED_METADATA_KEYS) { f.seed("a", key, "old"); f.seed("b", key, "old"); }
  assert.throws(() => store.getItem("glass_contact_card"), /Not a wallet metadata key/);
  assert.deepEqual(store.cleanup().failures, []);
  for (const key of RETIRED_METADATA_KEYS) assert.equal(f.saved.has(physicalKey("a", key)), false);
  store.activate("b"); store.cleanup();
  for (const key of RETIRED_METADATA_KEYS) assert.equal(f.saved.has(physicalKey("b", key)), false);
});

test("failed request removal reports its error and leaves the saved row for retry", async () => {
  const f = fixture(); const store = f.manager(); store.activate("a"); store.setItem(REQUESTS, '[{"request":"one"},{"request":"two"}]');
  const history = createRequestHistory({ storage: store.bind(), key: REQUESTS });
  const errors = []; f.state.payloadWrites = true;
  assert.equal(await removeSavedRequest(history, "one", error => errors.push(error)), false);
  assert.equal(errors.length, 1);
  assert.equal(history.read().length, 2);
  f.state.payloadWrites = false;
  assert.equal(await removeSavedRequest(history, "one", error => errors.push(error)), true);
  assert.deepEqual(history.read().map(row => row.request), ["two"]);
});


test("binding tokens isolate wallet, network and replacement generation across reloads", () => {
  const f = fixture(); const first = f.manager(); first.activate("a");
  const original = first.bind().token;
  const reloaded = f.manager(); reloaded.activate("a");
  assert.equal(reloaded.bind().token, original);
  const otherNetwork = createWalletMetadata({ storage: f.storage, scope: ["another-network"] });
  otherNetwork.activate("a");
  assert.notEqual(otherNetwork.bind().token, original);
  first.activate("b");
  assert.notEqual(first.bind().token, original);
  first.activate("a");
  assert.notEqual(first.bind().token, original);
});

test("welcome timestamps are preserved only for the same faucet address", async () => {
  const f = fixture(); const metadata = f.manager(); metadata.activate("a");
  const history = createFaucetHistory({ storage: metadata.bind() });
  const save = (address, created) => history.update(rows => ({ rows, welcome: { address, created } }));
  await save("original-address", "2026-11-14T00:00:00Z");
  await save("original-address", "2026-11-15T00:00:00Z");
  assert.equal(history.welcome("original-address"), "2026-11-14T00:00:00Z");
  await save("replacement-address", "2026-11-15T00:00:00Z");
  assert.equal(history.welcome("original-address"), null);
  assert.equal(history.welcome("replacement-address"), "2026-11-15T00:00:00Z");
});
