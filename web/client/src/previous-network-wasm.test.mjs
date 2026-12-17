import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// A deployment reset under a different DA marker leaves the browser's keyfile
// readable but made on another network. Drive the compiled wasm statics the
// app's recovery uses (client-wallet.js: unlockStored,
// savePreviousNetworkKeyfile, discardPreviousNetworkWallet) against stubbed
// browser storage; every network request fails, so wallets are made offline.
test("a wallet of the network before a reset is told apart, saved, and replaced only by clearing it", async () => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  const saved = new Map();
  const useStorage = () => {
    saved.clear();
    globalThis.localStorage = {
      getItem: (key) => saved.get(key) ?? null,
      setItem: (key, value) => saved.set(key, String(value)),
      removeItem: (key) => saved.delete(key),
    };
  };
  useStorage();
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  globalThis.fetch = async () => {
    throw new TypeError("offline");
  };
  const wallets = [];
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
    const before = {
      publisher: "http://publisher.invalid", chain: "local",
      publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
      uniqueness_window: 200, max_anchor_age: 100, marker: "5c05",
    };
    const after = { ...before, marker: "5c06" };
    // The network identity the app keeps browser metadata under: one value
    // for every spelling of a network, another for another network.
    const validator = "b0".repeat(49); // a service key's 49 bytes
    const rotated = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
    const id = ShieldedCsvWallet.network_id(before);
    assert.match(id, /^[0-9a-f]{64}$/);
    assert.notEqual(ShieldedCsvWallet.network_id(after), id);
    assert.equal(ShieldedCsvWallet.network_id({ ...before, validator }), id, "a rotated L1 validator keeps the network");
    assert.equal(ShieldedCsvWallet.network_id({ ...before, sequencing: "l1" }), id);
    assert.notEqual(ShieldedCsvWallet.network_id({ ...before, publisher_key: rotated }), id);
    // Under validator sequencing the validator is part of the identity and
    // is the publisher: `publisher_key` names no key there and is refused.
    const sequenced = { ...before, publisher_key: undefined, validator, sequencing: "validator" };
    assert.notEqual(ShieldedCsvWallet.network_id(sequenced), id);
    assert.notEqual(ShieldedCsvWallet.network_id({ ...sequenced, validator: "b1".repeat(49) }), ShieldedCsvWallet.network_id(sequenced));
    assert.throws(() => ShieldedCsvWallet.network_id({ ...sequenced, publisher_key: before.publisher_key }));
    assert.throws(() => ShieldedCsvWallet.network_id({ ...before, publisher_key: undefined }));

    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), false, "no wallet stored");
    assert.equal(ShieldedCsvWallet.previous_network_keyfile(after, "not hex"), undefined);

    const made = await ShieldedCsvWallet.create(before);
    wallets.push(made.wallet);
    const request = await made.wallet.new_request();
    assert.match(request, /^rscsv1/);
    assert.ok(ShieldedCsvWallet.parse_request(before, request).address);
    assert.throws(() => ShieldedCsvWallet.parse_request(after, request), /deployment/);
    await made.wallet.mint(5n);
    await made.wallet.create_outgoing_coin(request, 1n);
    assert.equal(made.wallet.balance(), 4n);
    const exported = made.wallet.export_keyfile();
    assert.equal(ShieldedCsvWallet.stored_on_other_network(before), false, "made on this network");
    // The stored keyfile says whose it is without being opened, and only on
    // the network it was made on: what lets a tab hand out an address issued
    // ahead only while the wallet stored is the one that issued it.
    const keyfile = [...saved.values()].find((value) => ShieldedCsvWallet.keyfile_owner(before, value) !== undefined);
    assert.equal(ShieldedCsvWallet.keyfile_owner(before, keyfile), made.wallet.identity());
    assert.equal(ShieldedCsvWallet.keyfile_owner(after, keyfile), undefined, "a wallet of another network has no owner here");
    assert.equal(ShieldedCsvWallet.keyfile_owner(before, "not hex"), undefined);
    assert.equal(ShieldedCsvWallet.keyfile_owner(before, "00ff"), undefined);
    assert.equal(ShieldedCsvWallet.keyfile_owner({ ...before, publisher_key: undefined }, keyfile), undefined, "an incomplete network verifies no wallet");

    // The deployment restarts under a new identity: the keyfile still reads.
    await assert.rejects(ShieldedCsvWallet.open(after), "a wallet of another network must not open");
    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), true);
    assert.equal(ShieldedCsvWallet.stored_on_other_network(before), false);
    // Settings no network runs under do not open the wallet either, and do
    // not make it another network's: corrected, it opens again, so it is
    // not offered for removal.
    const unbounded = { ...before, max_anchor_age: 0 };
    await assert.rejects(ShieldedCsvWallet.open(unbounded), "windows out of bounds must not open a wallet");
    assert.equal(ShieldedCsvWallet.stored_on_other_network(unbounded), false);
    assert.equal(ShieldedCsvWallet.previous_network_keyfile(unbounded, keyfile), undefined);
    assert.equal(ShieldedCsvWallet.keyfile_owner(unbounded, keyfile), undefined);
    assert.equal(ShieldedCsvWallet.stored_mnemonic(), made.mnemonic);

    // The guard for a stored readable wallet stands: nothing replaces it
    // without the explicit clear.
    await assert.rejects(ShieldedCsvWallet.create(after), "create must not overwrite a stored wallet");
    const elsewhere = new Map(saved);
    useStorage();
    const other = await ShieldedCsvWallet.create(after);
    wallets.push(other.wallet);
    await other.wallet.mint(5n);
    const beforeRefusal = other.wallet.export_keyfile();
    await assert.rejects(other.wallet.create_outgoing_coin(request, 1n), /deployment/);
    assert.equal(other.wallet.balance(), 5n);
    assert.deepEqual(other.wallet.export_keyfile(), beforeRefusal);
    const otherBytes = other.wallet.export_keyfile();
    saved.clear();
    for (const [key, value] of elsewhere) saved.set(key, value);
    assert.throws(() => ShieldedCsvWallet.import_keyfile(after, otherBytes, false), /holds a wallet already/);
    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), true, "the refused import changed nothing");

    // Saved without opening: the same bytes the open wallet exported.
    // They come from the text the caller read, not from storage: the entry
    // can change between two reads, and the text is the revision saved.
    const text = saved.get("shielded_csv_wallet_keyfile");
    const stored = ShieldedCsvWallet.previous_network_keyfile(after, text);
    assert.deepEqual([...stored], [...exported]);
    assert.equal(ShieldedCsvWallet.previous_network_keyfile(before, text), undefined, "made on that network");
    saved.set("shielded_csv_wallet_keyfile", "00");
    assert.deepEqual([...ShieldedCsvWallet.previous_network_keyfile(after, text)], [...exported], "storage is not read");
    assert.equal(ShieldedCsvWallet.previous_network_keyfile(after, "00"), undefined, "not a wallet");

    // The saved file restores the wallet where its network runs.
    useStorage();
    ShieldedCsvWallet.import_keyfile(before, stored, false);
    const reopened = await ShieldedCsvWallet.open(before);
    wallets.push(reopened);
    assert.equal(reopened.identity(), made.wallet.identity());
    // And it is refused as a file for the network after the reset.
    useStorage();
    assert.throws(() => ShieldedCsvWallet.import_keyfile(after, stored, false));
    assert.equal(ShieldedCsvWallet.exists(), false);

    // The explicit choice: the old keyfile is cleared, then a new wallet is
    // made and opens on this network.
    for (const [key, value] of elsewhere) saved.set(key, value);
    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), true);
    ShieldedCsvWallet.clear_keyfile();
    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), false);
    const fresh = await ShieldedCsvWallet.create(after);
    wallets.push(fresh.wallet);
    const opened = await ShieldedCsvWallet.open(after);
    wallets.push(opened);
    assert.equal(opened.identity(), fresh.wallet.identity());
    assert.notEqual(opened.identity(), made.wallet.identity());
    assert.equal(ShieldedCsvWallet.stored_on_other_network(after), false);
    assert.equal(ShieldedCsvWallet.stored_on_other_network(before), true);
  } finally {
    for (const wallet of wallets) wallet.free();
    globalThis.setTimeout = nativeTimeout;
  }
});
