import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// Exercise the compiled storage option where there is no page: no Window
// and no localStorage are defined here, as in Node.js or a worker.
test("WASM keeps the keyfile in the storage its host gives", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  assert.throws(() => GlassWallet.exists(), /localStorage is not available/);

  // A storage that cannot save refuses the wallet rather than losing it.
  GlassWallet.use_storage({
    getItem: () => null,
    setItem: () => { throw new Error("disk full"); },
    removeItem: () => {},
  });
  await assert.rejects(GlassWallet.create(network), /disk full/);
  // Whatever it throws is reported, and the call ends.
  GlassWallet.use_storage({ getItem: () => { throw null; }, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => GlassWallet.exists(), /the storage threw/);
  await assert.rejects(GlassWallet.create(network), /the storage threw/);
  GlassWallet.use_storage({ getItem: () => null, setItem: () => { throw { code: "EIO" }; }, removeItem: () => {} });
  await assert.rejects(GlassWallet.create(network), /EIO/);

  // So does one that would save later: nothing tells whether it did.
  assert.throws(() => GlassWallet.use_storage({ getItem: () => null }), /setItem/);
  GlassWallet.use_storage({ getItem: () => null, setItem: async () => {}, removeItem: () => {} });
  await assert.rejects(GlassWallet.create(network), /setItem returned a promise/);
  GlassWallet.use_storage({ getItem: async () => null, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => GlassWallet.exists(), /getItem must return a string or null/);
  // Nor is a read that returns nothing taken for no wallet stored.
  GlassWallet.use_storage({ getItem: () => undefined, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => GlassWallet.exists(), /getItem must return a string or null/);

  const saved = new Map();
  GlassWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  });
  assert.equal(GlassWallet.exists(), false);
  const made = await GlassWallet.create(network);
  assert.deepEqual([...saved.keys()], ["glass_wallet_keyfile"]);
  assert.equal(GlassWallet.exists(), true);
  const opened = await GlassWallet.open(network);
  let file;
  try {
    assert.equal(opened.identity(), made.identity);
    file = opened.export_keyfile();
  } finally {
    opened.free();
    made.wallet.free();
  }
  GlassWallet.clear_keyfile();
  assert.equal(saved.size, 0);

  GlassWallet.use_storage(undefined);
  assert.throws(() => GlassWallet.exists(), /localStorage is not available/);
  // A call that stores nothing and looks at nothing stored needs no storage.
  assert.equal(typeof GlassWallet.checked_keyfile(network, file, true), "string");
  assert.throws(() => GlassWallet.checked_keyfile(network, file, false), /localStorage is not available/);
});

test("WASM takes the storage named when a call is made", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const store = () => {
    const saved = new Map();
    return { saved, getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) };
  };
  const [first, second] = [store(), store()];
  const open = [];
  try {
    // Another storage is named before the first call's promise has settled.
    GlassWallet.use_storage(first);
    const creating = GlassWallet.create(network);
    GlassWallet.use_storage(second);
    const [a, b] = await Promise.all([creating, GlassWallet.create(network)]);
    open.push(a.wallet, b.wallet);
    assert.notEqual(a.identity, b.identity);
    assert.equal(GlassWallet.keyfile_identity(first.saved.get("glass_wallet_keyfile")), a.identity);
    assert.equal(GlassWallet.keyfile_identity(second.saved.get("glass_wallet_keyfile")), b.identity);

    GlassWallet.use_storage(first);
    const opening = GlassWallet.open(network);
    GlassWallet.use_storage(second);
    const [opened, other] = await Promise.all([opening, GlassWallet.open(network)]);
    open.push(opened, other);
    assert.equal(opened.identity(), a.identity);
    assert.equal(other.identity(), b.identity);
  } finally {
    for (const wallet of open) wallet.free();
    GlassWallet.use_storage(undefined);
  }
});

test("WASM keeps an open wallet in the storage it was opened in", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const store = () => {
    const saved = new Map();
    return { saved, getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) };
  };
  const [first, second] = [store(), store()];
  GlassWallet.use_storage(first);
  const a = (await GlassWallet.create(network)).wallet;
  GlassWallet.use_storage(second);
  const b = (await GlassWallet.create(network)).wallet;
  try {
    const before = second.saved.get("glass_wallet_keyfile");
    const own = first.saved.get("glass_wallet_keyfile");
    // A save of the first wallet, made while the second's storage is named.
    await a.new_request();
    assert.equal(second.saved.get("glass_wallet_keyfile"), before, "the other wallet's keyfile is untouched");
    assert.notEqual(first.saved.get("glass_wallet_keyfile"), own, "the save went to its own storage");
    const reopened = await a.reopen();
    try {
      assert.equal(reopened.identity(), a.identity());
      assert.notEqual(reopened.identity(), b.identity());
    } finally {
      reopened.free();
    }
  } finally {
    a.free();
    b.free();
    GlassWallet.use_storage(undefined);
  }
});

