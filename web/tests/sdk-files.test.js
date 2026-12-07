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
  fs.mkdirSync(path.join(dir, "dist/sdk"), { recursive: true });
  fs.writeFileSync(path.join(dir, "dist/network.json"), JSON.stringify({ network: "staging" }));
  fs.writeFileSync(path.join(dir, "dist/sdk/network.json"), JSON.stringify({ network: "staging" }));
  fs.writeFileSync(path.join(dir, "dist/sdk/glass_wallet.js"), "export default 1;\n");
  fs.writeFileSync(path.join(dir, "dist/sdk/glass_wallet_bg.wasm"), Buffer.from([0, 97, 115, 109]));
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

test("the wallet's files under sdk/ are served to any origin, revalidated, and nothing else is", async (t) => {
  const url = await server(t);
  const from = { headers: { Origin: "https://another.example" } };
  for (const [file, type] of [["glass_wallet.js", "application/javascript"], ["glass_wallet_bg.wasm", "application/wasm"], ["network.json", "application/json"]]) {
    const res = await fetch(`${url}/sdk/${file}`, from);
    assert.equal(res.status, 200, file);
    assert.equal(res.headers.get("access-control-allow-origin"), "*", file);
    assert.equal(res.headers.get("cache-control"), "no-cache", file);
    assert.equal(res.headers.get("content-type"), type, file);
    await res.arrayBuffer();
  }
  // The app's own copy of the same document stays same-origin.
  const own = await fetch(`${url}/network.json`, from);
  assert.equal(own.status, 200);
  assert.equal(own.headers.get("access-control-allow-origin"), null);
  await own.arrayBuffer();
});
