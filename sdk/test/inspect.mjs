// What a test can read of a process, read as the SDK reads it (node.js,
// `inspect`): a sandbox may refuse `ps` (EPERM), hide /proc, or hide only
// part of it, such as the boot id. The SDK reads a process's state and its
// start apart, and does without either where it cannot read it (it records
// no start, and keeps a lock whose holder it cannot inspect:
// lock-fallback.test.mjs); a test of what it reads checks what can be read
// here first.
import { execFileSync } from "node:child_process";
import fs from "node:fs";

const env = { ...process.env, LC_ALL: "C", TZ: "UTC" };
const ps = (field, pid) => execFileSync("ps", ["-o", `${field}=`, "-p", String(pid)], { encoding: "utf8", env, stdio: ["ignore", "pipe", "ignore"] }).trim();
// The fields of /proc/<pid>/stat from the third, the state, on.
const stat = (pid) => fs.readFileSync(`/proc/${pid}/stat`, "utf8").split(") ").at(-1).split(" ");
const attempt = (read) => {
  try {
    return read() || undefined;
  } catch {
    return undefined;
  }
};

/** A process's state (`Z` first for a zombie), where the SDK looks first: /proc on Linux, else `ps`; `undefined` if it cannot be read. */
export function stateOf(pid) {
  if (process.platform === "win32") return undefined;
  return attempt(() => (process.platform === "linux" ? stat(pid)[0] : ps("stat", pid)));
}

/** A process's start as the SDK records it (on Linux from /proc with the boot id, else from `ps`); `undefined` if it cannot be read. */
export function startOf(pid) {
  if (process.platform === "win32") return undefined;
  if (process.platform === "linux") {
    const linux = attempt(() => {
      const ticks = stat(pid)[22 - 3];
      const boot = fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
      return /^[0-9]+$/.test(ticks) && boot ? `linux:${boot}:${ticks}` : undefined;
    });
    if (linux) return linux;
  }
  const started = attempt(() => ps("lstart", pid));
  return started && `ps:${started}`;
}

/** Whether a process's state can be read here, as the SDK reads it to tell a zombie. */
export const canReadState = () => stateOf(process.pid) !== undefined;

/** Whether a process's start can be read here, as the SDK reads it to record and check a lock's holder. */
export const canReadStart = () => startOf(process.pid) !== undefined;