test("WASM keeps several wallets in one storage, each under its name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  GlassWallet.use_storage({ getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) });
  const open = [];
  try {
    const alice = await GlassWallet.create(network, "alice");
    const bob = await GlassWallet.create(network, "bob");
    const unnamed = await GlassWallet.create(network);
    open.push(alice.wallet, bob.wallet, unnamed.wallet);
    assert.equal(new Set([alice.identity, bob.identity, unnamed.identity]).size, 3);
    // The unnamed wallet's entry is all it leaves, as before there were names.
    assert.deepEqual([...saved.keys()].sort(), [
      "glass_wallet_keyfile",
      "glass_wallet_keyfile_alice",
      "glass_wallet_keyfile_bob",
      `glass_wallet_name_${alice.identity}`,
      `glass_wallet_name_${bob.identity}`,
    ].sort());
    assert.equal(saved.get(`glass_wallet_name_${alice.identity}`), "glass_wallet_keyfile_alice");

    // Three wallets open at once, each saving under its own key.
    const others = [saved.get("glass_wallet_keyfile_bob"), saved.get("glass_wallet_keyfile")];
    await alice.wallet.new_request();
    assert.deepEqual([saved.get("glass_wallet_keyfile_bob"), saved.get("glass_wallet_keyfile")], others);

    assert.equal(GlassWallet.exists("alice"), true);
    assert.equal(GlassWallet.exists("carol"), false);
    assert.equal(GlassWallet.stored_mnemonic("bob"), bob.mnemonic);
    await assert.rejects(GlassWallet.create(network, "alice"));
    const reopened = await GlassWallet.open(network, "bob");
    open.push(reopened);
    assert.equal(reopened.identity(), bob.identity);

    for (const name of ["", "a b", "a/b", "é", "x".repeat(65)]) {
      assert.throws(() => GlassWallet.exists(name), /a wallet's name is 1 to 64/, JSON.stringify(name));
    }

    GlassWallet.clear_keyfile("bob");
    assert.equal(GlassWallet.exists("bob"), false);
    assert.equal(saved.has(`glass_wallet_name_${bob.identity}`), false);
    assert.equal(GlassWallet.exists("alice"), true);
    assert.equal(GlassWallet.exists(), true);
  } finally {
    for (const wallet of open) wallet.free();
    GlassWallet.use_storage(undefined);
  }
});

test("WASM refuses a wallet its storage keeps under another name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  GlassWallet.use_storage({ getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) });
  const open = [];
  try {
    const alice = await GlassWallet.create(network, "alice");
    open.push(alice.wallet);
    const file = alice.wallet.export_keyfile();

    // A second copy, under a name or as the unnamed wallet, stores nothing.
    assert.throws(() => GlassWallet.import_keyfile(network, file, false, "bob"), /already kept here, in storage\[glass_wallet_keyfile_alice\]/);
    assert.throws(() => GlassWallet.import_keyfile(network, file, true), /already kept here, in storage\[glass_wallet_keyfile_alice\]/);
    assert.deepEqual([...saved.keys()].sort(), ["glass_wallet_keyfile_alice", `glass_wallet_name_${alice.identity}`]);
    // Its own name takes it again.
    GlassWallet.import_keyfile(network, file, true, "alice");

    // An entry copied by hand is not opened beside the one it was copied from.
    saved.set("glass_wallet_keyfile_copy", saved.get("glass_wallet_keyfile_alice"));
    await assert.rejects(GlassWallet.open(network, "copy"), /already kept here, in storage\[glass_wallet_keyfile_alice\]/);
    saved.delete("glass_wallet_keyfile_copy");

    // The unnamed wallet leaves no record and is found all the same.
    const unnamed = await GlassWallet.create(network);
    open.push(unnamed.wallet);
    assert.throws(() => GlassWallet.import_keyfile(network, unnamed.wallet.export_keyfile(), false, "bob"), /already kept here, in storage\[glass_wallet_keyfile\]/);

    // Removed under one name, the wallet may be kept under another.
    GlassWallet.clear_keyfile("alice");
    GlassWallet.import_keyfile(network, file, false, "bob");
    assert.equal(saved.get(`glass_wallet_name_${alice.identity}`), "glass_wallet_keyfile_bob");
    const moved = await GlassWallet.open(network, "bob");
    open.push(moved);
    assert.equal(moved.identity(), alice.identity);

    // A record left behind by a keyfile that was replaced does not stand in the way.
    const carol = await GlassWallet.create(network, "carol");
    open.push(carol.wallet);
    GlassWallet.import_keyfile(network, file, true, "bob");
    saved.set("glass_wallet_keyfile_bob", saved.get("glass_wallet_keyfile_carol"));
    saved.delete("glass_wallet_keyfile_carol");
    GlassWallet.import_keyfile(network, file, false, "dave");
    assert.equal(saved.get(`glass_wallet_name_${alice.identity}`), "glass_wallet_keyfile_dave");
  } finally {
    for (const wallet of open) wallet.free();
    GlassWallet.use_storage(undefined);
  }
});

