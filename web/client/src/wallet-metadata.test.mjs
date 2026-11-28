import assert from "node:assert/strict";
import test from "node:test";
import { createRequestHistory } from "./request-history.js";
import { createFaucetHistory } from "./faucet-history.js";
import { createWalletMetadata, formerNetworkScopes, removeSavedRequest, RETIRED_METADATA_KEYS, WALLET_METADATA_KEYS } from "./wallet-metadata.js";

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

const L1 = { chain: "signet", publisher_key: "p", validator: "v" };
const underScopes = (f, scopes) => [...f.saved.keys()].filter(key => scopes.some(scope => key.includes(JSON.stringify(scope))));
const L2 = { chain: "signet", validator: "v", sequencing: "validator" };

test("former scopes cover every spelling earlier builds kept one network under", () => {
  const spelled = network => formerNetworkScopes(network).map(scope => JSON.stringify(scope)).sort();
  assert.deepEqual(spelled(L1), spelled({ ...L1, sequencing: "l1" }));
  assert.deepEqual(spelled(L2), spelled({ ...L2, publisher_key: "v" }));
  // Each holds the raw scope the settings were kept under, as they are spelled.
  const raw = network => JSON.stringify([network.chain, network.publisher_key, network.validator, network.sequencing]);
  for (const network of [L1, { ...L1, sequencing: "l1" }, L2, { ...L2, publisher_key: "v" }, { ...L2, publisher_key: "p" }]) {
    assert.ok(spelled(network).includes(raw(network)));
  }
});

test("entries an earlier build kept under any spelling of the network are adopted once", () => {
  for (const [saved, opened] of [[L1, L1], [L1, { ...L1, sequencing: "l1" }], [{ ...L1, sequencing: "l1" }, L1],
    [L2, L2], [L2, { ...L2, publisher_key: "v" }], [{ ...L2, publisher_key: "v" }, L2],
    [{ ...L2, publisher_key: "p" }, { ...L2, publisher_key: "p" }]]) {
    const f = fixture();
    const raw = [saved.chain, saved.publisher_key, saved.validator, saved.sequencing];
    const earlier = createWalletMetadata({ storage: f.storage, scope: raw });
    earlier.activate("a"); earlier.setItem(REQUESTS, '["saved-a"]'); earlier.setItem(CARD, "card-a");
    const open = () => createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes(opened) });

    // A failed copy leaves the former scope whole, and the next open retries.
    f.state.payloadWrites = true;
    const blocked = open(); blocked.activate("a", "network-id");
    assert.throws(() => blocked.getItem(REQUESTS), /awaiting activation/);
    assert.equal(earlier.getItem(REQUESTS), '["saved-a"]');
    f.state.payloadWrites = false;

    const store = open(); store.activate("a", "network-id");
    assert.equal(store.getItem(REQUESTS), '["saved-a"]');
    assert.equal(store.getItem(CARD), "card-a");
    store.setItem(REQUESTS, '["saved-a","new"]');
    // Only the marker is left under the former scope, so a later open
    // cannot take stale values.
    assert.deepEqual(underScopes(f, [raw]), [prefix + "registry:" + JSON.stringify(raw)]);
    const again = open(); again.activate("a", "network-id");
    assert.equal(again.getItem(REQUESTS), '["saved-a","new"]');
  }
});

test("a former registry of another wallet is left for its own wallet to adopt", () => {
  // The raw scopes left the DA marker out, so wallet b here may be another
  // network's. Opening wallet a first neither takes nor deletes its entries.
  const f = fixture();
  const [raw] = formerNetworkScopes(L1);
  const earlier = createWalletMetadata({ storage: f.storage, scope: raw });
  earlier.activate("b"); earlier.setItem(REQUESTS, '["saved-b"]');
  const open = (owner, id) => { const store = createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes(L1) }); store.activate(owner, id); return store; };
  const mine = open("a", "network-a");
  assert.equal(mine.getItem(REQUESTS), null);
  mine.setItem(REQUESTS, '["saved-a"]');
  assert.ok(mine.cleanup().failures.length === 0);
  assert.equal(open("b", "network-b").getItem(REQUESTS), '["saved-b"]');
  assert.equal(open("a", "network-a").getItem(REQUESTS), '["saved-a"]');
});

