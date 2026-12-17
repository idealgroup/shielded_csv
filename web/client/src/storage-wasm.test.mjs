import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// Exercise the compiled storage option where there is no page: no Window
// and no localStorage are defined here, as in Node.js or a worker.
test("WASM keeps the keyfile in the storage its host gives", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  assert.throws(() => ShieldedCsvWallet.exists(), /localStorage is not available/);

  // A storage that cannot save refuses the wallet rather than losing it.
  ShieldedCsvWallet.use_storage({
    getItem: () => null,
    setItem: () => { throw new Error("disk full"); },
    removeItem: () => {},
  });
  await assert.rejects(ShieldedCsvWallet.create(network), /disk full/);
  // Whatever it throws is reported, and the call ends.
  ShieldedCsvWallet.use_storage({ getItem: () => { throw null; }, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => ShieldedCsvWallet.exists(), /the storage threw/);
  await assert.rejects(ShieldedCsvWallet.create(network), /the storage threw/);
  ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: () => { throw { code: "EIO" }; }, removeItem: () => {} });
  await assert.rejects(ShieldedCsvWallet.create(network), /EIO/);

  // So does one that would save later: nothing tells whether it did.
  assert.throws(() => ShieldedCsvWallet.use_storage({ getItem: () => null }), /setItem/);
  ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: async () => {}, removeItem: () => {} });
  await assert.rejects(ShieldedCsvWallet.create(network), /setItem returned a promise/);
  ShieldedCsvWallet.use_storage({ getItem: async () => null, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => ShieldedCsvWallet.exists(), /getItem must return a string or null/);
  // Nor is a read that returns nothing taken for no wallet stored.
  ShieldedCsvWallet.use_storage({ getItem: () => undefined, setItem: () => {}, removeItem: () => {} });
  assert.throws(() => ShieldedCsvWallet.exists(), /getItem must return a string or null/);

  const saved = new Map();
  ShieldedCsvWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  });
  assert.equal(ShieldedCsvWallet.exists(), false);
  const made = await ShieldedCsvWallet.create(network);
  assert.deepEqual([...saved.keys()], ["shielded_csv_wallet_keyfile"]);
  assert.equal(ShieldedCsvWallet.exists(), true);
  const opened = await ShieldedCsvWallet.open(network);
  let file;
  try {
    assert.equal(opened.identity(), made.identity);
    file = opened.export_keyfile();
  } finally {
    opened.free();
    made.wallet.free();
  }
  ShieldedCsvWallet.clear_keyfile();
  assert.equal(saved.size, 0);

  ShieldedCsvWallet.use_storage(undefined);
  assert.throws(() => ShieldedCsvWallet.exists(), /localStorage is not available/);
  // A call that stores nothing and looks at nothing stored needs no storage.
  assert.equal(typeof ShieldedCsvWallet.checked_keyfile(network, file, true), "string");
  assert.throws(() => ShieldedCsvWallet.checked_keyfile(network, file, false), /localStorage is not available/);
});

