import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet } from "../dist/node.js";
import { child, glue, hash, network, source, temp, wasm } from "./source.mjs";

const root = temp();
const served = source(path.join(root, "source"));
const dir = path.join(root, "wallets");
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("a pinned wallet module is run only as the build its hash names", async () => {
  assert.equal(await ShieldedWallet.getModuleHash({ source: served }), hash);

  // Refused before anything of the module is kept or run, and no wallet is made.
  const refused = async (options, message) => {
    await assert.rejects(ShieldedWallet.initialize({ options: { dir, sync: false, ...options } }), message);
    assert.equal(fs.existsSync(dir) && fs.readdirSync(dir).some((name) => name.startsWith("storage.")), false);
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

test("a checked build is kept in the directory, and a later start runs it from there, checked again", async () => {
  // Starts in processes of their own, as a server's restarts: this one holds another directory.
  const restarts = path.join(root, "restarts");
  const pinned = { dir: restarts, source: served, moduleHash: hash, network, sync: false };
  const first = await child("open", { options: pinned });
  assert.equal(first.ok, true, first.message);
  // Kept as nothing but its two files, the owner's alone.
  const cache = path.join(restarts, "module");
  assert.deepEqual(fs.readdirSync(cache).sort(), [`${hash}.js`, `${hash}.wasm`]);
  assert.equal(fs.statSync(cache).mode & 0o777, 0o700);
  for (const name of fs.readdirSync(cache)) assert.equal(fs.statSync(path.join(cache, name)).mode & 0o777, 0o600);

  // With the source gone: with the network given nothing is read of it,
  // without it the manifest is.
  const gone = { ...pinned, source: path.join(root, "gone") };
  const restart = await child("open", { options: gone });
  assert.equal(restart.ok, true, restart.message);
  assert.equal(restart.identity, first.identity);
  const withoutNetwork = await child("open", { options: { ...gone, network: undefined } });
  assert.match(withoutNetwork.message, /ENOENT.*gone\/manifest\.json/);

  // A kept file that is not the build's is not run (it would set the exit
  // code), but fetched again from the source while that has it.
  fs.appendFileSync(path.join(cache, `${hash}.js`), "\nprocess.exitCode = 42;\n");
  const tampered = await child("open", { options: gone });
  assert.match(tampered.message, /ENOENT.*gone\/[0-9a-f]{16}\/shielded_csv_wallet/);
  const fetched = await child("open", { options: pinned });
  assert.equal(fetched.ok, true, fetched.message);
  assert.equal(fs.readFileSync(path.join(cache, `${hash}.js`)).equals(glue), true);
});
