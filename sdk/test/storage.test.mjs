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
// What a save may leave beside the file: nothing, once it returned or threw.
const leftovers = (dir) => fs.readdirSync(dir).filter((name) => name !== "storage.json" && name !== "victim");

test("two processes saving at once lose no save that returned, and leave a whole file", async () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  _storage(file).setItem("first", "x");
  const start = Date.now() + 1000;
  const runs = await Promise.all(["a", "b"].map((prefix) => child("race", { file, prefix, count: 60, start })));
  for (const run of runs) assert.equal(run.ok, true, run.message);
  const stored = JSON.parse(fs.readFileSync(file, "utf8"));
  const lost = ["first", ...runs.flatMap((run) => run.saved)].filter((key) => !(key in stored.data));
  assert.deepEqual(lost, []);
  // Each save that returned is one generation, and the refused ones none.
  assert.equal(stored.generation, 1 + runs[0].saved.length + runs[1].saved.length);
  assert.deepEqual(leftovers(dir), []);
});

test("a save writes through no file planted at a temporary name", () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  const storage = _storage(file);
  storage.setItem("a", "1");
  const victim = path.join(dir, "victim");
  fs.writeFileSync(victim, "untouched", { mode: 0o644 });
  fs.symlinkSync(victim, `${file}.tmp`);
  storage.setItem("b", "2");
  assert.equal(fs.readFileSync(victim, "utf8"), "untouched");
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")).data, { a: "1", b: "2" });
  assert.equal(fs.lstatSync(file).isFile(), true);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  fs.rmSync(`${file}.tmp`);
  assert.deepEqual(leftovers(dir), []);
});

test("a save that cannot write every byte throws and leaves the old file", async () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  _storage(file).setItem("a", "x".repeat(1500));
  const before = fs.readFileSync(file, "utf8");
  // Files of at most 2 KiB: the new one, over 4 KiB, is cut short at the first write.
  const run = await child("save", { file, key: "b", value: "y".repeat(3000) }, { fileLimit: 2 });
  assert.equal(run.ok, false);
  assert.equal(run.code, "EFBIG");
  assert.equal(fs.readFileSync(file, "utf8"), before);
  assert.deepEqual(leftovers(dir), []);
});

test("a save whose directory cannot be synced throws, and the next save of this process is not refused", () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  const storage = _storage(file);
  storage.setItem("a", "1");
  const fsync = fs.fsyncSync;
  let calls = 0;
  // A save syncs its temporary file, then the directory once renamed.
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
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")).data, { a: "1", b: "2", c: "3" });
  assert.deepEqual(leftovers(dir), []);
});

test("a save lock left by a saver that died is taken over", () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  const storage = _storage(file);
  fs.writeFileSync(`${file}.lock`, "gone");
  const minuteAgo = new Date(Date.now() - 60_000);
  fs.utimesSync(`${file}.lock`, minuteAgo, minuteAgo);
  storage.setItem("a", "1");
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")).data, { a: "1" });
  assert.deepEqual(leftovers(dir), []);
});

test("a file that is not a wallet storage file is refused and left as it is", () => {
  const dir = directory();
  const file = path.join(dir, "storage.json");
  for (const text of ['{"generation":3,"da', "null", '{"data":{}}', '{"generation":1,"data":[]}', '{"generation":1,"data":"x"}', '{"generation":1,"data":{"a":1}}']) {
    fs.writeFileSync(file, text);
    assert.throws(() => _storage(file), (e) => e.message === `${file} is not a wallet storage file: it was left as it is. Restore it from a backup, or use another options.dir`);
    assert.equal(fs.readFileSync(file, "utf8"), text);
  }
});
