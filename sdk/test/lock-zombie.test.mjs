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

// Waits for a process to reach a state, as its first letter.
async function reaches(pid, letter, what) {
  for (let i = 0; ; i++) {
    const state = stateOf(pid) ?? "";
    if (state.startsWith(letter)) return;
    assert.ok(i < 100, `${what} (state ${state})`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

// The child of a stopped shell: a stopped process runs nothing, so the child,
// killed only once the shell is seen stopped, stays a zombie, its pid in use,
// until the shell ends, which the test makes it. (A running shell reaps a
// child that ends before the shell's last builtin does, and the pid is then
// gone. The shell is stopped in a `read` of a pipe held open, not in a
// `wait`: a wait already in the kernel takes the child all the same.)
async function zombie(t) {
  const parent = spawn("sh", ["-c", "sleep 60 & echo $!; read held"], { stdio: ["pipe", "pipe", "inherit"] });
  let pid;
  // The child first, if it is known: its pid is its own, running or a
  // zombie, for as long as the shell has not ended.
  t.after(() => {
    try {
      if (pid) process.kill(pid, "SIGKILL");
    } catch {
      // Already gone.
    }
    parent.kill("SIGKILL");
  });
  const [line] = await once(parent.stdout, "data");
  pid = Number(String(line).trim());
  parent.kill("SIGSTOP");
  await reaches(parent.pid, "T", "the shell is stopped");
  process.kill(pid, "SIGKILL");
  await reaches(pid, "Z", "the child of the stopped shell is a zombie");
  return pid;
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