test("entries of one wallet under two spellings are all kept, the settings' own spelling first", () => {
  const f = fixture();
  const explicit = { ...L2, publisher_key: "v" };
  const [own, other] = formerNetworkScopes(explicit);
  assert.deepEqual(own, ["signet", "v", "v", "validator"]);
  const under = scope => { const store = createWalletMetadata({ storage: f.storage, scope }); store.activate("a"); return store; };
  under(other).setItem(REQUESTS, '["omitted-spelling"]');
  under(other).setItem(CARD, "card-omitted");
  under(own).setItem(CARD, "card-explicit");
  const store = createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes(explicit) });
  store.activate("a", "network-id");
  assert.equal(store.getItem(REQUESTS), '["omitted-spelling"]', "kept though only the other spelling held it");
  assert.equal(store.getItem(CARD), "card-explicit", "the settings' own spelling wins a conflict");
  assert.deepEqual(underScopes(f, [own, other]).sort(), [own, other].map(of => prefix + "registry:" + JSON.stringify(of)).sort());
});

// An earlier build's tab and the upgraded app over one store, for wallet "a"
// with a saved request and contact card.
function upgrade(network = L1) {
  const f = fixture();
  const [raw] = formerNetworkScopes(network);
  const earlier = () => { const store = createWalletMetadata({ storage: f.storage, scope: raw }); return owner => { store.activate(owner); return store; }; };
  const old = earlier()("a"); old.setItem(REQUESTS, '["saved-a"]'); old.setItem(CARD, "card-a");
  const open = owner => { const store = createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes(network) }); store.activate(owner, "network-id"); return store; };
  const failing = (blocked, run) => {
    const setItem = f.storage.setItem;
    f.storage.setItem = (key, value) => { if (blocked(key)) throw new DOMException("write blocked", "QuotaExceededError"); setItem(key, value); };
    try { return run(); } finally { f.storage.setItem = setItem; }
  };
  return { f, raw, earlier, old, open, failing, registryHere: prefix + "registry:" + JSON.stringify("network-id") };
}

test("migration preserves payee labels and removes obsolete browser contact data from former scopes", () => {
  const { f, raw, open } = upgrade();
  for (const key of RETIRED_METADATA_KEYS) f.saved.set(prefix + JSON.stringify([raw, "a", key]), "old contact data");
  const store = open("a");
  assert.equal(store.getItem(CARD), "card-a");
  assert.ok(![...f.saved.values()].includes("old contact data"));
});

test("a tab of an earlier build cannot save under the former scope once it has moved", () => {
  const { f, raw, earlier, old, open } = upgrade();
  const store = open("a");
  assert.equal(store.getItem(REQUESTS), '["saved-a"]');
  // The open tab, on its next wallet action, and a tab loading the old build.
  for (const tab of [old, (old.activate("a"), old), earlier()("a")]) {
    assert.throws(() => tab.getItem(REQUESTS), /could not be read/);
    assert.throws(() => tab.setItem(REQUESTS, '["saved-a","unseen"]'), /could not be read/);
    assert.ok(tab.cleanup().failures.length);
  }
  // Nor can another wallet opened there restart the former registry.
  assert.throws(() => earlier()("b").setItem(REQUESTS, '["b"]'), /could not be read/);
  assert.deepEqual(underScopes(f, [raw]), [prefix + "registry:" + JSON.stringify(raw)]);
  assert.equal(open("a").getItem(REQUESTS), '["saved-a"]');
});

