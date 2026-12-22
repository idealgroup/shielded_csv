import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const WEB = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");

// The server over a built app that holds the wallet's files for other sites.
async function server(t) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "sdk-files-"));
  fs.mkdirSync(path.join(dir, "dist/sdk/0123abcd"), { recursive: true });
  fs.writeFileSync(path.join(dir, "dist/network.json"), JSON.stringify({ network: "staging" }));
  fs.writeFileSync(path.join(dir, "dist/sdk/manifest.json"), JSON.stringify({ glue: "0123abcd/glass_wallet.js", wasm: "0123abcd/glass_wallet_bg.wasm", network: { network: "staging" } }));
  fs.writeFileSync(path.join(dir, "dist/sdk/0123abcd/glass_wallet.js"), "export default 1;\n");
  fs.writeFileSync(path.join(dir, "dist/sdk/0123abcd/glass_wallet_bg.wasm"), Buffer.from([0, 97, 115, 109]));
  // A MORPS network's proof keys, at their fixed address and under their content name (build.mjs).
  fs.mkdirSync(path.join(dir, "dist/assets"), { recursive: true });
  fs.writeFileSync(path.join(dir, "dist/morps-keys.bin"), Buffer.from([1, 2, 3]));
  fs.writeFileSync(path.join(dir, "dist/assets/morps-keys-0123456789abcdef.bin"), Buffer.from([1, 2, 3]));
  const child = spawn(process.execPath, [path.join(WEB, "server.js")], {
    cwd: dir,
    env: { PATH: process.env.PATH, HOST: "127.0.0.1", PORT: "0" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.on("data", (chunk) => { output += chunk; });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) { const exited = once(child, "exit"); child.kill(); await exited; }
    await rm(dir, { recursive: true, force: true });
  });
  return new Promise((resolve, reject) => {
    const look = () => { const match = output.match(/localhost:(\d+)/); if (match) resolve(`http://127.0.0.1:${match[1]}`); };
    child.stdout.on("data", look);
    child.once("exit", (code) => reject(new Error(`server exited ${code}: ${output}`)));
  });
}

test("sdk/ is served to any origin: the manifest revalidated, the pair it names kept for good, and nothing else", async (t) => {
  const url = await server(t);
  const from = { headers: { Origin: "https://another.example" } };
  const manifest = await fetch(`${url}/sdk/manifest.json`, from);
  assert.equal(manifest.status, 200);
  assert.equal(manifest.headers.get("access-control-allow-origin"), "*");
  assert.equal(manifest.headers.get("cache-control"), "no-cache");
  const named = await manifest.json();
  for (const [file, type] of [[named.glue, "application/javascript"], [named.wasm, "application/wasm"]]) {
    const res = await fetch(new URL(file, `${url}/sdk/`), from);
    assert.equal(res.status, 200, file);
    assert.equal(res.headers.get("access-control-allow-origin"), "*", file);
    assert.equal(res.headers.get("cache-control"), "public, max-age=31536000, immutable", file);
    assert.equal(res.headers.get("content-type"), type, file);
    await res.arrayBuffer();
  }
  // A build that is gone reads as gone from another origin, not as a failed request.
  const gone = await fetch(`${url}/sdk/0000000000000000/glass_wallet.js`, from);
  assert.equal(gone.status, 404);
  assert.equal(gone.headers.get("access-control-allow-origin"), "*");
  await gone.arrayBuffer();
  const absent = await fetch(`${url}/absent.js`, from);
  assert.equal(absent.status, 404);
  assert.equal(absent.headers.get("access-control-allow-origin"), null);
  await absent.arrayBuffer();
  // The app's own copy of the network description stays same-origin.
  const own = await fetch(`${url}/network.json`, from);
  assert.equal(own.status, 200);
  assert.equal(own.headers.get("access-control-allow-origin"), null);
  assert.equal(own.headers.get("cache-control"), "no-cache");
  await own.arrayBuffer();
});

test("the proof keys under their content name in assets/ are kept for good; at /morps-keys.bin they are revalidated", async (t) => {
  const url = await server(t);
  for (const [file, cache] of [["/assets/morps-keys-0123456789abcdef.bin", "public, max-age=31536000, immutable"], ["/morps-keys.bin", "no-cache"]]) {
    const res = await fetch(`${url}${file}`);
    assert.equal(res.status, 200, file);
    assert.equal(res.headers.get("cache-control"), cache, file);
    assert.equal(res.headers.get("content-type"), "application/octet-stream", file);
    assert.deepEqual([...new Uint8Array(await res.arrayBuffer())], [1, 2, 3], file);
  }
});
