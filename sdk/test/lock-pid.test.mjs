import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet, WalletInUseError } from "../dist/node.js";
import { canReadStart } from "./inspect.mjs";
import { source, temp } from "./source.mjs";

// A lock names its holder by pid and by when that process started. A pid is
// reused (a container restarted with the lock left behind): a lock whose pid
// is now an unrelated live process's is taken over, and a live holder's is
// never.

const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

// Another process holding the wallet directory `dir` until its stdin closes.
async function holder(t, dir) {
  const script = `
    import { ShieldedWallet } from ${JSON.stringify(new URL("../dist/node.js", import.meta.url).href)};
    const { wallet } = await ShieldedWallet.initialize({ options: ${JSON.stringify({ dir, source: served, sync: false })} });
    console.log("opened");
    process.stdin.resume();
    process.stdin.on("end", async () => { await wallet.cleanup(); process.exit(0); });
  `;
  const child = spawn(process.execPath, ["--input-type=module", "-e", script], { stdio: ["pipe", "pipe", "inherit"] });
  t.after(() => {
    child.stdin.end();
    if (child.exitCode === null) child.kill();
  });
  const [line] = await once(child.stdout, "data");
  assert.equal(String(line).trim(), "opened");
  return child;
}

test("a lock is refused while a live process that started when it says holds it", async (t) => {
  const dir = path.join(root, "held");
  const child = await holder(t, dir);
  const file = path.join(dir, "lock");
  const held = JSON.parse(fs.readFileSync(file, "utf8"));
  assert.equal(held.pid, child.pid);
  // Recorded wherever the holder could read its own start; the pid alone is refused all the same.
  if (canReadStart()) assert.equal(typeof held.start, "string", "the holder's start is recorded");
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), { name: "WalletInUseError", message: new RegExp(`another process \\(pid ${child.pid}\\)`) });
  // A lock without the start, as an earlier version's, is refused while its pid is alive.
  const { start, ...withoutStart } = held;
  fs.writeFileSync(file, JSON.stringify(withoutStart));
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), WalletInUseError);
  fs.writeFileSync(file, String(child.pid));
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), WalletInUseError);
});

test("a lock whose pid is now another live process's is taken over", async (t) => {
  if (!canReadStart()) return t.skip("no process start time can be read here (Windows, or ps and /proc or its boot id refused)");
  const dir = path.join(root, "reused");
  const child = await holder(t, dir);
  const file = path.join(dir, "lock");
  const held = JSON.parse(fs.readFileSync(file, "utf8"));
  // As a lock left by a process that is gone, whose pid the live child has
  // now: the same pid, another start.
  const kind = held.start.split(":")[0];
  for (const start of [`${kind}:a process gone since`, held.start.replace(/.$/, (c) => (c === "0" ? "1" : "0"))]) {
    fs.writeFileSync(file, JSON.stringify({ ...held, start, token: `left by a process gone ${start}` }));
    assert.equal(await ShieldedWallet.exists({ dir, source: served }), true);
    assert.equal(fs.existsSync(file), false);
  }
  assert.equal(child.exitCode, null, "the unrelated process is left running");
});