test("a tab of an earlier build cannot start a former registry the upgraded app would not see", () => {
  const f = fixture();
  const scopes = formerNetworkScopes(L1);
  const open = owner => { const store = createWalletMetadata({ storage: f.storage, formerScopes: scopes }); store.activate(owner, "network-id"); return store; };
  // Marking the former scopes fails at first and is tried again.
  const setItem = f.storage.setItem;
  f.storage.setItem = (key, value) => { if (!key.includes("network-id")) throw new DOMException("write blocked", "QuotaExceededError"); setItem(key, value); };
  open("a").setItem(REQUESTS, '["saved-a"]');
  f.storage.setItem = setItem;
  assert.equal(open("a").getItem(REQUESTS), '["saved-a"]');
  for (const raw of scopes) {
    const old = createWalletMetadata({ storage: f.storage, scope: raw }); old.activate("a");
    assert.throws(() => old.setItem(REQUESTS, '["unseen"]'), /could not be read/);
  }
  assert.ok(![...f.saved.values()].includes('["unseen"]'));

  // An old tab that starts a registry while the marker could not be written
  // is stopped at the next activation; its entries come along where this
  // build holds none.
  const g = fixture();
  const reopen = () => { const store = createWalletMetadata({ storage: g.storage, formerScopes: scopes }); store.activate("a", "network-id"); return store; };
  const write = g.storage.setItem;
  g.storage.setItem = (key, value) => { if (!key.includes("network-id")) throw new DOMException("write blocked", "QuotaExceededError"); write(key, value); };
  reopen().setItem(CARD, "card-new");
  g.storage.setItem = write;
  const late = createWalletMetadata({ storage: g.storage, scope: scopes[0] }); late.activate("a");
  late.setItem(REQUESTS, '["late"]'); late.setItem(CARD, "card-late");
  const store = reopen();
  assert.equal(store.getItem(REQUESTS), '["late"]');
  assert.equal(store.getItem(CARD), "card-new");
  assert.throws(() => late.setItem(REQUESTS, '["unseen"]'), /could not be read/);
});

test("an interrupted move resumes without the old tab changing what is moving", () => {
  const { f, old, open, failing } = upgrade();
  // The request moves; the contact card cannot be written and stays put.
  failing(key => key.includes("network-id") && key.includes(CARD), () => assert.throws(() => open("a").getItem(REQUESTS), /awaiting activation/));
  assert.ok([...f.saved].some(([key, value]) => !key.includes("network-id") && value === "card-a"));
  assert.throws(() => old.removeItem(CARD), /could not be read/);
  const store = open("a");
  assert.equal(store.getItem(REQUESTS), '["saved-a"]');
  assert.equal(store.getItem(CARD), "card-a");
});

test("a move that could not be recorded here leaves the former scope in use and is made later", () => {
  const { f, raw, old, open, failing } = upgrade();
  const recording = (key, value) => key.includes("network-id") && key.includes("registry") && value.includes("moving");
  const setItem = f.storage.setItem;
  f.storage.setItem = (key, value) => { if (recording(key, value)) throw new DOMException("write blocked", "QuotaExceededError"); setItem(key, value); };
  assert.throws(() => open("a").getItem(REQUESTS), /awaiting activation/);
  f.storage.setItem = setItem;
  // Nothing under the former scope was touched, so the old tab carries on.
  old.setItem(REQUESTS, '["saved-a","later"]');
  // A rotated L1 validator key names other former scopes for a while.
  const rotated = createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes({ ...L1, validator: "v2" }) });
  rotated.activate("a", "network-id");
  assert.equal(rotated.getItem(REQUESTS), null);
  // With the settings back, the entries are found and taken.
  assert.equal(open("a").getItem(REQUESTS), '["saved-a","later"]');
  assert.deepEqual(underScopes(f, [raw]), [prefix + "registry:" + JSON.stringify(raw)]);
});

test("a former registry is taken when its wallet opens after another wallet opened here", () => {
  const { f, raw, earlier, open } = upgrade();
  const stranger = open("b");
  stranger.setItem(REQUESTS, '["saved-b"]');
  // Wallet a's former registry was left alone, and its old tab still saves.
  const old = earlier()("a");
  old.setItem(REQUESTS, '["saved-a","more"]');
  const store = open("a");
  assert.equal(store.getItem(REQUESTS), '["saved-a","more"]');
  assert.equal(store.getItem(CARD), "card-a");
  assert.throws(() => old.setItem(REQUESTS, '["unseen"]'), /could not be read/);
  assert.deepEqual(underScopes(f, [raw]), [prefix + "registry:" + JSON.stringify(raw)]);
  assert.ok(![...f.saved.values()].includes('["saved-b"]'), "the replaced wallet is retired as usual");
});

