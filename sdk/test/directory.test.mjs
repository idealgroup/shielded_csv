import assert from "node:assert/strict";
import crypto from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { Worker } from "node:worker_threads";
import { ShieldedWallet, WalletInUseError } from "../dist/node.js";
import { child, source, temp } from "./source.mjs";

// A process holds one wallet directory: refused directories leave it free,
// and the last test takes it.
const root = temp();
const served = source(path.join(root, "source"));
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("options the browser entry takes and Node does not are refused", async () => {
  const dir = path.join(root, "unused");
  await assert.rejects(ShieldedWallet.initialize({ options: { dir, source: served, storage: {} } }), {
    name: "TypeError",
    message: "options.storage is not taken in Node: options.dir takes its place",
  });
  await assert.rejects(ShieldedWallet.exists({ dir, source: served, module: {} }), { name: "TypeError", message: /^options\.module is not taken in Node: options\.dir takes its place/ });
  assert.equal(fs.existsSync(dir), false);
});

test("a wallet directory others may write in, or of another user, is refused", async () => {
  const open = (dir) => ShieldedWallet.initialize({ options: { dir, source: served, sync: false } });
  const shared = path.join(root, "shared");
  fs.mkdirSync(shared);
  fs.chmodSync(shared, 0o770);
  await assert.rejects(open(shared), new RegExp(`the wallet directory ${shared} is writable by others than its owner: make it private \\(chmod 700\\)`));
  assert.deepEqual(fs.readdirSync(shared), []);
  if (process.getuid() !== 0) await assert.rejects(open("/"), /the wallet directory \/ belongs to another user \(uid 0\)/);
});

test("a storage file that is not one is refused, and left as it is", async () => {
  const dir = path.join(root, "damaged");
  fs.mkdirSync(dir, { mode: 0o700 });
  const file = path.join(dir, "storage.4.json");
  fs.writeFileSync(file, '{"generation":4,"data":{"shielded_csv_');
  await assert.rejects(ShieldedWallet.exists({ dir, source: served }), new RegExp(`${file} is not a wallet storage file`));
  assert.equal(fs.readFileSync(file, "utf8"), '{"generation":4,"data":{"shielded_csv_');
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
});

// Run `action` of child.mjs in a worker thread of this process; resolves with what it prints.
function inWorker(action, args) {
  const worker = new Worker(new URL("child.mjs", import.meta.url), { argv: [action, JSON.stringify(args)], stdout: true });
  let out = "";
  worker.stdout.on("data", (chunk) => (out += chunk));
  return new Promise((resolve, reject) => {
    worker.on("error", reject);
    worker.on("exit", () => resolve(JSON.parse(out.trim().split("\n").at(-1))));
  });
}

test("the directory is another process's to use once this one let go of its wallets", async () => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false };
  // Copies of the module an earlier version imported from the directory: removed, never run.
  fs.mkdirSync(path.join(dir, "module"), { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(dir, "module", "shielded_csv_wallet-0123456789abcdef.mjs"), "globalThis.walletSdkTestPlanted = true;\n");

  const { wallet: alice } = await ShieldedWallet.initialize({ options: { ...options, name: "alice" } });
  const identity = await alice.getIdentity();
  assert.equal(globalThis.walletSdkTestPlanted, undefined);
  // Nothing of an unpinned module is kept, so nothing is imported from there.
  assert.deepEqual(fs.readdirSync(path.join(dir, "module")), []);
  const lock = fs.readFileSync(path.join(dir, "lock"), "utf8");
  assert.equal(JSON.parse(lock).pid, process.pid);

  const refused = await child("open", { options: { ...options, name: "bob" } });
  assert.deepEqual(refused, { ok: false, name: "WalletInUseError", message: `the wallet in ${dir} is open in another process (pid ${process.pid})` });
  // A worker thread has this process's pid, and is refused all the same; the lock stays this thread's.
  const worker = await inWorker("open", { options: { ...options, name: "bob" } });
  assert.deepEqual(worker, { ok: false, name: "WalletInUseError", message: `the wallet in ${dir} is open in another thread of this process` });
  assert.equal(fs.readFileSync(path.join(dir, "lock"), "utf8"), lock);
  await alice.cleanup();
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
  // Twice is once.
  await alice.cleanup();

  // The other process makes a wallet: this one reads the file again when it takes the directory back.
  const bob = await child("open", { options: { ...options, name: "bob" } });
  assert.equal(bob.ok, true, bob.message);
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
  assert.equal(await ShieldedWallet.exists({ ...options, name: "bob" }), true);
  await ShieldedWallet.remove({ ...options, name: "bob" });
  assert.equal(await ShieldedWallet.exists({ ...options, name: "bob" }), false);

  // Held while any wallet is open, let go with the last.
  const { wallet: again } = await ShieldedWallet.initialize({ options: { ...options, name: "alice" } });
  const { wallet: carol } = await ShieldedWallet.initialize({ options: { ...options, name: "carol" } });
  assert.equal(await again.getIdentity(), identity);
  await again.cleanup();
  const stillHeld = await child("open", { options: { ...options, name: "dave" } });
  assert.equal(stillHeld.name, "WalletInUseError");
  await assert.rejects(ShieldedWallet.initialize({ options: { ...options, name: "carol" } }), WalletInUseError);
  await carol.cleanup();
  assert.equal(fs.existsSync(path.join(dir, "lock")), false);
});

