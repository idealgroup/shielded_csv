import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet } from "../dist/node.js";
import { source, temp } from "./source.mjs";

// A source served over http from this machine, as a test network serves it.
const root = temp();
const served = source(path.join(root, "source"));
const server = http.createServer((request, response) => {
  const name = new URL(request.url, "http://localhost").pathname.replace(/^\/wallet\/sdk\//, "");
  const file = path.join(served, name);
  if (!file.startsWith(served + path.sep) || !fs.existsSync(file)) return response.writeHead(404).end();
  response.end(fs.readFileSync(file));
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const base = `http://127.0.0.1:${server.address().port}/wallet/sdk`;
test.after(() => {
  server.close();
  fs.rmSync(root, { recursive: true, force: true });
});

test("a source on this machine needs no pin, and is one source with or without its last slash", async () => {
  const dir = path.join(root, "wallets");
  const { wallet } = await ShieldedWallet.initialize({ options: { dir, source: base, sync: false } });
  try {
    // Derived as in the browser entry: the site above the source's directory.
    assert.equal(wallet.getPayLink("tscsv1x"), `${base.slice(0, -"sdk".length)}#pay=tscsv1x`);
    assert.equal(await ShieldedWallet.exists({ dir, source: `${base}/` }), true);
  } finally {
    await wallet.cleanup();
  }
});
