import assert from "node:assert/strict";
import test from "node:test";
import { ShieldedWallet } from "../dist/index.js";

// What is stored is decided and changed in turns: under the wallet's lock,
// and, for every change, under the storage-wide one. Run through the
// browser entry with a stand-in for the module that keeps wallets by name,
// with Node's Web Locks and, as in Node 22, without them.
const network = { publisher: "http://publisher.invalid", chain: "local", uniqueness_window: 200, max_anchor_age: 100 };
const W1 = "one two three four five six seven eight nine ten eleven twelve";
const W2 = "twelve eleven ten nine eight seven six five four three two one";

// The wallets kept, by name, as their words; and which name holds each.
const kept = new Map();
const names = new Map();
const tick = () => new Promise((resolve) => setTimeout(resolve, 1));
let beforeRestoreWrite;
function checkName(words, name) {
  const holder = names.get(words);
  if (holder !== undefined && holder !== name && kept.get(holder) === words) throw new Error("this wallet is already kept here");
}
function store(words, name) {
  kept.set(name, words);
  names.set(words, name);
}

function withNavigator(t, navigator) {
  const original = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  Object.defineProperty(globalThis, "navigator", { value: navigator, configurable: true });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "navigator", original);
    else delete globalThis.navigator;
  });
}
// Every call of a wallet is there, and does nothing; a wallet is no promise.
const prototype = new Proxy({}, { get: (_, key) => (key === "then" ? undefined : () => {}) });
const raw = Object.create(prototype);
const calls = {
  test_mock_proofs: () => true,
  use_storage() {},
  exists: (name) => kept.has(name),
  stored_mnemonic: (name) => kept.get(name) ?? null,
  async open(_, name) {
    if (!kept.has(name)) throw new Error("no wallet");
    return Object.assign(Object.create(raw), { words: kept.get(name) });
  },
  // As the module does: the backup is fetched, then the name that holds the
  // wallet is looked up, and the keyfile and the record are written apart.
  async restore(_, words, replace, name) {
    await tick();
    checkName(words, name);
    await beforeRestoreWrite?.();
    await tick();
    store(words, name);
  },
  import_keyfile(_, bytes, replace, name) {
    const words = new TextDecoder().decode(bytes);
    checkName(words, name);
    store(words, name);
  },
};
const GlassWallet = new Proxy(function GlassWallet() {}, {
  get: (_, key) => (key === "prototype" ? prototype : calls[key] ?? (() => {})),
});
const module = { GlassWallet };
const options = (name) => ({ module, network, name, sync: false });

test("initialize opens the wallet its words name, not one stored meanwhile", async (t) => {
  kept.clear();
  names.clear();
  store(W1, "a");
  // Another tab replaces the wallet with another between what initialize
  // reads as stored and the grant of the wallet's lock.
  let replaced = false;
  withNavigator(t, {
    locks: {
      async request(name, ...args) {
        if (name === "shielded-csv-wallet-sdk:a" && !replaced) {
          replaced = true;
          store(W2, "a");
        }
        return args.at(-1)({ name });
      },
    },
  });
  await assert.rejects(ShieldedWallet.initialize({ mnemonicOrSeed: W1, options: options("a") }), /a wallet, or a keyfile this version cannot read, is stored here/);
  assert.equal(replaced, true);
  assert.equal(kept.get("a"), W2);
  // Its own words open it.
  const { wallet } = await ShieldedWallet.initialize({ mnemonicOrSeed: ` ${W2.replaceAll(" ", "  ")} `, options: options("a") });
  await wallet.cleanup();
  const reopened = await ShieldedWallet.initialize({ mnemonicOrSeed: null, create: false, options: options("a") });
  await reopened.wallet.cleanup();
});

async function restoreTwice() {
  kept.clear();
  names.clear();
  const results = await Promise.allSettled([
    ShieldedWallet.initialize({ mnemonicOrSeed: W1, options: options("a") }),
    ShieldedWallet.initialize({ mnemonicOrSeed: W1, options: options("b") }),
  ]);
  try {
    const refused = results.filter((result) => result.status === "rejected");
    assert.equal(refused.length, 1);
    assert.match(refused[0].reason.message, /already kept here/);
    assert.deepEqual([...kept.keys()], [results[0].status === "fulfilled" ? "a" : "b"]);
  } finally {
    for (const result of results) {
      if (result.status === "fulfilled") await result.value.wallet.cleanup();
    }
  }
}

test("restores of one wallet under two names take turns, and one is refused", restoreTwice);

test("without Web Locks, the restores of a Node process take turns", async (t) => {
  withNavigator(t, {});
  await restoreTwice();
});

test("an import waits for the same wallet's restore under another name", async (t) => {
  kept.clear();
  names.clear();
  withNavigator(t, {});
  const checked = Promise.withResolvers();
  const resume = Promise.withResolvers();
  beforeRestoreWrite = () => {
    checked.resolve();
    return resume.promise;
  };
  const restoring = ShieldedWallet.initialize({ mnemonicOrSeed: W1, options: options("a") });
  try {
    await Promise.race([checked.promise, restoring]);
    const importing = ShieldedWallet.importKeyfile(new TextEncoder().encode(W1), options("b"));
    const outcome = importing.then(() => "imported", (error) => error.message);
    await new Promise((resolve) => setImmediate(resolve));
    const storedBeforeRestore = kept.has("b");
    resume.resolve();
    assert.match(await outcome, /already kept here/);
    assert.equal(storedBeforeRestore, false);
    assert.deepEqual([...kept.keys()], ["a"]);
  } finally {
    resume.resolve();
    beforeRestoreWrite = undefined;
    const { wallet } = await restoring;
    await wallet.cleanup();
  }
});
