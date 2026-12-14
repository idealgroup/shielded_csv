import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet } from "../dist/node.js";
import { glue, hash, source, temp, wasm } from "./source.mjs";

const root = temp();
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("a pinned wallet module is run only as the build its hash names", async () => {
  const served = source(path.join(root, "source"));
  assert.equal(await ShieldedWallet.getModuleHash({ source: served }), hash);

  const dir = path.join(root, "wallets");
  // Refused before anything of the module is kept or run, and no wallet is made.
  const refused = async (options, message) => {
    await assert.rejects(ShieldedWallet.initialize({ options: { dir, sync: false, ...options } }), message);
    assert.equal(fs.existsSync(path.join(dir, "storage.json")), false);
    assert.equal(fs.existsSync(path.join(dir, "module")), false);
  };
  // This build's directory, another build's hash.
  const other = hash.slice(0, 63) + (hash.endsWith("0") ? "1" : "0");
  await refused({ source: served, moduleHash: other }, /is not the build options\.moduleHash names/);
  // A copy whose glue was added to.
  const added = Buffer.concat([glue, Buffer.from("\nglobalThis.walletSdkTestRan = true;\n")]);
  await refused({ source: source(path.join(root, "changed"), { glue: added, wasm }), moduleHash: hash }, /is not the build options\.moduleHash names/);
  assert.equal(globalThis.walletSdkTestRan, undefined);
  // A build the source does not have, and a text that is no hash.
  await refused({ source: served, moduleHash: "ab".repeat(32) }, /ENOENT/);
  await refused({ source: served, moduleHash: "latest" }, /64 hex digits/);

  const { wallet, mnemonic } = await ShieldedWallet.initialize({ options: { dir, source: served, moduleHash: hash, sync: false } });
  assert.equal(typeof mnemonic, "string");
  await wallet.cleanup();
  // The directory is then loaded with that build for the life of the process.
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), /already loaded with another source, moduleHash/);
});
