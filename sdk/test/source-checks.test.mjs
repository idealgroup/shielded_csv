import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet } from "../dist/node.js";
import { glue, hash, source, temp, wasm } from "./source.mjs";

// Refused before any wallet directory is used.
const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("a remote source is refused unpinned, and over plain http, before anything is fetched", async (t) => {
  const fetched = [];
  t.mock.method(globalThis, "fetch", async (url) => {
    fetched.push(String(url));
    throw new Error("no network in this test");
  });
  const dir = path.join(root, "unused");
  const unpinned = /would run on this server with all of its rights.*options\.moduleHash.*ShieldedWallet\.getModuleHash/;
  await assert.rejects(ShieldedWallet.initialize({ options: { dir } }), unpinned);
  await assert.rejects(ShieldedWallet.exists({ dir, source: "https://wallet.example/sdk/" }), unpinned);
  for (const source of ["http://wallet.example/sdk/", "http://10.0.0.2:3000/sdk/", "http://[::2]/sdk/"]) {
    await assert.rejects(ShieldedWallet.initialize({ options: { dir, source, moduleHash: hash } }), /not loaded over plain http/);
    await assert.rejects(ShieldedWallet.getModuleHash({ source }), /not loaded over plain http/);
  }
  assert.deepEqual(fetched, []);
  assert.equal(fs.existsSync(dir), false);
});

test("the hash of a remote source's build is given without a pin, and over http from this machine", async (t) => {
  const files = { "manifest.json": fs.readFileSync(path.join(served, "manifest.json")), [`${hash.slice(0, 16)}/shielded_csv_wallet.js`]: glue, [`${hash.slice(0, 16)}/shielded_csv_wallet_bg.wasm`]: wasm };
  t.mock.method(globalThis, "fetch", async (url) => {
    const body = files[new URL(url).pathname.replace(/^\/sdk\//, "")];
    return new Response(body, { status: body ? 200 : 404 });
  });
  for (const source of ["https://wallet.example/sdk", "http://localhost:3000/sdk", "http://127.1.2.3/sdk/", "http://[::1]:3000/sdk"]) {
    assert.equal(await ShieldedWallet.getModuleHash({ source }), hash, source);
  }
});

test("nothing is read from outside the source, nor through a redirect", async (t) => {
  const fetched = [];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    fetched.push([String(url), init?.redirect]);
    throw new Error("no network in this test");
  });
  // A local source whose manifest names files elsewhere: refused before any request.
  const dir = path.join(root, "unused");
  for (const glue of ["https://example.invalid/x.js", "../outside/shielded_csv_wallet.js", "file:///etc/passwd"]) {
    const elsewhere = source(path.join(root, `elsewhere-${fetched.length}-${glue.length}`));
    const manifest = JSON.parse(fs.readFileSync(path.join(elsewhere, "manifest.json"), "utf8"));
    fs.writeFileSync(path.join(elsewhere, "manifest.json"), JSON.stringify({ ...manifest, glue }));
    await assert.rejects(ShieldedWallet.initialize({ options: { dir, source: elsewhere } }), /is not under the wallet module's source .*: it was not loaded/);
    await assert.rejects(ShieldedWallet.getModuleHash({ source: elsewhere }), /is not under the wallet module's source/);
  }
  assert.deepEqual(fetched, []);
  // A remote source is fetched with redirects refused.
  await assert.rejects(ShieldedWallet.getModuleHash({ source: "https://wallet.example/sdk/" }), /no network/);
  assert.deepEqual(fetched, [["https://wallet.example/sdk/manifest.json", "error"]]);
});
