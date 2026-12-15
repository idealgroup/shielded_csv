import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { _storage } from "../dist/node.js";
import { child, temp } from "./source.mjs";

// The storage of a wallet directory, on its own: no wallet module is loaded here.
const root = temp();
test.after(() => fs.rmSync(root, { recursive: true, force: true }));
let made = 0;
const directory = () => {
  const dir = path.join(root, String(made++));
  fs.mkdirSync(dir, { mode: 0o700 });
  return dir;
};
const generations = (dir) =>
  fs
    .readdirSync(dir)
    .flatMap((name) => /^storage\.(\d+)\.json$/.exec(name)?.[1] ?? [])
    .map(Number)
    .sort((a, b) => a - b);
// The state as a reader finds it: the highest generation.
const latest = (dir) => JSON.parse(fs.readFileSync(path.join(dir, `storage.${generations(dir).at(-1)}.json`), "utf8"));
// What a save may leave beside the generations and their claims: nothing, once it returned or threw.
const leftovers = (dir) => fs.readdirSync(dir).filter((name) => !/^(storage\.\d+\.json|claim\.\d+)$/.test(name) && name !== "victim");

test("two processes saving at once lose no save that returned, and leave whole files", async () => {
  const dir = directory();
  _storage(dir).setItem("first", "x");
  const start = Date.now() + 1000;
  const runs = await Promise.all(["a", "b"].map((prefix) => child("race", { dir, prefix, count: 60, start })));
  for (const run of runs) assert.equal(run.ok, true, run.message);
  const stored = latest(dir);
  const lost = ["first", ...runs.flatMap((run) => run.saved)].filter((key) => !(key in stored.data));
  assert.deepEqual(lost, []);
  // Each save that returned is one generation, and the refused ones none.
  assert.equal(stored.generation, 1 + runs[0].saved.length + runs[1].saved.length);
  // The latest and the one before it are kept.
  assert.deepEqual(generations(dir), [stored.generation - 1, stored.generation]);
  assert.deepEqual(leftovers(dir), []);
});

test("a save of a state another process has moved on from is refused, however long it was paused", () => {
  const dir = directory();
  _storage(dir).setItem("a", "1");
  // Read at generation 1, then paused while another commits.
  const paused = _storage(dir);
  const other = _storage(dir);
  other.setItem("b", "2");
  assert.throws(() => paused.setItem("c", "3"), /another process changed the wallet in .*: this one must stop using it/);
  assert.deepEqual(latest(dir), { generation: 2, data: { a: "1", b: "2" } });

  // Paused long enough that the generation it would commit was committed
  // and removed again as old: the name is free, and the save still refused.
  const longPaused = _storage(dir);
  for (const key of ["d", "e", "f"]) other.setItem(key, key);
  assert.deepEqual(generations(dir), [4, 5]);
  assert.throws(() => longPaused.setItem("g", "7"), /another process changed the wallet/);
  assert.deepEqual(latest(dir), { generation: 5, data: { a: "1", b: "2", d: "d", e: "e", f: "f" } });
  // Read again, it saves.
  longPaused.reload();
  longPaused.setItem("g", "7");
  assert.equal(latest(dir).generation, 6);
  assert.deepEqual(leftovers(dir), []);
});

test("a save that died between its claim and its commit is committed for it, and the claim never taken twice", () => {
  const dir = directory();
  const first = _storage(dir);
  first.setItem("a", "1");
  // A save from generation 1 that claimed it and died (or is paused) before it committed 2.
  const paused = _storage(dir);
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  // Not while the claim is fresh: its save may be about to commit.
  assert.throws(() => first.setItem("b", "2"), /another process changed the wallet/);
  assert.deepEqual(generations(dir), [1]);
  // Once it is old, the next reader commits generation 2 for it: the state claimed, as it was.
  const next = _storage(dir, { staleMs: 0 });
  assert.deepEqual(latest(dir), { generation: 2, data: { a: "1" }, recovered: true });
  for (const key of ["b", "c", "d", "e"]) next.setItem(key, key);
  // The recovered generation stays, so the paused save finds it taken however late it comes.
  assert.deepEqual(generations(dir), [2, 5, 6]);
  assert.throws(() => paused.setItem("x", "x"), /another process changed the wallet/);
  assert.deepEqual(latest(dir).data, { a: "1", b: "b", c: "c", d: "d", e: "e" });
  assert.deepEqual(leftovers(dir), []);
});