test("a lock left by an earlier process that had this one's pid is taken over", async () => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false };
  const file = path.join(dir, "lock");
  // As in a container restarted as pid 1: the pid is this process's, the
  // descriptor the earlier one's, closed here or open on another file; and
  // a lock that is not one of this version's.
  const other = fs.openSync(path.join(root, "other-file"), "w");
  try {
    for (const left of [
      JSON.stringify({ pid: process.pid, fd: 0x7ffffffe, token: "earlier" }),
      JSON.stringify({ pid: process.pid, fd: other, token: "earlier" }),
      String(process.pid),
    ]) {
      fs.writeFileSync(file, left, { mode: 0o600 });
      assert.equal(await ShieldedWallet.exists({ ...options, name: "alice" }), true);
      assert.equal(fs.existsSync(file), false);
    }
  } finally {
    fs.closeSync(other);
  }
  // A descriptor of this process open on the lock file is another thread's lock: refused, and left.
  fs.writeFileSync(file, "", { mode: 0o600 });
  const held = fs.openSync(file, "r");
  try {
    const live = JSON.stringify({ pid: process.pid, fd: held, token: "another thread" });
    fs.writeFileSync(file, live);
    await assert.rejects(ShieldedWallet.exists({ ...options, name: "alice" }), { name: "WalletInUseError", message: /open in another thread of this process/ });
    assert.equal(fs.readFileSync(file, "utf8"), live);
  } finally {
    fs.closeSync(held);
  }
  fs.rmSync(file);
});

test("a takeover of a lock whose holder is gone never displaces a live holder", async (t) => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false };
  const file = path.join(dir, "lock");
  // Live holders, of a process that is running and is not this one.
  const live = (token) => JSON.stringify({ pid: process.ppid, fd: 3, token });
  const [b, c] = [live("b"), live("c")];
  const { readFileSync, renameSync, linkSync, writeFileSync } = fs;
  const put = (text, into) => {
    const tmp = path.join(dir, `planted.${text.length}.${Math.random()}`);
    writeFileSync(tmp, text);
    try {
      into(tmp);
    } finally {
      fs.rmSync(tmp, { force: true });
    }
  };
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, "left by a process that is gone", { mode: 0o600 });
  let tookOver = false;
  let linkedIn = false;
  // As this process reads the dead holder's lock, another takes it over;
  // and whenever the name is free, a third links its own lock in.
  t.mock.method(fs, "readFileSync", (...args) => {
    const text = readFileSync(...args);
    if (args[0] === file && text === "left by a process that is gone" && !tookOver) {
      tookOver = true;
      put(b, (tmp) => renameSync(tmp, file));
    }
    return text;
  });
  t.mock.method(fs, "renameSync", (...args) => {
    renameSync(...args);
    if (!fs.existsSync(file) && !linkedIn) {
      linkedIn = true;
      put(c, (tmp) => linkSync(tmp, file));
    }
  });
  try {
    await assert.rejects(ShieldedWallet.exists(options), { name: "WalletInUseError", message: `the wallet in ${dir} is open in another process (pid ${process.ppid})` });
    assert.equal(tookOver, true);
    // The one that took it over holds it still, and no other got in.
    assert.equal(readFileSync(file, "utf8"), b);
    assert.equal(linkedIn, false);
  } finally {
    t.mock.restoreAll();
    fs.rmSync(file, { force: true });
  }
  assert.deepEqual(fs.readdirSync(dir).filter((name) => name.startsWith("lock")), []);
});