test("deletions owed here run before a move is recorded, freeing the room it needs", () => {
  const { f, open } = upgrade();
  // Wallet b opened here first and holds a payload; a's former registry waits.
  open("b").setItem(REQUESTS, '["saved-b"]');
  const setItem = f.storage.setItem;
  f.storage.setItem = (key, value) => {
    if (value.includes("moving") && [...f.saved.values()].includes('["saved-b"]')) throw new DOMException("full", "QuotaExceededError");
    setItem(key, value);
  };
  const store = open("a");
  assert.equal(store.getItem(REQUESTS), '["saved-a"]');
  assert.deepEqual(store.cleanup().failures, []);
});

// A tab of an earlier build that started a former registry for wallet "a"
// while the marker could not be written, after the upgraded app opened it.
function lateRegistry() {
  const f = fixture();
  const scopes = formerNetworkScopes(L1);
  const manager = () => createWalletMetadata({ storage: f.storage, formerScopes: scopes });
  const open = owner => { const store = manager(); store.activate(owner, "network-id"); return store; };
  const setItem = f.storage.setItem;
  f.storage.setItem = (key, value) => { if (!key.includes("network-id")) throw new DOMException("write blocked", "QuotaExceededError"); setItem(key, value); };
  const store = open("a");
  f.storage.setItem = setItem;
  const late = createWalletMetadata({ storage: f.storage, scope: scopes[0] }); late.activate("a");
  late.setItem(REQUESTS, '["late"]');
  return { f, scopes, late, open, store };
}

test("a retired wallet's former-scope entries are deleted with it", () => {
  const { f, scopes, late, open } = lateRegistry();
  // The old tab had replaced another wallet whose deletion it still owed.
  f.state.removals = true;
  const first = createWalletMetadata({ storage: f.storage, scope: scopes[1] });
  first.activate("c"); first.setItem(REQUESTS, '["owed-c"]'); first.activate("a"); first.setItem(REQUESTS, '["late-too"]');
  f.state.removals = false;
  open("b");
  for (const value of ['["late"]', '["late-too"]', '["owed-c"]']) assert.ok(![...f.saved.values()].includes(value), value);
  assert.equal(open("a").getItem(REQUESTS), null);
  assert.throws(() => late.getItem(REQUESTS), /could not be read/);
});

test("a former registry that cannot be read holds up neither cleanup nor a returning wallet", () => {
  const { f, scopes, open } = lateRegistry();
  f.saved.set(prefix + "registry:" + JSON.stringify(scopes[1]), "not a registry");
  assert.deepEqual(open("b").cleanup().failures, []);
  const back = open("a");
  assert.deepEqual(back.cleanup().failures, []);
  back.setItem(REQUESTS, '["again"]');
  assert.equal(f.saved.get(prefix + "registry:" + JSON.stringify(scopes[1])), "not a registry");
});

test("a move made on a later activation of the same wallet tells the tab's listeners", () => {
  const { store } = lateRegistry();
  let told = 0;
  store.subscribe(() => told++);
  // An action bound before its activation made the move still applies.
  const bound = store.bind();
  store.activate("a", "network-id");
  assert.equal(told, 1);
  assert.equal(bound.getItem(REQUESTS), '["late"]');
  store.activate("a", "network-id");
  assert.equal(told, 1, "nothing moved, nothing to tell");
});

test("another wallet opening over an interrupted move retires the wallet that was moving", () => {
  const { f, open, failing } = upgrade();
  // The request moved; the contact card could not be written.
  failing(key => key.includes("network-id") && key.includes(CARD), () => assert.throws(() => open("a").getItem(REQUESTS), /awaiting activation/));
  assert.ok([...f.saved].some(([key, value]) => key.includes("network-id") && value === '["saved-a"]'));
  // A rotated L1 validator key no longer names the scope the move came from.
  const rotated = createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes({ ...L1, validator: "v2" }) });
  rotated.activate("b", "network-id");
  assert.equal(rotated.getItem(REQUESTS), null);
  assert.ok(![...f.saved.values()].some(value => value === '["saved-a"]' || value === "card-a"));
  const other = open("b");
  assert.equal(other.getItem(REQUESTS), null);
  other.setItem(REQUESTS, '["saved-b"]');
  assert.ok(![...f.saved.values()].some(value => value === '["saved-a"]' || value === "card-a"));
  // Restoring the first wallet finds nothing left of the unfinished move.
  const back = open("a");
  assert.equal(back.getItem(REQUESTS), null);
  assert.equal(back.getItem(CARD), null);
});