test("a recovered generation keeps its name but not the keyfiles once older than those kept", () => {
  const dir = directory();
  _storage(dir).setItem("a", "1");
  const paused = _storage(dir);
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const next = _storage(dir, { staleMs: 0 });
  // Read at the recovered generation, then paused while others save on.
  const pausedAtRecovered = _storage(dir);
  next.setItem("removed", "keys-of-a-removed-wallet");
  next.removeItem("removed");
  for (const key of ["b", "c", "d"]) next.setItem(key, key);
  // The recovered generation 2 stays, as a tombstone; so does its claim, made by the save that committed 3.
  assert.deepEqual(generations(dir), [2, 6, 7]);
  for (const name of ["storage.2.json", "claim.2"]) {
    const text = fs.readFileSync(path.join(dir, name), "utf8");
    assert.deepEqual(JSON.parse(text), { generation: 2, recovered: true, pruned: true }, name);
    assert.doesNotMatch(text, /keys-of-a-removed-wallet|"a"/, name);
    assert.equal(fs.statSync(path.join(dir, name)).mode & 0o777, 0o600);
  }
  // The keyfiles are nowhere but in the generations kept (and the claim of the one before, a link to it).
  for (const name of fs.readdirSync(dir)) {
    if (!/^(storage\.[67]\.json|claim\.6)$/.test(name)) assert.doesNotMatch(fs.readFileSync(path.join(dir, name), "utf8"), /"a":"1"/, name);
  }
  // Both paused saves are still refused, however late they come.
  assert.throws(() => pausedAtRecovered.setItem("x", "x"), /another process changed the wallet/);
  assert.throws(() => paused.setItem("x", "x"), /another process changed the wallet/);
  assert.deepEqual(latest(dir).data, { a: "1", b: "b", c: "c", d: "d" });
  // Saving on, the tombstone is passed over, and the directory reads as its latest state.
  next.setItem("e", "e");
  assert.deepEqual(generations(dir), [2, 7, 8]);
  assert.deepEqual(_storage(dir).getItem("e"), "e");
  assert.deepEqual(leftovers(dir), []);
  // A tombstone is never a state, should it be the highest.
  const lone = directory();
  fs.writeFileSync(path.join(lone, "storage.4.json"), JSON.stringify({ generation: 4, recovered: true, pruned: true }));
  assert.throws(() => _storage(lone), /storage\.4\.json is not a wallet storage file/);
});

test("a save that committed but could not sync the directory throws, and the wallet reads as committed", (t) => {
  const dir = directory();
  const storage = _storage(dir);
  storage.setItem("a", "1");
  const fsync = fs.fsyncSync;
  let failures = 1;
  t.mock.method(fs, "fsyncSync", (fd) => {
    if (fs.fstatSync(fd).isDirectory() && failures-- > 0) throw Object.assign(new Error("injected directory sync failure"), { code: "EIO" });
    return fsync(fd);
  });
  assert.throws(() => storage.setItem("b", "2"), /injected directory sync failure/);
  // On disk and in the open storage alike, the save is in.
  assert.equal(latest(dir).generation, 2);
  assert.equal(storage.getItem("b"), "2");
  // The next save goes on from it, not refused as another process's change.
  storage.setItem("c", "3");
  assert.deepEqual(latest(dir), { generation: 3, data: { a: "1", b: "2", c: "3" } });
  assert.deepEqual(leftovers(dir), []);
});

