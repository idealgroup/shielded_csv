import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet } from "../dist/node.js";
import { canReadState, startOf, stateOf } from "./inspect.mjs";
import { source, temp } from "./source.mjs";

// A holder that has exited but that its parent has not reaped, a zombie,
// still has its pid and its start: its lock is taken over all the same. (In
// a file of its own, since a process uses one wallet directory.)

const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

// The child of a `sleep` that never waits for it: once it exits it stays a
// zombie, its pid in use, until the `sleep` ends, which the test makes it.
async function zombie(t) {
  const parent = spawn("sh", ["-c", 'sh -c "exit 0" & echo $!; exec sleep 60'], { stdio: ["ignore", "pipe", "inherit"] });
  t.after(() => parent.kill());
  const [line] = await once(parent.stdout, "data");
  const pid = Number(String(line).trim());
  for (let i = 0; ; i++) {
    const state = stateOf(pid) ?? "";
    if (state.startsWith("Z")) return pid;
    assert.ok(i < 100, `the child of sleep is a zombie (state ${state})`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

test("a lock whose holder has exited but is not reaped is taken over", async (t) => {
  if (process.platform === "win32") return t.skip("no zombies on Windows");
  if (!canReadState()) return t.skip("this environment does not let the test read process state (ps or /proc)");
  const dir = path.join(root, "zombie");
  fs.mkdirSync(dir, { recursive: true });
  const pid = await zombie(t);
  // The zombie still has its pid, and its start as the system gives it,
  // where that can be read here.
  process.kill(pid, 0);
  const start = startOf(pid);
  const file = path.join(dir, "lock");
  // With its start, without it as an earlier version's lock, and as just its pid.
  const texts = [JSON.stringify({ pid, token: "an earlier zombie's" }), String(pid)];
  if (start !== undefined) texts.unshift(JSON.stringify({ pid, start, token: "a zombie's" }));
  for (const text of texts) {
    fs.writeFileSync(file, text);
    assert.equal(await ShieldedWallet.exists({ dir, source: served }), false, text);
    assert.equal(fs.existsSync(file), false, text);
  }
});
