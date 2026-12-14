import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet, WalletInUseError } from "../dist/node.js";
import { child, source, temp } from "./source.mjs";

// A process holds one wallet directory: refused directories leave it free,
// and the last test takes it.
const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("options the browser entry takes and Node does not are refused", async () => {
  const dir = path.join(root, "unused");
  await assert.rejects(ShieldedWallet.initialize({ options: { dir, source: served, storage: {} } }), {
    name: "TypeError",
    message: "options.storage is not taken in Node: options.dir takes its place",
  });
  await assert.rejects(ShieldedWallet.exists({ dir, source: served, module: {} }), { name: "TypeError", message: /^options\.module is not taken in Node: options\.dir takes its place/ });
  assert.equal(fs.existsSync(dir), false);
});

test("a wallet directory others may write in, or of another user, is refused", async () => {
  const open = (dir) => ShieldedWallet.initialize({ options: { dir, source: served, sync: false } });
  const shared = path.join(root, "shared");
  fs.mkdirSync(shared);
  fs.chmodSync(shared, 0o770);
  await assert.rejects(open(shared), new RegExp(`the wallet directory ${shared} is writable by others than its owner: make it private \\(chmod 700\\)`));
  assert.deepEqual(fs.readdirSync(shared), []);
  if (process.getuid() !== 0) await assert.rejects(open("/"), /the wallet directory \/ belongs to another user \(uid 0\)/);
});

test("a storage.json that is not one is refused, and left as it is", async () => {
  const dir = path.join(root, "damaged");
  fs.mkdirSync(dir, { mode: 0o700 });
  fs.writeFileSync(path.join(dir, "storage.json"), '{"generation":4,"data":{"glass_');
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), new RegExp(`${path.join(dir, "storage.json")} is not a wallet storage file`));
  assert.equal(fs.readFileSync(path.join(dir, "storage.json"), "utf8"), '{"generation":4,"data":{"glass_');
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
});

test("the directory is another process's to use once this one let go of its wallets", async () => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false };
  // Copies of the module an earlier version imported from the directory: removed, never run.
  fs.mkdirSync(path.join(dir, "module"), { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(dir, "module", "glass_wallet-0123456789abcdef.mjs"), "globalThis.walletSdkTestPlanted = true;\n");

  const { wallet: alice } = await ShieldedWallet.initialize({ options: { ...options, name: "alice" } });
  const identity = await alice.getIdentity();
  assert.equal(globalThis.walletSdkTestPlanted, undefined);
  // Nothing of an unpinned module is kept, so nothing is imported from there.
  assert.deepEqual(fs.readdirSync(path.join(dir, "module")), []);
  assert.equal(fs.readFileSync(path.join(dir, "lock"), "utf8"), String(process.pid));

  const refused = await child("open", { options: { ...options, name: "bob" } });
  assert.deepEqual(refused, { ok: false, name: "WalletInUseError", message: `the wallet in ${dir} is open in another process (pid ${process.pid})` });
  await alice.cleanup();
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
  // Twice is once.
  await alice.cleanup();

  // The other process makes a wallet: this one reads the file again when it takes the directory back.
  const bob = await child("open", { options: { ...options, name: "bob" } });
  assert.equal(bob.ok, true, bob.message);
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
  assert.equal(await ShieldedWallet.exists({ ...options, name: "bob" }), true);
  await ShieldedWallet.remove({ ...options, name: "bob" });
  assert.equal(await ShieldedWallet.exists({ ...options, name: "bob" }), false);

  // Held while any wallet is open, let go with the last.
  const { wallet: again } = await ShieldedWallet.initialize({ options: { ...options, name: "alice" } });
  const { wallet: carol } = await ShieldedWallet.initialize({ options: { ...options, name: "carol" } });
  assert.equal(await again.getIdentity(), identity);
  await again.cleanup();
  const stillHeld = await child("open", { options: { ...options, name: "dave" } });
  assert.equal(stillHeld.name, "WalletInUseError");
  await assert.rejects(ShieldedWallet.initialize({ options: { ...options, name: "carol" } }), WalletInUseError);
  await carol.cleanup();
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
});