test("a save whose temporary file cannot be removed is committed all the same, and the wallet reads as committed", (t) => {
  const dir = directory();
  const storage = _storage(dir);
  storage.setItem("a", "1");
  const rm = fs.rmSync;
  let failures = 1;
  t.mock.method(fs, "rmSync", (file, ...rest) => {
    if (/\.tmp$/.test(String(file)) && failures-- > 0) throw Object.assign(new Error("injected unlink failure"), { code: "EIO" });
    return rm(file, ...rest);
  });
  storage.setItem("b", "2");
  assert.equal(failures, 0);
  // On disk and in the open storage alike, the save is in, and the next goes on from it.
  assert.equal(storage.getItem("b"), "2");
  assert.deepEqual(latest(dir), { generation: 2, data: { a: "1", b: "2" } });
  storage.setItem("c", "3");
  assert.deepEqual(latest(dir), { generation: 3, data: { a: "1", b: "2", c: "3" } });
  // What is left is the temporary file, which holding the directory removes once old.
  assert.deepEqual(leftovers(dir).map((name) => /^storage\..+\.tmp$/.test(name)), [true]);
});

test("a storage opened while a dead save's claim was fresh saves on once the claim is stale", async () => {
  const dir = directory();
  _storage(dir).setItem("a", "1");
  const behind = _storage(dir, { staleMs: 200 });
  // A save from generation 1 that claimed it and died (or is paused) before it committed 2.
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const opened = _storage(dir, { staleMs: 200 });
  const twin = _storage(dir, { staleMs: 200 });
  // Not while the claim is fresh: its save may be about to commit.
  assert.throws(() => opened.setItem("b", "2"), /another process changed the wallet/);
  assert.deepEqual(generations(dir), [1]);
  await new Promise((resolve) => setTimeout(resolve, 300));
  // Then it commits the claimed state for the dead save, as a reader would, and goes on from it.
  opened.setItem("b", "2");
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, "storage.2.json"), "utf8")), { generation: 2, data: { a: "1" }, recovered: true });
  assert.deepEqual(latest(dir), { generation: 3, data: { a: "1", b: "2" } });
  // The save holding the claim finds the name of the generation it would commit taken.
  assert.throws(() => fs.linkSync(path.join(dir, "storage.3.json"), path.join(dir, "storage.2.json")), { code: "EEXIST" });
  // Another storage of generation 1, or one opened with this one, is refused: the state moved on.
  assert.throws(() => behind.setItem("x", "x"), /another process changed the wallet/);
  assert.throws(() => twin.setItem("x", "x"), /another process changed the wallet/);
  opened.setItem("c", "3");
  assert.deepEqual(latest(dir), { generation: 4, data: { a: "1", b: "2", c: "3" } });
  assert.deepEqual(leftovers(dir), []);
});

test("a recovery delayed before opening its temporary file skips the obsolete write", (t) => {
  const dir = directory();
  _storage(dir).setItem("removed", "fixture");
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const open = fs.openSync;
  let paused = true;
  t.mock.method(fs, "openSync", (file, flags, ...rest) => {
    if (paused && flags === "wx" && file.endsWith(".tmp")) {
      paused = false;
      fs.writeFileSync(path.join(dir, "storage.2.json"), JSON.stringify({ generation: 2, data: {} }));
      const writer = _storage(dir);
      writer.setItem("b", "b");
      writer.setItem("c", "c");
      assert.deepEqual(generations(dir), [3, 4]);
      t.mock.method(fs, "writeFileSync", () => assert.fail("wrote an obsolete recovery payload"));
    }
    return open(file, flags, ...rest);
  });
  const reader = _storage(dir, { staleMs: 0 });
  assert.equal(paused, false);
  assert.equal(reader.getItem("removed"), null);
  assert.equal(reader.getItem("c"), "c");
  assert.deepEqual(leftovers(dir), []);
});

