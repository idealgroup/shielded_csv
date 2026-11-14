import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

// The private sign-in's prover runs on threads, in a hidden frame of the
// wallet: both need cross-origin isolation, and only the wallet itself may
// frame the prover.
test("the app is served cross-origin isolated, and /private/ may be framed by it alone", async (t) => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "private-page-test-"));
  await mkdir(path.join(dir, "dist/private/assets"), { recursive: true });
  await mkdir(path.join(dir, "dist/assets"), { recursive: true });
  await writeFile(path.join(dir, "dist/index.html"), "wallet");
  await writeFile(path.join(dir, "dist/assets/main.js"), "app");
  await writeFile(path.join(dir, "dist/private/index.html"), "prover");
  await writeFile(path.join(dir, "dist/private/assets/worker.js"), "worker");
  const child = spawn(process.execPath, [new URL("../server.js", import.meta.url).pathname], {
    cwd: dir, env: { ...process.env, HOST: "127.0.0.1", PORT: "0" }, stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) { const exited = once(child, "exit"); child.kill(); await exited; }
    await rm(dir, { recursive: true, force: true });
  });
  const url = await new Promise((resolve, reject) => {
    let output = "";
    child.stdout.on("data", (chunk) => { output += chunk; const match = output.match(/localhost:(\d+)/); if (match) resolve(`http://127.0.0.1:${match[1]}`); });
    child.once("exit", (code) => reject(new Error(`server exited ${code}`)));
    child.stderr.on("data", () => {});
  });
  const isolation = (res) => [res.headers.get("cross-origin-opener-policy"), res.headers.get("cross-origin-embedder-policy")];
  for (const page of ["/private/", "/private/index.html", "/private/assets/worker.js", "/", "/assets/main.js"]) {
    const res = await fetch(url + page);
    assert.equal(res.status, 200, page);
    assert.deepEqual(isolation(res), ["same-origin", "require-corp"], page);
    assert.equal(res.headers.get("referrer-policy"), "no-referrer");
    const framed = page.startsWith("/private/");
    assert.equal(res.headers.get("content-security-policy"), framed ? "frame-ancestors 'self'" : "frame-ancestors 'none'", page);
    assert.equal(res.headers.get("x-frame-options"), framed ? "SAMEORIGIN" : "DENY", page);
  }
  assert.equal(await (await fetch(`${url}/private/`)).text(), "prover");
  assert.match((await fetch(`${url}/private/assets/worker.js`)).headers.get("cache-control"), /immutable/);
  // Nothing outside dist/private is reached through it.
  assert.equal((await fetch(`${url}/private/..%2Findex.html`)).headers.get("x-frame-options"), "DENY");
});