test("WASM leaves nothing stored by a create that fails to record its name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let full = true;
  let failing = null;
  GlassWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => {
      if (full && key.startsWith("glass_wallet_name_")) throw new Error("quota exceeded");
      if (key === failing) throw new Error("disk full");
      saved.set(key, value);
    },
    removeItem: () => { throw new Error("read-only"); },
  });
  try {
    // The record is written before the keyfile: when it fails, nothing is
    // stored, and nothing has to be removed (this storage removes nothing).
    await assert.rejects(GlassWallet.create(network, "alice"), /quota exceeded/);
    assert.deepEqual([...saved.keys()], []);
    assert.equal(GlassWallet.exists("alice"), false);
    full = false;
    // A keyfile that cannot be stored after its record leaves only the
    // record, which is taken over by the next create.
    failing = "glass_wallet_keyfile_alice";
    await assert.rejects(GlassWallet.create(network, "alice"), /disk full/);
    assert.equal(GlassWallet.exists("alice"), false);
    const stale = [...saved.keys()];
    assert.equal(stale.length, 1);
    assert.equal(saved.get(stale[0]), "glass_wallet_keyfile_alice");
    failing = null;
    const alice = await GlassWallet.create(network, "alice");
    alice.wallet.free();
    assert.deepEqual([...saved.keys()].sort(), ["glass_wallet_keyfile_alice", `glass_wallet_name_${alice.identity}`, ...stale].sort());
    assert.equal(GlassWallet.keyfile_identity(saved.get("glass_wallet_keyfile_alice")), alice.identity);
  } finally {
    GlassWallet.use_storage(undefined);
  }
});

test("WASM removes the record of a wallet replaced under a name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let stuck = false;
  GlassWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => {
      if (stuck && key.startsWith("glass_wallet_name_")) throw new Error("storage locked");
      saved.delete(key);
    },
  });
  const records = () => [...saved.keys()].filter((key) => key.startsWith("glass_wallet_name_")).sort();
  try {
    const w = await GlassWallet.create(network, "alice");
    const v = await GlassWallet.create(network, "spare");
    const u = await GlassWallet.create(network, "other");
    const [fileV, fileU] = [v.wallet.export_keyfile(), u.wallet.export_keyfile()];
    for (const made of [w, v, u]) made.wallet.free();
    GlassWallet.clear_keyfile("spare");
    GlassWallet.clear_keyfile("other");

    GlassWallet.import_keyfile(network, fileV, true, "alice");
    assert.deepEqual(records(), [`glass_wallet_name_${v.identity}`]);
    GlassWallet.clear_keyfile("alice");
    assert.deepEqual(records(), []);
    assert.deepEqual([...saved.keys()], []);

    // A record that cannot be removed is only stale: the replace stands.
    GlassWallet.import_keyfile(network, fileV, false, "alice");
    stuck = true;
    GlassWallet.import_keyfile(network, fileU, true, "alice");
    assert.equal(GlassWallet.keyfile_identity(saved.get("glass_wallet_keyfile_alice")), u.identity);
    assert.deepEqual(records(), [`glass_wallet_name_${u.identity}`, `glass_wallet_name_${v.identity}`].sort());
    // And it stands in no one's way.
    stuck = false;
    GlassWallet.import_keyfile(network, fileV, false, "bob");
    assert.equal(saved.get(`glass_wallet_name_${v.identity}`), "glass_wallet_keyfile_bob");
  } finally {
    GlassWallet.use_storage(undefined);
  }
});

test("WASM refuses a wallet kept unnamed under the name a stale record gives", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let failing = null;
  GlassWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => {
      if (key === failing) throw new Error("disk full");
      saved.set(key, value);
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    const spare = await GlassWallet.create(network, "spare");
    const file = spare.wallet.export_keyfile();
    spare.wallet.free();
    GlassWallet.clear_keyfile("spare");

    // A named import whose keyfile cannot be stored leaves its record.
    failing = "glass_wallet_keyfile_alice";
    assert.throws(() => GlassWallet.import_keyfile(network, file, false, "alice"), /disk full/);
    assert.equal(saved.get(`glass_wallet_name_${spare.identity}`), "glass_wallet_keyfile_alice");
    failing = null;
    // The record names a key that holds nothing: the unnamed slot takes it.
    GlassWallet.import_keyfile(network, file, false);
    // The record names this key, but the wallet is kept unnamed.
    assert.throws(() => GlassWallet.import_keyfile(network, file, false, "alice"), /already kept here, in storage\[glass_wallet_keyfile\]/);
    assert.equal(GlassWallet.exists("alice"), false);
  } finally {
    GlassWallet.use_storage(undefined);
  }
});

