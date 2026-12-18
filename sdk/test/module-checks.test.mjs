import assert from "node:assert/strict";
import test from "node:test";
import { ShieldedWallet } from "../dist/index.js";

// What `connect` checks of the options and of the module before it uses
// either: run through the browser entry, with a stand-in for the module.
const network = { publisher: "http://publisher.invalid", chain: "local", uniqueness_window: 200, max_anchor_age: 100 };

test("a named wallet needs a module whose calls take a name", async () => {
  // Main's module before named wallets: its calls take no name.
  const older = { ShieldedCsvWallet: { use_storage() {}, exists() { return false; } } };
  await assert.rejects(ShieldedWallet.exists({ module: older, network, name: "alice" }), /keeps one wallet only: it does not take options\.name yet/);
  const noStorage = { ShieldedCsvWallet: { exists(name) { return name !== undefined; } } };
  await assert.rejects(ShieldedWallet.exists({ module: noStorage, network, name: "alice" }), /does not take options\.name yet/);
});

test("a page without Web Locks is refused; Node without them is not", async () => {
  const older = { ShieldedCsvWallet: { use_storage() {}, exists() { return false; } } };
  const navigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  const process = globalThis.process;
  Object.defineProperty(globalThis, "navigator", { value: {}, configurable: true });
  let page, node;
  try {
    // The check runs as the call is made, before its first await.
    node = ShieldedWallet.exists({ module: older, network });
    globalThis.process = undefined;
    page = ShieldedWallet.exists({ module: older, network });
  } finally {
    globalThis.process = process;
    Object.defineProperty(globalThis, "navigator", navigator);
  }
  await assert.rejects(page, /needs Web Locks, which this browser does not have/);
  // Past that check, to the module's.
  await assert.rejects(node, /lacks calls this SDK makes/);
});

test("a name the module would refuse is refused before anything is loaded", async () => {
  for (const name of ["", "a b", "x".repeat(65), "ü", 7]) {
    await assert.rejects(ShieldedWallet.exists({ source: "http://source.invalid/sdk/", network, name }), {
      name: "TypeError",
      message: "a wallet's name is 1 to 64 of the characters A-Z, a-z, 0-9, _ and -",
    });
  }
});

test("the unnamed wallet of localStorage is refused where it is the wallet app's", async () => {
  const older = { ShieldedCsvWallet: { use_storage() {}, exists() { return false; } } };
  const process = globalThis.process;
  const navigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  const values = new Map();
  const page = (origin, call) => {
    globalThis.location = { href: `${origin}/shop/`, origin };
    globalThis.localStorage = { getItem: (key) => values.get(key) ?? null };
    // A page has Web Locks, whether or not this Node has them (22 does not).
    Object.defineProperty(globalThis, "navigator", { value: { locks: { request: () => assert.fail("no lock is taken here") } }, configurable: true });
    globalThis.process = undefined;
    try {
      // Refused as the call is made, before its first await.
      return call();
    } finally {
      globalThis.process = process;
      if (navigator) Object.defineProperty(globalThis, "navigator", navigator);
      else delete globalThis.navigator;
      delete globalThis.location;
      delete globalThis.localStorage;
    }
  };
  const app = /the unnamed wallet of this origin's localStorage is the wallet app's/;
  const source = "https://wallet.example/sdk/";
  // On the app's own origin, the one the pay links go to.
  await assert.rejects(page("https://wallet.example", () => ShieldedWallet.exists({ module: older, network, source })), app);
  await assert.rejects(page("https://shop.example", () => ShieldedWallet.exists({ module: older, network, walletUrl: "https://shop.example/app/" })), app);
  // The page's localStorage named as the storage is the same store.
  await assert.rejects(page("https://wallet.example", () => ShieldedWallet.exists({ module: older, network, source, storage: globalThis.localStorage })), app);
  // Elsewhere, until the app kept a wallet there.
  await assert.rejects(page("https://shop.example", () => ShieldedWallet.exists({ module: older, network, source })), /lacks calls this SDK makes/);
  values.set("shielded_csv_keyfile_seq", "3");
  await assert.rejects(page("https://shop.example", () => ShieldedWallet.exists({ module: older, network, source })), app);
  // A named wallet, or one in a storage of the page's own, is the SDK's.
  await assert.rejects(page("https://wallet.example", () => ShieldedWallet.exists({ module: older, network, source, name: "shop" })), /does not take options\.name yet/);
});

test("calls made together load one module, and one that would load another is refused at once", async (t) => {
  const { source, temp } = await import("./source.mjs");
  const fs = await import("node:fs");
  const path = await import("node:path");
  const root = temp();
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const served = new URL(`file://${source(path.join(root, "source"))}/`);
  // The browser entry fetches; Node's fetch reads no file: URL, so this does.
  const fetched = [];
  t.mock.method(globalThis, "fetch", async (url) => {
    const href = String(url instanceof Request ? url.url : url);
    fetched.push(href.slice(served.href.length));
    if (!fs.existsSync(new URL(href))) return new Response(null, { status: 404 });
    const type = href.endsWith(".wasm") ? "application/wasm" : "application/json";
    return new Response(fs.readFileSync(new URL(href)), { headers: { "content-type": type } });
  });
  const values = new Map();
  const storage = { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: (k) => values.delete(k) };
  const options = { source: served.href, network, storage };

  // A pinned call and an unpinned one, made together: the second is refused
  // before anything is fetched for it.
  const pinned = ShieldedWallet.exists({ ...options, moduleHash: "ab".repeat(32) });
  const unpinnedMeanwhile = ShieldedWallet.exists(options);
  await assert.rejects(unpinnedMeanwhile, /already loaded the wallet module from another source or under another moduleHash/);
  // The pin names a build the source does not have: nothing was loaded, so the choice is free again.
  await assert.rejects(pinned, /HTTP 404/);
  assert.ok(fetched.every((name) => name.startsWith("abababababababab/")), fetched.join());

  // Unpinned calls made together share one load.
  fetched.length = 0;
  assert.deepEqual(await Promise.all([ShieldedWallet.exists(options), ShieldedWallet.exists(options)]), [false, false]);
  assert.equal(fetched.filter((name) => name === "manifest.json").length, 1, fetched.join());
  // And the choice stays.
  await assert.rejects(ShieldedWallet.exists({ ...options, moduleHash: "ab".repeat(32) }), /already loaded the wallet module/);
  await assert.rejects(ShieldedWallet.exists({ ...options, storage: { ...storage } }), /in another storage/);
});
