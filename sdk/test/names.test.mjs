import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet, WalletInUseError } from "../dist/node.js";
import { source, temp } from "./source.mjs";

// A process holds one wallet directory, so the tests of this file share it.
const root = temp();
const options = { dir: path.join(root, "wallets"), source: source(path.join(root, "source")), sync: false };
const open = async (name) => (await ShieldedWallet.initialize({ options: { ...options, name } })).wallet;
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("several wallets of one directory are open at once, each under its name", async () => {
  const wallets = [await open("alice"), await open("bob"), await open(undefined)];
  let alice;
  try {
    const identities = await Promise.all(wallets.map((wallet) => wallet.getIdentity()));
    assert.equal(new Set(identities).size, 3);
    alice = identities[0];
    await assert.rejects(open("alice"), WalletInUseError);
    await assert.rejects(open("a b"), /a wallet's name is 1 to 64/);
    assert.equal(await ShieldedWallet.exists({ ...options, name: "bob" }), true);
    assert.equal(await ShieldedWallet.exists({ ...options, name: "carol" }), false);
    await assert.rejects(ShieldedWallet.exists({ ...options, dir: path.join(root, "other") }), /one wallet directory per process/);
  } finally {
    for (const wallet of wallets) await wallet.cleanup();
  }
  // Let go of, a name opens again, and is the wallet it was.
  const again = await open("alice");
  try {
    assert.equal(await again.getIdentity(), alice);
  } finally {
    await again.cleanup();
  }
});

test("a wallet the directory keeps is not stored under a second name", async () => {
  const alice = await open("alice");
  const file = await alice.exportKeyfile();
  const identity = await alice.getIdentity();
  try {
    await assert.rejects(ShieldedWallet.importKeyfile(file, { ...options, name: "copy" }), /already kept here/);
    assert.equal(await ShieldedWallet.exists({ ...options, name: "copy" }), false);
    // Not while it is open either, under its own name.
    await assert.rejects(ShieldedWallet.remove({ ...options, name: "alice" }), WalletInUseError);
  } finally {
    await alice.cleanup();
  }
  // Removed under one name, it may be kept under another.
  await ShieldedWallet.remove({ ...options, name: "alice" });
  await ShieldedWallet.importKeyfile(file, { ...options, name: "moved" });
  const moved = await open("moved");
  try {
    assert.equal(await moved.getIdentity(), identity);
  } finally {
    await moved.cleanup();
  }
});
