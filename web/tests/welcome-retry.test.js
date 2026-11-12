import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import http from "node:http";
import { once } from "node:events";
import test from "node:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

async function app(t, welcomeUrl) {
  const reserve = http.createServer();
  reserve.listen(0, "127.0.0.1");
  await once(reserve, "listening");
  const port = reserve.address().port;
  await new Promise(resolve => reserve.close(resolve));
  const cwd = await mkdtemp(path.join(tmpdir(), "glass-welcome-test-"));
  const child = spawn(process.execPath, [fileURLToPath(new URL("../server.js", import.meta.url))], {
    cwd,
    env: { HOST: "127.0.0.1", PORT: String(port), FAUCET_WELCOME_URL: welcomeUrl ?? "" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill();
      await exited;
    }
    await rm(cwd, { recursive: true, force: true });
  });
  await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("server startup timed out")), 5000);
    child.stdout.on("data", data => {
      if (data.toString().includes("Listening")) { clearTimeout(timeout); resolve(); }
    });
    child.on("error", reject);
  });
  const url = `http://127.0.0.1:${port}`;
  return async (path, body) => (await fetch(url + path, body === undefined ? {} : {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  })).json();
}

test("unconfigured welcomes disable retries without spending creates", async t => {
  const call = await app(t);
  assert.deepEqual(await call("/welcome-retry"), { enabled: false });
  assert.deepEqual(await call("/welcome-retry", { request: "saved" }), { welcome: false });
  for (let i = 0; i < 3; i++) assert.equal((await call("/create", {})).challenge, undefined);
  assert.ok((await call("/create", {})).challenge);
});

test("retry challenges leave all three free creates available", async t => {
  const call = await app(t, "http://127.0.0.1:1/welcome");
  assert.deepEqual(await call("/welcome-retry"), { enabled: true });
  for (let i = 0; i < 5; i++) assert.ok((await call("/welcome-retry", { request: "saved" })).challenge);
  for (let i = 0; i < 3; i++) assert.equal((await call("/create", {})).challenge, undefined);
  assert.ok((await call("/create", {})).challenge);
});