test("pruning prevents a paused recovery from ever linking the removed keyfiles", (t) => {
  const dir = directory();
  _storage(dir).setItem("removed", "keys-of-a-removed-wallet");
  // A save from generation 1 claimed it, and is slow to commit 2.
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const link = fs.linkSync;
  let paused = true;
  t.mock.method(fs, "linkSync", (from, to) => {
    if (paused && to === path.join(dir, "storage.2.json")) {
      paused = false;
      // The recovery, its copy written, is paused before its link: the slow
      // save commits 2, and others remove the wallet and save on until 2 is pruned.
      fs.writeFileSync(path.join(dir, "storage.2.json"), JSON.stringify({ generation: 2, data: { removed: "keys-of-a-removed-wallet", w: "w" } }));
      const other = _storage(dir);
      other.removeItem("removed");
      other.setItem("b", "b");
      other.setItem("c", "c");
      assert.deepEqual(generations(dir), [4, 5]);
      link(from, to);
      assert.fail("recovery published removed keyfiles before it could clean up");
    }
    return link(from, to);
  });
  const reader = _storage(dir, { staleMs: 0 });
  assert.equal(paused, false);
  assert.deepEqual(reader.getItem("c"), "c");
  assert.deepEqual(generations(dir), [4, 5]);
  for (const name of fs.readdirSync(dir)) assert.doesNotMatch(fs.readFileSync(path.join(dir, name), "utf8"), /keys-of-a-removed-wallet/, name);
  assert.deepEqual(leftovers(dir), []);
  // Had the recovery died before it removed its copy, the next save leaves a tombstone of it.
  fs.writeFileSync(path.join(dir, "storage.2.json"), JSON.stringify({ generation: 2, data: { removed: "keys-of-a-removed-wallet" }, recovered: true }));
  reader.setItem("d", "d");
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, "storage.2.json"), "utf8")), { generation: 2, recovered: true, pruned: true });
});

test("another writer can claim a recovered copy as soon as it is linked", (t) => {
  const dir = directory();
  _storage(dir).setItem("a", "1");
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const link = fs.linkSync;
  let paused = true;
  t.mock.method(fs, "linkSync", (from, to) => {
    const linked = link(from, to);
    if (paused && to === path.join(dir, "storage.2.json")) {
      // Linked in time, then paused while another reads the copy and saves on from it.
      paused = false;
      _storage(dir).setItem("b", "b");
    }
    return linked;
  });
  _storage(dir, { staleMs: 0 });
  assert.equal(paused, false);
  assert.deepEqual(generations(dir), [2, 3]);
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, "storage.2.json"), "utf8")), { generation: 2, data: { a: "1" }, recovered: true });
  // The save holding claim 1 still finds the generation it would commit taken.
  assert.throws(() => link(path.join(dir, "storage.3.json"), path.join(dir, "storage.2.json")), { code: "EEXIST" });
});

test("a reader that listed a recovered generation as the highest just before it was pruned reads the latest state", (t) => {
  const dir = directory();
  _storage(dir).setItem("a", "1");
  fs.linkSync(path.join(dir, "storage.1.json"), path.join(dir, "claim.1"));
  const next = _storage(dir, { staleMs: 0 });
  for (const key of ["b", "c", "d"]) next.setItem(key, key);
  assert.deepEqual(generations(dir), [2, 4, 5]);
  // Listed while the recovered generation 2 was the highest, read once it is a tombstone.
  const readdir = fs.readdirSync;
  let stale = true;
  t.mock.method(fs, "readdirSync", (...args) => (stale ? ((stale = false), ["storage.2.json", "claim.2"]) : readdir(...args)));
  const reader = _storage(dir);
  assert.equal(stale, false);
  assert.equal(reader.getItem("d"), "d");
  reader.setItem("e", "e");
  assert.deepEqual(latest(dir).data, { a: "1", b: "b", c: "c", d: "d", e: "e" });
});