test("a takeover's guard left by a taker that died does not block the next", async () => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false };
  const file = path.join(dir, "lock");
  const guardOf = (text) => {
    const hash = crypto.createHash("sha256").update(JSON.stringify(["lock", text])).digest("hex").slice(0, 32);
    return path.join(dir, `lock.takeover.${hash}`);
  };
  const gone = JSON.stringify({ pid: process.pid, fd: 0x7ffffffe, token: "gone" });
  const died = JSON.stringify({ pid: process.pid, fd: 0x7ffffffd, token: "died taking over", target: "lock" });
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, gone, { mode: 0o600 });
  fs.writeFileSync(guardOf(gone), died, { mode: 0o600 });
  // And one of an earlier takeover, for a text the lock no longer has.
  fs.writeFileSync(guardOf("an earlier lock"), died, { mode: 0o600 });
  assert.equal(await ShieldedWallet.exists({ ...options, name: "alice" }), true);
  assert.deepEqual(fs.readdirSync(dir).filter((name) => name.startsWith("lock")), []);
});

test("the directory remains recoverable after repeated crashes during takeover", async (t) => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false, name: "alice" };
  const file = path.join(dir, "lock");
  const { renameSync, rmSync } = fs;
  t.after(() => {
    for (const name of fs.readdirSync(dir)) {
      if (name === "lock" || name.startsWith("lock.takeover.")) rmSync(path.join(dir, name), { force: true });
    }
  });
  fs.writeFileSync(file, JSON.stringify({ pid: process.pid, fd: 0x7ffffffe, token: "gone" }), { mode: 0o600 });
  const interrupted = new Error("interrupted before replacing the stale lock");
  t.mock.method(fs, "renameSync", (source, destination) => {
    if (destination === file || path.basename(destination).startsWith("lock.takeover.")) throw interrupted;
    renameSync(source, destination);
  });
  t.mock.method(fs, "rmSync", (file, options) => {
    if (!path.basename(file).startsWith("lock.takeover.")) rmSync(file, options);
  });
  try {
    for (let attempts = 1; attempts <= 8; attempts++) {
      await assert.rejects(ShieldedWallet.exists(options), interrupted);
      assert.equal(fs.readdirSync(dir).filter((name) => name.startsWith("lock.takeover.")).length, attempts);
    }
  } finally {
    t.mock.restoreAll();
  }
  assert.equal(await ShieldedWallet.exists(options), true);
  assert.deepEqual(fs.readdirSync(dir).filter((name) => name.startsWith("lock")), []);
});

test("sweeping lock records keeps temporary files owned by a paused contender", async () => {
  const dir = path.join(root, "wallets");
  const options = { dir, source: served, sync: false, name: "alice" };
  const live = path.join(dir, "lock.abcd.tmp");
  const dead = path.join(dir, "lock.ef01.tmp");
  const fd = fs.openSync(live, "wx", 0o600);
  const old = new Date(0);
  try {
    fs.writeFileSync(fd, JSON.stringify({ pid: process.pid, fd, token: "abcd" }));
    fs.writeFileSync(dead, JSON.stringify({ pid: process.pid, fd: 0x7ffffffe, token: "ef01" }), { mode: 0o600 });
    for (const file of [live, dead]) fs.utimesSync(file, old, old);
    assert.equal(await ShieldedWallet.exists(options), true);
    assert.equal(fs.existsSync(live), true);
    assert.equal(fs.existsSync(dead), false);
  } finally {
    fs.closeSync(fd);
    fs.rmSync(live, { force: true });
  }
});

test("a clock adjustment cannot displace a wallet held by another worker", async (t) => {
  const options = { dir: path.join(root, "wallets"), source: served, sync: false };
  const worker = new Worker(new URL("child.mjs", import.meta.url), { argv: ["hold", JSON.stringify({ options })], stdout: true });
  try {
    await once(worker, "message");
    const now = Date.now;
    t.mock.method(Date, "now", () => now() + 5000);
    await assert.rejects(ShieldedWallet.exists(options), WalletInUseError);
    const other = await child("open", { options });
    assert.equal(other.name, "WalletInUseError");
  } finally {
    await worker.terminate();
  }
});

test("the directory can be reopened after the owning worker is terminated", async () => {
  const options = { dir: path.join(root, "wallets"), source: served, sync: false };
  const worker = new Worker(new URL("child.mjs", import.meta.url), { argv: ["hold", JSON.stringify({ options })], stdout: true });
  await once(worker, "message");
  await worker.terminate();
  assert.equal(await ShieldedWallet.exists(options), true);
});