test("a store too full to hold the entries twice still moves them", () => {
  const { f, open } = upgrade();
  const size = () => [...f.saved].reduce((total, [key, value]) => total + key.length + value.length, 0);
  f.saved.set("filler", "");
  const big = JSON.stringify(["saved-a", "x".repeat(4000)]);
  for (const [key] of [...f.saved]) if (key.includes(REQUESTS)) f.saved.set(key, big);
  // Room for the new registry and little else: no payload fits a second time.
  const limit = size() + 200;
  const setItem = f.storage.setItem;
  f.storage.setItem = (key, value) => {
    const grown = size() - (f.saved.has(key) ? key.length + f.saved.get(key).length : 0) + key.length + value.length;
    if (grown > limit) throw new DOMException("full", "QuotaExceededError");
    setItem(key, value);
  };
  const store = open("a");
  assert.equal(store.getItem(REQUESTS), big);
  assert.equal(store.getItem(CARD), "card-a");
  assert.ok(size() <= limit);
});

test("adoption finishes a deletion the former scope still owed before showing anything", () => {
  const f = fixture();
  const [raw] = formerNetworkScopes(L1);
  const earlier = () => createWalletMetadata({ storage: f.storage, scope: raw });
  const first = earlier(); first.activate("a"); first.setItem(REQUESTS, '["old-a"]');
  // Wallet b replaced a while removals failed, then a came back: a is the
  // owner and still awaits deletion.
  f.state.removals = true;
  const replaced = earlier(); replaced.activate("b");
  const returned = earlier(); returned.activate("a");
  assert.throws(() => returned.getItem(REQUESTS), /awaiting cleanup/);

  const open = () => createWalletMetadata({ storage: f.storage, formerScopes: formerNetworkScopes(L1) });
  const blocked = open(); blocked.activate("a", "network-id");
  assert.throws(() => blocked.getItem(REQUESTS), /awaiting activation/);
  f.state.removals = false;
  const store = open(); store.activate("a", "network-id");
  assert.equal(store.getItem(REQUESTS), null, "the entries marked for deletion are gone, not restored");
  assert.ok(![...f.saved.values()].includes('["old-a"]'));
});

test("networks with different identities keep their wallets' metadata apart", () => {
  const f = fixture();
  const on = id => { const store = createWalletMetadata({ storage: f.storage }); return owner => { store.activate(owner, id); return store; }; };
  on("network-1")("a").setItem(REQUESTS, '["on-1"]');
  // Another network on the same origin, with another wallet: nothing retires.
  on("network-2")("b").setItem(REQUESTS, '["on-2"]');
  assert.equal(on("network-1")("a").getItem(REQUESTS), '["on-1"]');
  assert.equal(on("network-2")("b").getItem(REQUESTS), '["on-2"]');
  assert.throws(() => createWalletMetadata({ storage: f.storage }).activate("a"), /network is required/);
});

test("an activation that cannot read the registry knows no generation, not the one it cached", () => {
  const f = fixture();
  const here = f.manager();
  here.activate("a");
  assert.equal(here.generation, 1);
  // Another tab installs wallet b, then the original keyfile returns: the
  // durable generation has moved on twice since this tab read it.
  const other = f.manager();
  other.activate("b");
  other.activate("a");
  assert.equal(f.registry().generation, 3);
  // This tab's next turn cannot read the registry: the generation it
  // cached (1) must not stand, or a view minted under it would pass.
  f.state.reads = true;
  here.activate("a");
  assert.equal(here.generation, null);
  f.state.reads = false;
  here.activate("a");
  assert.equal(here.generation, 3);
});
