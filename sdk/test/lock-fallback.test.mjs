import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet, WalletInUseError } from "../dist/node.js";
import { source, temp } from "./source.mjs";

// Where the SDK cannot read another process's state (no `ps` it may run, no
// /proc it may read), a lock whose pid is alive is that process's, whatever
// start it records: a live holder's lock is never taken over. (In a file of
// its own, since a process uses one wallet directory.)

const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("a lock of a live pid is kept when its holder's process cannot be inspected", async (t) => {
  if (process.platform === "win32") return t.skip("no ps or /proc on Windows");
  // The SDK is prepared first: what follows hides the process tools only.
  const dir = path.join(root, "fallback");
  fs.mkdirSync(dir, { recursive: true });
  assert.equal(await ShieldedWallet.exists({ dir, source: served }), false);
  const holder = spawn("sleep", ["60"], { stdio: "ignore" });
  t.after(() => holder.kill());
  // No `ps` on the PATH, and /proc unreadable.
  const empty = path.join(root, "no-tools");
  fs.mkdirSync(empty, { recursive: true });
  const pathBefore = process.env.PATH;
  process.env.PATH = empty;
  t.after(() => {
    process.env.PATH = pathBefore;
  });
  const read = fs.readFileSync;
  t.mock.method(fs, "readFileSync", (file, ...rest) => {
    if (String(file).startsWith("/proc/")) throw Object.assign(new Error("hidden"), { code: "EACCES" });
    return read(file, ...rest);
  });
  const file = path.join(dir, "lock");
  // A start that would not match, one of the other kind, none, and just the pid.
  for (const text of [
    JSON.stringify({ pid: holder.pid, start: "ps:Thu Jan  1 00:00:00 1970", token: "a" }),
    JSON.stringify({ pid: holder.pid, start: "linux:boot:1", token: "b" }),
    JSON.stringify({ pid: holder.pid, token: "c" }),
    String(holder.pid),
  ]) {
    fs.writeFileSync(file, text);
    await assert.rejects(ShieldedWallet.exists({ dir, source: served }), WalletInUseError, text);
    assert.equal(fs.readFileSync(file, "utf8"), text);
  }
  fs.rmSync(file);
});