test("WASM leaves no rejection unhandled from a storage that answers later", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const unhandled = [];
  const listener = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", listener);
  try {
    GlassWallet.use_storage({ getItem: () => null, setItem: async () => { throw new Error("later"); }, removeItem: () => {} });
    await assert.rejects(GlassWallet.create(network), /setItem returned a promise/);
    GlassWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: () => Promise.reject(new Error("later")) });
    assert.throws(() => GlassWallet.clear_keyfile(), /removeItem returned a promise/);
    GlassWallet.use_storage({ getItem: () => Promise.reject(new Error("later")), setItem: () => {}, removeItem: () => {} });
    assert.throws(() => GlassWallet.exists(), /getItem must return a string or null/);
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off("unhandledRejection", listener);
    GlassWallet.use_storage(undefined);
  }
});

test("WASM reports a gift keyfile it cannot remove", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const secret = GlassWallet.gift_secret();
  // With no storage in use there is nothing to remove.
  GlassWallet.clear_gift(network, secret);
  try {
    GlassWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: () => { throw new Error("storage locked"); } });
    assert.throws(() => GlassWallet.clear_gift(network, secret), /storage locked/);
    const removed = [];
    GlassWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: (key) => removed.push(key) });
    GlassWallet.clear_gift(network, secret);
    assert.equal(removed.length, 1);
    assert.match(removed[0], /^glass_gift_[0-9a-f]+$/);
  } finally {
    GlassWallet.use_storage(undefined);
  }
});

test("WASM stores one wallet of two creates under one name at once", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  // With a proof service configured, a create asks it for a root before it
  // saves: both creates find the name empty before either has saved. The
  // service is unreachable, and both go on offline.
  const network = {
    publisher: "http://publisher.invalid", vrpc: "http://vrpc.invalid", validator_url: "http://validator.invalid",
    validator: "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    chain: "local", sequencing: "validator", uniqueness_window: 200, max_anchor_age: 100,
  };
  const fetch = globalThis.fetch;
  globalThis.fetch = () => new Promise((_, reject) => setTimeout(() => reject(new TypeError("offline")), 5));
  const saved = new Map();
  const events = [];
  GlassWallet.use_storage({
    getItem: (key) => {
      if (key === "glass_wallet_keyfile_alice") events.push("read");
      return saved.get(key) ?? null;
    },
    setItem: (key, value) => {
      if (key === "glass_wallet_keyfile_alice") events.push("write");
      saved.set(key, value);
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    const results = await Promise.allSettled([GlassWallet.create(network, "alice"), GlassWallet.create(network, "alice")]);
    assert.deepEqual(events.slice(0, 2), ["read", "read"], "both found the name empty before either saved");
    const made = results.filter((result) => result.status === "fulfilled");
    const refused = results.filter((result) => result.status === "rejected");
    assert.equal(made.length, 1);
    assert.equal(refused.length, 1);
    assert.match(String(refused[0].reason), /a wallet already exists at storage\[glass_wallet_keyfile_alice\]/);
    assert.equal(GlassWallet.keyfile_identity(saved.get("glass_wallet_keyfile_alice")), made[0].value.identity);
    assert.equal(saved.get(`glass_wallet_name_${made[0].value.identity}`), "glass_wallet_keyfile_alice");
    made[0].value.wallet.free();
  } finally {
    globalThis.fetch = fetch;
    GlassWallet.use_storage(undefined);
  }
});

test("WASM keeps a new wallet's record when its keyfile cannot be read back", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let broken = false;
  GlassWallet.use_storage({
    getItem: (key) => {
      if (broken && key === "glass_wallet_keyfile_alice") throw new Error("unreadable");
      return saved.get(key) ?? null;
    },
    setItem: (key, value) => {
      saved.set(key, value);
      // Stored, then a failure: and the storage can no longer be read.
      if (key === "glass_wallet_keyfile_alice") {
        broken = true;
        throw new Error("disk full");
      }
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    await assert.rejects(GlassWallet.create(network, "alice"));
    const identity = GlassWallet.keyfile_identity(saved.get("glass_wallet_keyfile_alice"));
    assert.equal(saved.get(`glass_wallet_name_${identity}`), "glass_wallet_keyfile_alice", "the keyfile may be stored: its record stays");
  } finally {
    GlassWallet.use_storage(undefined);
  }
});