test("WASM takes the storage named when a call is made", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const store = () => {
    const saved = new Map();
    return { saved, getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) };
  };
  const [first, second] = [store(), store()];
  const open = [];
  try {
    // Another storage is named before the first call's promise has settled.
    ShieldedCsvWallet.use_storage(first);
    const creating = ShieldedCsvWallet.create(network);
    ShieldedCsvWallet.use_storage(second);
    const [a, b] = await Promise.all([creating, ShieldedCsvWallet.create(network)]);
    open.push(a.wallet, b.wallet);
    assert.notEqual(a.identity, b.identity);
    assert.equal(ShieldedCsvWallet.keyfile_identity(first.saved.get("shielded_csv_wallet_keyfile")), a.identity);
    assert.equal(ShieldedCsvWallet.keyfile_identity(second.saved.get("shielded_csv_wallet_keyfile")), b.identity);

    ShieldedCsvWallet.use_storage(first);
    const opening = ShieldedCsvWallet.open(network);
    ShieldedCsvWallet.use_storage(second);
    const [opened, other] = await Promise.all([opening, ShieldedCsvWallet.open(network)]);
    open.push(opened, other);
    assert.equal(opened.identity(), a.identity);
    assert.equal(other.identity(), b.identity);
  } finally {
    for (const wallet of open) wallet.free();
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM keeps an open wallet in the storage it was opened in", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const store = () => {
    const saved = new Map();
    return { saved, getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) };
  };
  const [first, second] = [store(), store()];
  ShieldedCsvWallet.use_storage(first);
  const a = (await ShieldedCsvWallet.create(network)).wallet;
  ShieldedCsvWallet.use_storage(second);
  const b = (await ShieldedCsvWallet.create(network)).wallet;
  try {
    const before = second.saved.get("shielded_csv_wallet_keyfile");
    const own = first.saved.get("shielded_csv_wallet_keyfile");
    // A save of the first wallet, made while the second's storage is named.
    await a.new_request();
    assert.equal(second.saved.get("shielded_csv_wallet_keyfile"), before, "the other wallet's keyfile is untouched");
    assert.notEqual(first.saved.get("shielded_csv_wallet_keyfile"), own, "the save went to its own storage");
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
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM keeps several wallets in one storage, each under its name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  ShieldedCsvWallet.use_storage({ getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) });
  const open = [];
  try {
    const alice = await ShieldedCsvWallet.create(network, "alice");
    const bob = await ShieldedCsvWallet.create(network, "bob");
    const unnamed = await ShieldedCsvWallet.create(network);
    open.push(alice.wallet, bob.wallet, unnamed.wallet);
    assert.equal(new Set([alice.identity, bob.identity, unnamed.identity]).size, 3);
    // The unnamed wallet's entry is all it leaves, as before there were names.
    assert.deepEqual([...saved.keys()].sort(), [
      "shielded_csv_wallet_keyfile",
      "shielded_csv_wallet_keyfile_alice",
      "shielded_csv_wallet_keyfile_bob",
      `shielded_csv_wallet_name_${alice.identity}`,
      `shielded_csv_wallet_name_${bob.identity}`,
    ].sort());
    assert.equal(saved.get(`shielded_csv_wallet_name_${alice.identity}`), "shielded_csv_wallet_keyfile_alice");

    // Three wallets open at once, each saving under its own key.
    const others = [saved.get("shielded_csv_wallet_keyfile_bob"), saved.get("shielded_csv_wallet_keyfile")];
    await alice.wallet.new_request();
    assert.deepEqual([saved.get("shielded_csv_wallet_keyfile_bob"), saved.get("shielded_csv_wallet_keyfile")], others);

    assert.equal(ShieldedCsvWallet.exists("alice"), true);
    assert.equal(ShieldedCsvWallet.exists("carol"), false);
    assert.equal(ShieldedCsvWallet.stored_mnemonic("bob"), bob.mnemonic);
    await assert.rejects(ShieldedCsvWallet.create(network, "alice"));
    const reopened = await ShieldedCsvWallet.open(network, "bob");
    open.push(reopened);
    assert.equal(reopened.identity(), bob.identity);

    for (const name of ["", "a b", "a/b", "é", "x".repeat(65)]) {
      assert.throws(() => ShieldedCsvWallet.exists(name), /a wallet's name is 1 to 64/, JSON.stringify(name));
    }

    ShieldedCsvWallet.clear_keyfile("bob");
    assert.equal(ShieldedCsvWallet.exists("bob"), false);
    assert.equal(saved.has(`shielded_csv_wallet_name_${bob.identity}`), false);
    assert.equal(ShieldedCsvWallet.exists("alice"), true);
    assert.equal(ShieldedCsvWallet.exists(), true);
  } finally {
    for (const wallet of open) wallet.free();
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM refuses a wallet its storage keeps under another name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  ShieldedCsvWallet.use_storage({ getItem: (key) => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: (key) => saved.delete(key) });
  const open = [];
  try {
    const alice = await ShieldedCsvWallet.create(network, "alice");
    open.push(alice.wallet);
    const file = alice.wallet.export_keyfile();

    // A second copy, under a name or as the unnamed wallet, stores nothing.
    assert.throws(() => ShieldedCsvWallet.import_keyfile(network, file, false, "bob"), /already kept here, in storage\[shielded_csv_wallet_keyfile_alice\]/);
    assert.throws(() => ShieldedCsvWallet.import_keyfile(network, file, true), /already kept here, in storage\[shielded_csv_wallet_keyfile_alice\]/);
    assert.deepEqual([...saved.keys()].sort(), ["shielded_csv_wallet_keyfile_alice", `shielded_csv_wallet_name_${alice.identity}`]);
    // Its own name takes it again.
    ShieldedCsvWallet.import_keyfile(network, file, true, "alice");

    // An entry copied by hand is not opened beside the one it was copied from.
    saved.set("shielded_csv_wallet_keyfile_copy", saved.get("shielded_csv_wallet_keyfile_alice"));
    await assert.rejects(ShieldedCsvWallet.open(network, "copy"), /already kept here, in storage\[shielded_csv_wallet_keyfile_alice\]/);
    saved.delete("shielded_csv_wallet_keyfile_copy");

    // The unnamed wallet leaves no record and is found all the same.
    const unnamed = await ShieldedCsvWallet.create(network);
    open.push(unnamed.wallet);
    assert.throws(() => ShieldedCsvWallet.import_keyfile(network, unnamed.wallet.export_keyfile(), false, "bob"), /already kept here, in storage\[shielded_csv_wallet_keyfile\]/);

    // Removed under one name, the wallet may be kept under another.
    ShieldedCsvWallet.clear_keyfile("alice");
    ShieldedCsvWallet.import_keyfile(network, file, false, "bob");
    assert.equal(saved.get(`shielded_csv_wallet_name_${alice.identity}`), "shielded_csv_wallet_keyfile_bob");
    const moved = await ShieldedCsvWallet.open(network, "bob");
    open.push(moved);
    assert.equal(moved.identity(), alice.identity);

    // A record left behind by a keyfile that was replaced does not stand in the way.
    const carol = await ShieldedCsvWallet.create(network, "carol");
    open.push(carol.wallet);
    ShieldedCsvWallet.import_keyfile(network, file, true, "bob");
    saved.set("shielded_csv_wallet_keyfile_bob", saved.get("shielded_csv_wallet_keyfile_carol"));
    saved.delete("shielded_csv_wallet_keyfile_carol");
    ShieldedCsvWallet.import_keyfile(network, file, false, "dave");
    assert.equal(saved.get(`shielded_csv_wallet_name_${alice.identity}`), "shielded_csv_wallet_keyfile_dave");
  } finally {
    for (const wallet of open) wallet.free();
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM leaves nothing stored by a create that fails to record its name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let full = true;
  let failing = null;
  ShieldedCsvWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => {
      if (full && key.startsWith("shielded_csv_wallet_name_")) throw new Error("quota exceeded");
      if (key === failing) throw new Error("disk full");
      saved.set(key, value);
    },
    removeItem: () => { throw new Error("read-only"); },
  });
  try {
    // The record is written before the keyfile: when it fails, nothing is
    // stored, and nothing has to be removed (this storage removes nothing).
    await assert.rejects(ShieldedCsvWallet.create(network, "alice"), /quota exceeded/);
    assert.deepEqual([...saved.keys()], []);
    assert.equal(ShieldedCsvWallet.exists("alice"), false);
    full = false;
    // A keyfile that cannot be stored after its record leaves only the
    // record, which is taken over by the next create.
    failing = "shielded_csv_wallet_keyfile_alice";
    await assert.rejects(ShieldedCsvWallet.create(network, "alice"), /disk full/);
    assert.equal(ShieldedCsvWallet.exists("alice"), false);
    const stale = [...saved.keys()];
    assert.equal(stale.length, 1);
    assert.equal(saved.get(stale[0]), "shielded_csv_wallet_keyfile_alice");
    failing = null;
    const alice = await ShieldedCsvWallet.create(network, "alice");
    alice.wallet.free();
    assert.deepEqual([...saved.keys()].sort(), ["shielded_csv_wallet_keyfile_alice", `shielded_csv_wallet_name_${alice.identity}`, ...stale].sort());
    assert.equal(ShieldedCsvWallet.keyfile_identity(saved.get("shielded_csv_wallet_keyfile_alice")), alice.identity);
  } finally {
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM removes the record of a wallet replaced under a name", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let stuck = false;
  ShieldedCsvWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => {
      if (stuck && key.startsWith("shielded_csv_wallet_name_")) throw new Error("storage locked");
      saved.delete(key);
    },
  });
  const records = () => [...saved.keys()].filter((key) => key.startsWith("shielded_csv_wallet_name_")).sort();
  try {
    const w = await ShieldedCsvWallet.create(network, "alice");
    const v = await ShieldedCsvWallet.create(network, "spare");
    const u = await ShieldedCsvWallet.create(network, "other");
    const [fileV, fileU] = [v.wallet.export_keyfile(), u.wallet.export_keyfile()];
    for (const made of [w, v, u]) made.wallet.free();
    ShieldedCsvWallet.clear_keyfile("spare");
    ShieldedCsvWallet.clear_keyfile("other");

    ShieldedCsvWallet.import_keyfile(network, fileV, true, "alice");
    assert.deepEqual(records(), [`shielded_csv_wallet_name_${v.identity}`]);
    ShieldedCsvWallet.clear_keyfile("alice");
    assert.deepEqual(records(), []);
    assert.deepEqual([...saved.keys()], []);

    // A record that cannot be removed is only stale: the replace stands.
    ShieldedCsvWallet.import_keyfile(network, fileV, false, "alice");
    stuck = true;
    ShieldedCsvWallet.import_keyfile(network, fileU, true, "alice");
    assert.equal(ShieldedCsvWallet.keyfile_identity(saved.get("shielded_csv_wallet_keyfile_alice")), u.identity);
    assert.deepEqual(records(), [`shielded_csv_wallet_name_${u.identity}`, `shielded_csv_wallet_name_${v.identity}`].sort());
    // And it stands in no one's way.
    stuck = false;
    ShieldedCsvWallet.import_keyfile(network, fileV, false, "bob");
    assert.equal(saved.get(`shielded_csv_wallet_name_${v.identity}`), "shielded_csv_wallet_keyfile_bob");
  } finally {
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM refuses a wallet kept unnamed under the name a stale record gives", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let failing = null;
  ShieldedCsvWallet.use_storage({
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => {
      if (key === failing) throw new Error("disk full");
      saved.set(key, value);
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    const spare = await ShieldedCsvWallet.create(network, "spare");
    const file = spare.wallet.export_keyfile();
    spare.wallet.free();
    ShieldedCsvWallet.clear_keyfile("spare");

    // A named import whose keyfile cannot be stored leaves its record.
    failing = "shielded_csv_wallet_keyfile_alice";
    assert.throws(() => ShieldedCsvWallet.import_keyfile(network, file, false, "alice"), /disk full/);
    assert.equal(saved.get(`shielded_csv_wallet_name_${spare.identity}`), "shielded_csv_wallet_keyfile_alice");
    failing = null;
    // The record names a key that holds nothing: the unnamed slot takes it.
    ShieldedCsvWallet.import_keyfile(network, file, false);
    // The record names this key, but the wallet is kept unnamed.
    assert.throws(() => ShieldedCsvWallet.import_keyfile(network, file, false, "alice"), /already kept here, in storage\[shielded_csv_wallet_keyfile\]/);
    assert.equal(ShieldedCsvWallet.exists("alice"), false);
  } finally {
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM leaves no rejection unhandled from a storage that answers later", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const unhandled = [];
  const listener = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", listener);
  try {
    ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: async () => { throw new Error("later"); }, removeItem: () => {} });
    await assert.rejects(ShieldedCsvWallet.create(network), /setItem returned a promise/);
    ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: () => Promise.reject(new Error("later")) });
    assert.throws(() => ShieldedCsvWallet.clear_keyfile(), /removeItem returned a promise/);
    ShieldedCsvWallet.use_storage({ getItem: () => Promise.reject(new Error("later")), setItem: () => {}, removeItem: () => {} });
    assert.throws(() => ShieldedCsvWallet.exists(), /getItem must return a string or null/);
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off("unhandledRejection", listener);
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM reports a gift keyfile it cannot remove", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const secret = ShieldedCsvWallet.gift_secret();
  // With no storage in use there is nothing to remove.
  ShieldedCsvWallet.clear_gift(network, secret);
  try {
    ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: () => { throw new Error("storage locked"); } });
    assert.throws(() => ShieldedCsvWallet.clear_gift(network, secret), /storage locked/);
    const removed = [];
    ShieldedCsvWallet.use_storage({ getItem: () => null, setItem: () => {}, removeItem: (key) => removed.push(key) });
    ShieldedCsvWallet.clear_gift(network, secret);
    assert.equal(removed.length, 1);
    assert.match(removed[0], /^shielded_csv_gift_[0-9a-f]+$/);
  } finally {
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM stores one wallet of two creates under one name at once", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  // With a proof service configured, a create asks it for a root before it
  // saves: both creates find the name empty before either has saved. The
  // service is unreachable, and both go on offline.
  const network = {
    publisher: "http://publisher.invalid", vrpc: "http://vrpc.invalid", validator_url: "http://validator.invalid",
    validator: "b0".repeat(49), // a service key's 49 bytes
    chain: "local", sequencing: "validator", uniqueness_window: 200, max_anchor_age: 100,
  };
  const fetch = globalThis.fetch;
  globalThis.fetch = () => new Promise((_, reject) => setTimeout(() => reject(new TypeError("offline")), 5));
  const saved = new Map();
  const events = [];
  ShieldedCsvWallet.use_storage({
    getItem: (key) => {
      if (key === "shielded_csv_wallet_keyfile_alice") events.push("read");
      return saved.get(key) ?? null;
    },
    setItem: (key, value) => {
      if (key === "shielded_csv_wallet_keyfile_alice") events.push("write");
      saved.set(key, value);
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    const results = await Promise.allSettled([ShieldedCsvWallet.create(network, "alice"), ShieldedCsvWallet.create(network, "alice")]);
    assert.deepEqual(events.slice(0, 2), ["read", "read"], "both found the name empty before either saved");
    const made = results.filter((result) => result.status === "fulfilled");
    const refused = results.filter((result) => result.status === "rejected");
    assert.equal(made.length, 1);
    assert.equal(refused.length, 1);
    assert.match(String(refused[0].reason), /a wallet already exists at storage\[shielded_csv_wallet_keyfile_alice\]/);
    assert.equal(ShieldedCsvWallet.keyfile_identity(saved.get("shielded_csv_wallet_keyfile_alice")), made[0].value.identity);
    assert.equal(saved.get(`shielded_csv_wallet_name_${made[0].value.identity}`), "shielded_csv_wallet_keyfile_alice");
    made[0].value.wallet.free();
  } finally {
    globalThis.fetch = fetch;
    ShieldedCsvWallet.use_storage(undefined);
  }
});

test("WASM keeps a new wallet's record when its keyfile cannot be read back", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  const saved = new Map();
  let broken = false;
  ShieldedCsvWallet.use_storage({
    getItem: (key) => {
      if (broken && key === "shielded_csv_wallet_keyfile_alice") throw new Error("unreadable");
      return saved.get(key) ?? null;
    },
    setItem: (key, value) => {
      saved.set(key, value);
      // Stored, then a failure: and the storage can no longer be read.
      if (key === "shielded_csv_wallet_keyfile_alice") {
        broken = true;
        throw new Error("disk full");
      }
    },
    removeItem: (key) => saved.delete(key),
  });
  try {
    await assert.rejects(ShieldedCsvWallet.create(network, "alice"));
    const identity = ShieldedCsvWallet.keyfile_identity(saved.get("shielded_csv_wallet_keyfile_alice"));
    assert.equal(saved.get(`shielded_csv_wallet_name_${identity}`), "shielded_csv_wallet_keyfile_alice", "the keyfile may be stored: its record stays");
  } finally {
    ShieldedCsvWallet.use_storage(undefined);
  }
});
