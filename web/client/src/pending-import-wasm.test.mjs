import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";
import { createPublicationRetries } from "./publication-retry.js";
import { createWalletDriver } from "./wallet-driver.js";
import { makeView } from "./wallet-view.js";

// The fixture is a public deterministic test wallet, never a funded wallet.
// Import its actual signed state through WASM, then exercise the production
// browser driver. Mock only transport and browser storage, not wallet history.
test("an imported pending keyfile without sent history pauses after 507 and retries the same sigil", async () => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  const saved = new Map();
  const storage = {
    getItem: key => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, String(value)),
    removeItem: key => saved.delete(key),
    get length() { return saved.size; },
    key: index => [...saved.keys()][index] ?? null,
  };
  globalThis.localStorage = storage;
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  const network = {
    publisher: "http://publisher.invalid", vrpc: "http://vrpc.invalid", validator_url: "http://validator.invalid",
    // Under validator sequencing the validator is the publisher.
    validator: "b0".repeat(49), // a service key's 49 bytes
    chain: "local", sequencing: "validator", uniqueness_window: 200, max_anchor_age: 100,
  };
  const fixtures = new URL("../../../crates/wallet/tests/fixtures/", import.meta.url);
  const fixture = JSON.parse(await fs.readFile(new URL("pending-current.json", fixtures), "utf8"));
  let submissions = 0;
  let submitted;
  globalThis.fetch = async request => {
    const url = new URL(request.url);
    let response;
    if (url.origin === network.publisher && url.pathname === "/status") {
      response = Response.json({consensus_version:fixture.consensus_version, pending:0, uniqueness_window:200, max_anchor_age:100, sequencing:"validator"});
    } else if (url.origin === network.publisher && url.pathname === "/tx" && request.method === "POST") {
      const body = new Uint8Array(await request.arrayBuffer());
      if (submitted) assert.ok(body.length === submitted.length && body.every((byte, i) => byte === submitted[i]), "retry changed the signed transaction");
      submitted = body;
      submissions++;
      response = new Response("persistence-required: configure durable publisher storage", {status:507});
    } else {
      assert.equal(url.origin, network.vrpc, "unexpected network request");
      response = new Response(null, {status:404});
    }
    Object.defineProperty(response, "url", {value:request.url});
    return response;
  };
  const wallets = [];
  try {
    await init({module_or_path:await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url))});
    const bytes = await fs.readFile(new URL(fixture.keyfile, fixtures));
    // A keyfile of another network is refused before anything is stored.
    assert.throws(() => GlassWallet.import_keyfile({ ...network, marker: "5c06" }, new Uint8Array(bytes), false), /was made on network/);
    assert.equal(saved.size, 0);
    // A restore is checked and staged without storing: the same refusals,
    // the keyfile entry's text handed back, and storage untouched.
    assert.throws(() => GlassWallet.checked_keyfile({ ...network, marker: "5c06" }, new Uint8Array(bytes), false), /was made on network/);
    // The app words both refusals by these messages (client-wallet.js, `refusal`).
    assert.throws(() => GlassWallet.checked_keyfile(network, new Uint8Array([56]), false), /keyfile is not a valid wallet/);
    const staged = GlassWallet.checked_keyfile(network, new Uint8Array(bytes), false);
    // The same wallet, re-encoded as a new copy of it (a fresh instance).
    const file = Buffer.from(bytes).toString("hex");
    assert.notEqual(staged, file);
    assert.equal(GlassWallet.keyfile_identity(staged), GlassWallet.keyfile_identity(file));
    assert.equal(saved.size, 0);
    GlassWallet.import_keyfile(network, new Uint8Array(bytes), false);
    const stored = [...saved.values()][0];
    assert.equal(GlassWallet.keyfile_identity(stored), GlassWallet.keyfile_identity(file));
    // Over a wallet stored here it is refused, as the import is.
    assert.throws(() => GlassWallet.checked_keyfile(network, new Uint8Array(bytes), false), /holds a wallet already/);
    // Asked to replace it, a copy again: every import is a new one.
    const again = GlassWallet.checked_keyfile(network, new Uint8Array(bytes), true);
    assert.notEqual(again, staged);
    assert.equal(GlassWallet.keyfile_identity(again), GlassWallet.keyfile_identity(file));
    // A stored entry that cannot be read is not taken for none: the read's
    // failure is the answer, and the wallet stored is not replaced.
    const read = storage.getItem;
    storage.getItem = () => { throw new Error("localStorage read failed"); };
    try {
      assert.throws(() => GlassWallet.checked_keyfile(network, new Uint8Array(bytes), false), /localStorage read failed/);
      assert.throws(() => GlassWallet.import_keyfile(network, new Uint8Array(bytes), false), /localStorage read failed/);
    } finally {
      storage.getItem = read;
    }
    assert.equal([...saved.values()][0], stored);
    // One that reads and is not a keyfile may go.
    saved.set("glass_wallet_keyfile", "not a keyfile");
    assert.equal(GlassWallet.keyfile_identity(GlassWallet.checked_keyfile(network, new Uint8Array(bytes), false)), GlassWallet.keyfile_identity(file));
    saved.set("glass_wallet_keyfile", staged);
    const imported = await GlassWallet.open(network);
    wallets.push(imported);
    assert.equal(imported.ratchet_pending(), true);
    assert.deepEqual(imported.history(), []);
    const pending = imported.pending_nullifier();
    assert.match(pending, /^[0-9a-f]{64}$/);
    const browser = wallet => {
      const publicationRetries = createPublicationRetries({storage, network});
      return createWalletDriver({
        locked:async fn => fn(), getWallet:() => wallet, publicationRetries, network,
        viewOf: (w) => makeView(w.identity(), w.instance(), 1),
        couriersUsed:() => [], emitWalletEvent:() => {},
      });
    };
    const first = browser(imported);
    for (let i = 0; i < 3; i++) await first.cycle();
    assert.equal(submissions, 1, "the permanent refusal must stop automatic publication");
    const failure = (await first.getHistory()).publicationFailure;
    assert.match(failure, /automatic publication retries are paused/);
    assert.equal(imported.pending_nullifier(), pending);

    const reopened = await GlassWallet.open(network);
    wallets.push(reopened);
    const next = browser(reopened);
    await next.cycle();
    assert.equal(submissions, 1, "a reopened tab must retain the pause");
    assert.equal((await next.getHistory()).publicationFailure, failure);
    assert.deepEqual(reopened.history(), []);
    assert.equal(reopened.pending_nullifier(), pending);
    // Retried for the wallet its history read named.
    const { view } = await next.getHistory();
    await assert.rejects(next.retryPublication(view), error => error.publisherCode === "PersistenceRequired");
    assert.equal(submissions, 2, "manual retry submits exactly once");
    assert.equal(reopened.pending_nullifier(), pending);
    assert.equal((await next.getHistory()).publicationFailure, failure);
  } finally {
    for (const wallet of wallets) wallet.free();
    globalThis.setTimeout = nativeTimeout;
  }
});