test("a save writes through no file planted at the next generation's name", () => {
  const dir = directory();
  const storage = _storage(dir);
  storage.setItem("a", "1");
  const victim = path.join(dir, "victim");
  fs.writeFileSync(victim, "untouched", { mode: 0o644 });
  fs.symlinkSync(victim, path.join(dir, "storage.2.json"));
  assert.throws(() => storage.setItem("b", "2"), /another process changed the wallet/);
  assert.equal(fs.readFileSync(victim, "utf8"), "untouched");
  // Read, it is no storage file.
  assert.throws(() => _storage(dir), /storage\.2\.json is not a wallet storage file/);
  // Taken away, the refused save's claim is committed for it, and saves go on.
  fs.rmSync(path.join(dir, "storage.2.json"));
  const again = _storage(dir, { staleMs: 0 });
  again.setItem("b", "2");
  assert.deepEqual(latest(dir).data, { a: "1", b: "2" });
  for (const generation of generations(dir)) {
    assert.equal(fs.lstatSync(path.join(dir, `storage.${generation}.json`)).isFile(), true);
    assert.equal(fs.statSync(path.join(dir, `storage.${generation}.json`)).mode & 0o777, 0o600);
  }
  assert.equal(fs.readFileSync(victim, "utf8"), "untouched");
  assert.deepEqual(leftovers(dir), []);
});

test("a save that cannot write every byte throws and leaves the state as it was", async () => {
  const dir = directory();
  _storage(dir).setItem("a", "x".repeat(1500));
  const before = latest(dir);
  // Files of at most 2 KiB: the new one, over 4 KiB, is cut short at the first write.
  const run = await child("save", { dir, key: "b", value: "y".repeat(3000) }, { fileLimit: 2 });
  assert.equal(run.ok, false);
  assert.equal(run.code, "EFBIG");
  assert.deepEqual(generations(dir), [1]);
  assert.deepEqual(latest(dir), before);
  assert.deepEqual(leftovers(dir), []);
});

test("a save whose directory cannot be synced throws, and the next save of this process is not refused", () => {
  const dir = directory();
  const storage = _storage(dir);
  storage.setItem("a", "1");
  const fsync = fs.fsyncSync;
  let calls = 0;
  // A save syncs its new generation's file, then the directory once linked.
  fs.fsyncSync = (fd) => {
    if (++calls === 2) throw Object.assign(new Error("EIO: i/o error, fsync"), { code: "EIO" });
    return fsync(fd);
  };
  try {
    assert.throws(() => storage.setItem("b", "2"), /EIO/);
  } finally {
    fs.fsyncSync = fsync;
  }
  assert.equal(storage.getItem("b"), "2");
  storage.setItem("c", "3");
  assert.deepEqual(latest(dir).data, { a: "1", b: "2", c: "3" });
  assert.deepEqual(leftovers(dir), []);
});

test("a file that is not a wallet storage file is refused and left as it is", () => {
  const dir = directory();
  const file = path.join(dir, "storage.3.json");
  for (const text of ['{"generation":3,"da', "null", '{"data":{}}', '{"generation":2,"data":{}}', '{"generation":3,"data":[]}', '{"generation":3,"data":"x"}', '{"generation":3,"data":{"a":1}}']) {
    fs.writeFileSync(file, text);
    assert.throws(() => _storage(dir), (e) => e.message === `${file} is not a wallet storage file: it was left as it is. Restore it from a backup, or use another options.dir`);
    assert.equal(fs.readFileSync(file, "utf8"), text);
  }
});

test("a directory of an earlier version is refused and left as it is", () => {
  const dir = directory();
  fs.writeFileSync(path.join(dir, "storage.json"), '{"generation":1,"data":{}}');
  assert.throws(() => _storage(dir), /holds the wallets of an earlier version of this SDK \(storage\.json\), which this one does not read/);
  assert.deepEqual(fs.readdirSync(dir), ["storage.json"]);
});
