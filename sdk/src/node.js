// Run the wallet on a server (Node.js 22 or newer): the same `ShieldedWallet`
// as in the browser, with the wallets kept in a directory instead of
// localStorage, through the module's storage option.
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { loadMorps, moduleHash, pinnedFiles } from "./engine.js";
import { DEFAULT_SOURCE, ShieldedWallet as Wallet, WalletInUseError } from "./index.js";

// What the browser entry exports, its error classes included; `ShieldedWallet` is this file's.
export * from "./index.js";

function alive(pid) {
  try {
    return pid > 0 && (process.kill(pid, 0), true);
  } catch (e) {
    return e.code === "EPERM";
  }
}

// What the system records of a process, or `{}` where that cannot be read:
// `start`, what tells it apart from a later one given its pid, as the
// system recorded it when the process started; and `zombie`, true only when
// the system says it has exited and only waits for its parent to reap it.
// `kind` is how: "linux", from /proc/<pid>/stat, its state (field 3, `Z` or
// `X`) and its start time in clock ticks since boot (field 22) with the
// boot's id; "ps", from `ps` (on macOS and other Unix), its state (`Z` first)
// and the start time it gives, in UTC and the C locale so that every process
// reads it the same. Never the clock now: only what the system recorded of
// the process.
function inspect(pid, kind) {
  try {
    if (kind === "linux") {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
      // After the command's name, in parentheses that it may itself hold,
      // the fields go on from the third.
      const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
      const zombie = fields[0] === "Z" || fields[0] === "X";
      const ticks = fields[22 - 3];
      let start;
      try {
        const boot = fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
        if (/^[0-9]+$/.test(ticks) && boot) start = `linux:${boot}:${ticks}`;
      } catch {}
      return { start, zombie };
    }
    if (kind === "ps") {
      const out = execFileSync("ps", ["-o", "stat=", "-o", "lstart=", "-p", String(pid)], {
        encoding: "utf8",
        env: { ...process.env, LC_ALL: "C", TZ: "UTC" },
        stdio: ["ignore", "pipe", "ignore"],
        timeout: 5000,
      }).trim();
      const [, state, started] = out.match(/^(\S+)\s+(.*)$/s) ?? [];
      if (state === undefined) return {};
      return { start: started.trim() ? `ps:${started.trim()}` : undefined, zombie: state.startsWith("Z") };
    }
  } catch {}
  return {};
}

// How this system's processes are read (`inspect`): from /proc where there
// is one, else from `ps`; not on Windows.
const kinds = process.platform === "win32" ? [] : process.platform === "linux" ? ["linux", "ps"] : ["ps"];

// This process's start, read as another process would read it (`inspect`).
let ownStart;
function myStart() {
  if (ownStart === undefined) {
    ownStart = { value: kinds.map((kind) => inspect(process.pid, kind).start).find((value) => value !== undefined) };
  }
  return ownStart.value;
}

// Whether the holder a lock names, of another pid, is running: a process
// with its pid that started when it did, and has not exited. A pid is
// reused, as by a container restarted with its lock left behind, and a lock
// of a process that is gone must not be held by an unrelated one that has
// its pid now. A holder that has exited but that its parent has not yet
// reaped (a zombie) still has its pid and start, and is gone too. Where the
// start cannot be read (no /proc and no `ps`, Windows, a lock without it),
// any process with the pid that is not confirmed a zombie is taken for the
// holder; a state that cannot be read is no zombie: a live holder's lock is
// never taken over.
function running(held) {
  if (!alive(held.pid)) return false;
  const recorded = typeof held.start === "string";
  const kind = recorded ? held.start.split(":")[0] : kinds[0];
  const seen = inspect(held.pid, kind);
  if (seen.zombie === true) return false;
  return !recorded || seen.start === undefined || seen.start === held.start;
}

const inUse = (pid, dir) => new WalletInUseError(`the wallet in ${dir} is open in another process (pid ${pid})`);

// Who holds a lock, from its text: the holder's pid and the descriptor
// through which it keeps the lock file open. Early locks held just the pid.
function holder(text) {
  try {
    const held = JSON.parse(text);
    if (typeof held?.pid === "number") return held;
  } catch {}
  return { pid: Number(text) };
}

// Whether a lock with this process's pid is another thread's: its
// descriptor, open in this process, is the lock file itself. A process
// before this one that had its pid (pid 1 in a restarted container) left a
// descriptor that is closed here, or open on another file.
function heldByThread(file, held) {
  if (!Number.isInteger(held.fd) || held.fd < 0 || held.fd > 0x7fffffff) return false;
  try {
    const opened = fs.fstatSync(held.fd, { bigint: true });
    const current = fs.lstatSync(file, { bigint: true });
    return opened.dev === current.dev && opened.ino === current.ino;
  } catch (error) {
    if (error.code === "EBADF" || error.code === "ENOENT") return false;
    throw error;
  }
}

// Whether the holder a lock's text names is gone: a process that is not
// running (`running`), or, with this process's pid, no thread of it
// (`heldByThread`).
function dead(file, held) {
  return held.pid === process.pid ? !heldByThread(file, held) : !running(held);
}

// A file's text, or `undefined` if it is not there.
function readText(file) {
  try {
    return fs.readFileSync(file, "utf8");
  } catch (e) {
    if (e.code === "ENOENT") return undefined;
    throw e;
  }
}

// A holder's record, `{ pid, start, fd, token }`, in a new temporary file
// of its own, kept open through `fd` while it is held (see `heldByThread`).
// `start` tells this process from a later one with its pid (`running`).
function record(dir, target) {
  const token = crypto.randomUUID();
  const start = myStart();
  const tmp = path.join(dir, `lock.${token}.tmp`);
  const fd = fs.openSync(tmp, "wx", 0o600);
  const text = JSON.stringify({ pid: process.pid, start, fd, token, target });
  try {
    fs.writeFileSync(fd, text);
  } catch (error) {
    fs.closeSync(fd);
    discard(tmp);
    throw error;
  }
  return { tmp, fd, text };
}

const GUARD = /^lock\.takeover\.[0-9a-f]{32}$/;
const LOCK_TEMP = /^lock\.[0-9a-f-]+\.tmp$/;

function guardOf(file, text) {
  const hash = crypto.createHash("sha256").update(JSON.stringify([path.basename(file), text])).digest("hex").slice(0, 32);
  return path.join(path.dirname(file), `lock.takeover.${hash}`);
}

// One process, and one thread of it, per wallet directory while it has a
// wallet open, refused early: what this module keeps of a directory (its
// storage, the module loaded for it) is a thread's own. It is a courtesy:
// what keeps two processes from saving over each other is how a save
// commits (`storage`), which also holds where this lock cannot see, as
// between two containers on one volume.
//
// The lock is taken by linking a record of its holder in as `lock`, which
// fails while any lock is there. Its holder is gone once no process has its
// pid, or the one that has it started at another time than the record says
// (`running`): a pid left in a lock is often another's after a restart. A
// lock whose holder is gone is taken over
// (`takeOver`): replaced, never removed, so the name is never free for
// another to link into meanwhile. Returns the lock's release, which removes
// the lock only while it is still this holder's.
function lock(dir) {
  const file = path.join(dir, "lock");
  const mine = record(dir);
  try {
    acquireLock(dir, file, mine.tmp);
  } catch (error) {
    fs.closeSync(mine.fd);
    throw error;
  } finally {
    discard(mine.tmp);
  }
  const release = () => {
    process.off("exit", release);
    try {
      if (fs.readFileSync(file, "utf8") === mine.text) fs.rmSync(file);
    } catch {}
    fs.closeSync(mine.fd);
  };
  process.on("exit", release);
  return release;
}

function acquireLock(dir, file, tmp) {
  for (let attempt = 0; attempt < 4; attempt++) {
    if (link(tmp, file)) return;
    const seen = readText(file);
    if (seen === undefined) continue; // released meanwhile
    const held = holder(seen);
    const { pid } = held;
    if (pid === process.pid) {
      if (heldByThread(file, held)) throw new WalletInUseError(`the wallet in ${dir} is open in another thread of this process`);
    } else if (running(held)) throw inUse(pid, dir);
    // Left by a holder that is gone. If another took it over meanwhile, the
    // next round finds that one's lock.
    if (takeOver(dir, file, seen, tmp)) return;
  }
  throw new WalletInUseError(`another process is acquiring the wallet in ${dir}`);
}

// Put the file `tmp` in place of `file`, whose text was `seen`, a holder's
// that is gone; false if another took it over or it changed. Only the
// holder of the guard named for `file` and `seen` (`guardOf`) replaces
// `file` while that is its text: one taker at a time, which looks again,
// under the guard, that the text is still `seen` and its holder still gone,
// and renames over it. Texts are never the same twice (each has a token of
// its own), so a guard holder that finds another text knows `file` was
// taken over, or released, since. The guard is a lock of its own, holding a
// record of its holder: one left by a taker that died is taken over the
// same way, under a guard of its own.
function takeOver(dir, file, seen, tmp) {
  const guard = guardOf(file, seen);
  const mine = record(dir, path.basename(file));
  let holding = false;
  try {
    holding = link(mine.tmp, guard);
    if (!holding) {
      const other = readText(guard);
      if (other === undefined || !dead(guard, holder(other))) return false;
      holding = takeOver(dir, guard, other, mine.tmp);
      if (!holding) return false;
    }
    if (readText(file) !== seen || !dead(file, holder(seen))) return false;
    // Atomic, and never leaves the name free.
    fs.renameSync(tmp, file);
    return true;
  } finally {
    if (holding) {
      try {
        if (fs.readFileSync(guard, "utf8") === mine.text) fs.rmSync(guard);
      } catch {}
    }
    discard(mine.tmp);
    fs.closeSync(mine.fd);
  }
}

// A guard's target state cannot recur. A temporary record may still be in
// use by a paused contender, so its age is not enough to remove it.
function sweepLocks(dir) {
  for (const name of fs.readdirSync(dir)) {
    const file = path.join(dir, name);
    if (GUARD.test(name)) {
      const { target } = holder(readText(file));
      if (typeof target !== "string" || (target !== "lock" && !GUARD.test(target))) continue;
      const guarded = path.join(dir, target);
      const text = readText(guarded);
      if (text === undefined || guardOf(guarded, text) !== file) fs.rmSync(file, { force: true });
    } else if (LOCK_TEMP.test(name)) {
      const held = holder(readText(file));
      if (held.pid > 0 && Number.isInteger(held.fd) && dead(file, held)) fs.rmSync(file, { force: true });
    }
  }
}

// The directory holds the seeds, and whoever may write in it can replace a
// keyfile or plant what this process then writes through: it must be this
// user's alone. (Where there are no uids, as on Windows, it is not checked.)
function ownDirectory(dir) {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (typeof process.getuid !== "function") return;
  const stat = fs.statSync(dir);
  if (stat.uid !== process.getuid()) {
    throw new Error(`the wallet directory ${dir} belongs to another user (uid ${stat.uid}): use a directory of this user's own`);
  }
  if (stat.mode & 0o022) {
    throw new Error(`the wallet directory ${dir} is writable by others than its owner: make it private (chmod 700) or use another`);
  }
}

// A temporary file of a save older than this was left by a save that died,
// and so was a claim without its generation: a save takes milliseconds.
const STALE_MS = 5000;

const GENERATION = /^storage\.([1-9][0-9]{0,15})\.json$/;
const RECOVERY_TEMP = /^storage\.recover\.([1-9][0-9]{0,15})\.[0-9a-f-]+\.tmp$/;
const CLAIM = /^claim\.(0|[1-9][0-9]{0,15})$/;
const generationFile = (dir, generation) => path.join(dir, `storage.${generation}.json`);
const claimFile = (dir, generation) => path.join(dir, `claim.${generation}`);

// The numbers of the directory's files of one kind, highest first.
function numbered(dir, pattern) {
  const found = [];
  for (const name of fs.readdirSync(dir)) {
    const match = pattern.exec(name);
    if (match && Number.isSafeInteger(Number(match[1]))) found.push(Number(match[1]));
  }
  return found.sort((a, b) => b - a);
}

function syncDirectory(dir) {
  const handle = fs.openSync(dir, "r");
  try {
    fs.fsyncSync(handle);
  } finally {
    fs.closeSync(handle);
  }
}

// Write `value` as JSON to a new file of its own, every byte and synced, and
// link it in as `file`; false if `file` exists. The temporary name is new
// and created here, so a file or a symlink planted beside the keyfiles is
// never written through, and a link never replaces what is there.
function publish(dir, file, value) {
  const recovery = value.recovered && !value.pruned;
  const prefix = recovery ? `storage.recover.${value.generation}` : "storage";
  const tmp = path.join(dir, `${prefix}.${crypto.randomUUID()}.tmp`);
  const fd = fs.openSync(tmp, "wx", 0o600);
  let ready = false;
  try {
    try {
      if (recovery && numbered(dir, GENERATION)[0] >= value.generation) return undefined;
      // Every byte or an error: a short write on a full disk must not be committed.
      fs.writeFileSync(fd, JSON.stringify(value));
      fs.fsyncSync(fd);
    } finally {
      fs.closeSync(fd);
    }
    ready = true;
    return { tmp, link: () => link(tmp, file) };
  } finally {
    if (!ready) discard(tmp);
  }
}

// Remove a temporary file of this process's own, as far as it can. One left
// behind is never read, and `hold` removes it once it is old: a save that
// committed is not failed for it.
function discard(file) {
  try {
    fs.rmSync(file, { force: true });
  } catch {}
}

function link(from, to) {
  try {
    fs.linkSync(from, to);
    return true;
  } catch (e) {
    if (e.code === "EEXIST") return false;
    throw e;
  }
}

// The directory's wallets, `{ generation, data }`, kept as one file per
// generation, `storage.<generation>.json`, of which the highest is the
// wallets as they are; the one before it is kept too.
//
// A save from generation g writes the whole new state to a file of its own
// and syncs it, then claims g and commits g + 1, each with a hard link,
// which never replaces a name that exists:
//
// - the claim links `storage.<g>.json` as `claim.<g>`. Only one save can
//   claim a generation, and a save that read a generation others have moved
//   on from finds it claimed, or, once it was removed as old, finds no
//   generation to link: whoever saved first wins, with no lock and nothing
//   to take over, so a process however long paused cannot save its older
//   state over a later one;
// - the commit links the new file as `storage.<g + 1>.json`, a name only
//   the claim's holder writes.
//
// The directory is synced before the save returns, so a crash or power loss
// leaves whole states, and a save that returned stays: the wallet submits a
// signed state only after it. A save is refused, having committed nothing,
// once another process has claimed the generation it read.
//
// A claim left without its generation (its save died between the two
// links) would stop every save: once it is older than `staleMs`, a reader
// commits the generation for it, as a copy of the one claimed, marked
// `recovered`. A save still holding that claim, paused, then finds its
// generation taken, and since the names of a recovered generation and of
// its claim are never removed, it finds it taken however long it was
// paused. Their contents go: once older than the generations kept, both
// are replaced by a tombstone, `{ generation, recovered: true, pruned:
// true }`, so that no copy of the keyfiles, of wallets removed since
// included, stays behind. A tombstone is never read as a state: a reader
// that finds one where it listed the highest generation lists again.
//
// A storage opened while such a claim was fresh read the generation
// claimed, and its saves are refused while the claim may still commit.
// Once it is stale, a save refused its claim commits the copy itself if no
// reader has, and goes on from it, as from the same state; anything else
// that took the generation is another process's change.
//
// A save that committed but cannot sync the directory throws, since its
// state is not known to be durable; the wallets read as that state all the
// same, as the directory does, and the next save goes on from it. Its
// temporary file is removed as far as it can be: one left is not read, and
// is removed once old when the directory is next held.
function storage(dir, { staleMs = STALE_MS } = {}) {
  const notStorage = (file) =>
    // Not repaired: what is left of it may be all there is of a wallet's keys.
    new Error(`${file} is not a wallet storage file: it was left as it is. Restore it from a backup, or use another options.dir`);
  // A generation's file: `undefined` if it is gone; with `tombstone`, a
  // recovered generation's tombstone too, which is otherwise refused.
  const parse = (file, generation, { tombstone = false } = {}) => {
    let text;
    try {
      text = fs.readFileSync(file, "utf8");
    } catch (e) {
      if (e.code === "ENOENT") return undefined;
      throw e;
    }
    let stored;
    try {
      stored = JSON.parse(text);
    } catch {}
    if (tombstone && stored?.generation === generation && stored.recovered === true && stored.pruned === true) return stored;
    const { data } = stored ?? {};
    const keyfiles = typeof data === "object" && data !== null && !Array.isArray(data) && Object.values(data).every((value) => typeof value === "string");
    if (stored?.generation !== generation || !keyfiles) throw notStorage(file);
    return stored;
  };
  // A generation's state, or `undefined` if others have moved on from it
  // (removed or pruned since it was listed).
  const state = (generation) => {
    if (generation === 0) return { generation: 0, data: {} };
    const stored = parse(generationFile(dir, generation), generation, { tombstone: true });
    return stored?.pruned ? undefined : stored;
  };
  const claimOf = (generation) => fs.lstatSync(claimFile(dir, generation), { throwIfNoEntry: false });
  // Whether a claim is old enough to be a save's that died. Its time is its
  // link's (the generation's change time).
  const stale = (claim) => Date.now() - Math.floor(Math.max(claim.ctimeMs, claim.mtimeMs)) >= staleMs;
  // Commit generation g + 1 for the save that claimed g and died, as a copy
  // of g's state; nothing if g + 1 is there already.
  const recover = (generation, data) => {
    const file = generationFile(dir, generation + 1);
    const recovered = publish(dir, file, { generation: generation + 1, data, recovered: true });
    if (!recovered) return;
    try {
      recovered.link();
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      const [newest = 0] = numbered(dir, GENERATION);
      if (newest <= generation + 1) throw error;
    } finally {
      discard(recovered.tmp);
    }
    syncDirectory(dir);
  };
  const read = () => {
    for (;;) {
      const [generation = 0] = numbered(dir, GENERATION);
      if (generation === 0 && fs.existsSync(path.join(dir, "storage.json"))) {
        // Not taken for none: it holds the keyfiles of an earlier version.
        throw new Error(
          `${dir} holds the wallets of an earlier version of this SDK (storage.json), which this one does not read: it was left as it is. Use another options.dir`,
        );
      }
      const stored = state(generation);
      if (stored === undefined) {
        // Removed or pruned since it was listed: a later generation is
        // there. A tombstone that is still the highest is no state at all.
        if (numbered(dir, GENERATION)[0] === generation && fs.existsSync(generationFile(dir, generation))) {
          throw notStorage(generationFile(dir, generation));
        }
        continue;
      }
      // Claimed: committed meanwhile, or a save died between its two links.
      const claim = claimOf(generation);
      if (claim && stale(claim)) {
        recover(generation, stored.data);
        continue;
      }
      return { generation, data: stored.data };
    }
  };
  let { generation, data } = read();
  const changed = () => new Error(`another process changed the wallet in ${dir}: this one must stop using it`);
  // Claim the generation read; false if another save has it, or it was removed as old.
  const claim = () => {
    if (generation === 0) {
      // No generation to link: the first save claims an empty one, kept for good.
      try {
        fs.writeFileSync(claimFile(dir, 0), "", { flag: "wx", mode: 0o600 });
        return true;
      } catch (e) {
        if (e.code !== "EEXIST") throw e;
        return false;
      }
    }
    try {
      return link(generationFile(dir, generation), claimFile(dir, generation));
    } catch (e) {
      // Removed as old: others saved since.
      if (e.code !== "ENOENT") throw e;
      return false;
    }
  };
  // After a claim refused: whether the generation read was claimed by a save
  // that died, and is committed for it as a copy, `recovered`, of the state
  // read. That is this state still, and the save goes on from it. (Opened
  // while that claim was fresh, the storage read the generation claimed.)
  // A save that holds the claim finds the generation it would commit taken.
  const resume = () => {
    const claim = claimOf(generation);
    if (!claim || !stale(claim)) return false;
    if (!fs.existsSync(generationFile(dir, generation + 1))) {
      const stored = state(generation);
      if (stored === undefined) return false;
      recover(generation, stored.data);
    }
    const [newest] = numbered(dir, GENERATION);
    if (newest !== generation + 1) return false;
    const recovered = state(newest);
    if (!recovered?.recovered) return false;
    const keys = Object.keys(data);
    const same = keys.length === Object.keys(recovered.data).length && keys.every((key) => Object.hasOwn(recovered.data, key) && recovered.data[key] === data[key]);
    if (!same) return false;
    generation = newest;
    return true;
  };
  const save = (next) => {
    for (let retried = false; ; retried = true) {
      const committed = generation + 1;
      const written = publish(dir, generationFile(dir, committed), { generation: committed, data: next });
      let claimed;
      try {
        claimed = claim();
        if (claimed) {
          if (!written.link()) throw changed();
          // Committed: this is the state now, whatever follows. A later save
          // claims this generation, which only this save could commit.
          generation = committed;
          data = next;
        }
      } finally {
        discard(written.tmp);
      }
      if (claimed) break;
      if (retried || !resume()) throw changed();
    }
    // The new names are durable only once the directory entries are: until
    // then the save throws, though committed.
    syncDirectory(dir);
    // What is older than the one before, generation then claim, lowest
    // first: a claim goes only once its generation has, so a save that read
    // it finds it claimed or gone. The names of recovered generations, and
    // of their claims, stay, each holding a tombstone instead of the
    // keyfiles: renamed over the name, which never leaves it free. What
    // cannot be removed now is removed by a later save.
    try {
      let buried = false;
      const bury = (file, old) => {
        const { tmp } = publish(dir, file, { generation: old, recovered: true, pruned: true });
        try {
          fs.renameSync(tmp, file);
        } finally {
          discard(tmp);
        }
        buried = true;
      };
      for (const name of fs.readdirSync(dir)) {
        const pending = RECOVERY_TEMP.exec(name);
        if (pending && Number(pending[1]) < generation - 1) fs.rmSync(path.join(dir, name), { force: true });
      }
      for (const old of numbered(dir, GENERATION).reverse()) {
        if (old >= generation - 1) break;
        const stored = parse(generationFile(dir, old), old, { tombstone: true });
        if (stored?.recovered) {
          if (stored.pruned) continue;
          // The claim first: it is a link to the same file, keyfiles and all.
          if (fs.existsSync(claimFile(dir, old))) bury(claimFile(dir, old), old);
          bury(generationFile(dir, old), old);
          continue;
        }
        fs.rmSync(generationFile(dir, old), { force: true });
        fs.rmSync(claimFile(dir, old), { force: true });
      }
      if (buried) syncDirectory(dir);
      for (const old of numbered(dir, CLAIM)) {
        if (old > 0 && old < generation - 1 && !fs.existsSync(generationFile(dir, old))) fs.rmSync(claimFile(dir, old), { force: true });
      }
    } catch {}
  };
  return {
    getItem: (key) => (Object.hasOwn(data, key) ? data[key] : null),
    setItem: (key, value) => save({ ...data, [key]: String(value) }),
    removeItem: (key) => {
      const { [key]: _removed, ...rest } = data;
      save(rest);
    },
    reload: () => {
      ({ generation, data } = read());
    },
  };
}

/** @internal For the tests: a directory's storage. */
export { storage as _storage };

// The source as one URL ending in "/" (a directory as a file: URL), so that
// spellings of one source are one, and names resolve under it as in the
// browser entry.
function normalise(source) {
  if (/^(https?|file):/i.test(source)) {
    const url = new URL(source);
    if (!url.pathname.endsWith("/")) url.pathname += "/";
    return url.href;
  }
  return pathToFileURL(path.resolve(source) + path.sep).href;
}

// Whether the source is another machine. In Node the module runs with all of
// the server's rights: over plain http anyone on the way could swap it, so
// that is refused but to this machine.
function remote(source) {
  const url = new URL(source);
  const host = url.hostname;
  if (url.protocol === "file:" || host === "localhost" || host === "[::1]" || /^127\.\d+\.\d+\.\d+$/.test(host)) return false;
  if (url.protocol === "http:") {
    throw new Error(`the wallet module is not loaded over plain http from ${url.host}: anyone on the way could change the code this server runs. Use https`);
  }
  return true;
}

// One of the source's files, from a directory or a URL. Only what lies under
// the source is read: a name that resolves anywhere else (another host or
// scheme, or above the source's directory), or a redirect, would run code
// from a place nobody chose, unpinned with all of this server's rights.
async function read(source, name) {
  const url = new URL(name, source);
  if (!url.href.startsWith(source)) {
    throw new Error(`${name} is not under the wallet module's source ${source}: it was not loaded`);
  }
  if (url.protocol === "file:") return fs.readFileSync(url);
  const response = await fetch(url, { redirect: "error" });
  if (!response.ok) throw new Error(`could not load ${name} from ${source}: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

async function manifest(source) {
  const named = JSON.parse((await read(source, "manifest.json")).toString("utf8"));
  if (typeof named?.glue !== "string" || typeof named?.wasm !== "string" || !named.network) {
    throw new Error(`manifest.json at ${source} does not describe a wallet module`);
  }
  return named;
}

// The manifest and the two files it names: of one build, since one reading
// of the manifest names both.
async function load(source) {
  let named = await manifest(source);
  for (let attempt = 0; ; attempt++) {
    try {
      const [glue, wasm] = await Promise.all([read(source, named.glue), read(source, named.wasm)]);
      return { glue, wasm, network: named.network };
    } catch (e) {
      // A deploy since the manifest was read removed the files it named: the manifest now names the new ones.
      const now = await manifest(source);
      if (attempt > 0 || (now.glue === named.glue && now.wasm === named.wasm)) throw e;
      named = now;
    }
  }
}

// The build `hash` names, refused unless its bytes are that build's. Kept in
// `cache` once checked, so that a pinned server starts while the host is down
// or after it dropped the build; what is kept is checked like a download.
async function loadPinned(source, hash, cache) {
  const files = pinnedFiles(hash);
  const kept = [path.join(cache, `${hash}.js`), path.join(cache, `${hash}.wasm`)];
  try {
    const [glue, wasm] = kept.map((file) => {
      if (!fs.lstatSync(file).isFile()) throw new Error(`${file} is not a file`);
      return fs.readFileSync(file);
    });
    if ((await moduleHash(glue, wasm)) === hash) return { glue, wasm };
  } catch {}
  const [glue, wasm] = await Promise.all([read(source, files.glue), read(source, files.wasm)]);
  if ((await moduleHash(glue, wasm)) !== hash) {
    throw new Error(`the wallet module in ${files.glue.split("/")[0]}/ at ${source} is not the build options.moduleHash names: it was not run`);
  }
  try {
    fs.mkdirSync(cache, { recursive: true, mode: 0o700 });
    fs.chmodSync(cache, 0o700);
    for (const [file, bytes] of [[kept[0], glue], [kept[1], wasm]]) {
      fs.rmSync(file, { force: true });
      fs.writeFileSync(file, bytes, { flag: "wx", mode: 0o600 });
    }
  } catch {
    // Not kept: the next start downloads it again.
  }
  return { glue, wasm };
}

// What the wallets in `options.dir` need of Node: the module, loaded, and
// their storage. Done once: a thread holds one directory, loaded from one
// source for one network, since the module keeps one storage. Its wallets
// are told apart by `options.name`. This and `holds` are a thread's own (a
// worker has its own), so the directory lock keeps a directory to one
// thread at a time.
const prepared = new Map();

// The directory lock, by directory: held while a wallet of it is open or a
// static call runs, so that another process may use the directory once this
// one has let go of its wallets. With it, the directory's storage.
const holds = new Map();

// Hold the directory; returns the storage and the hold's release.
function hold(dir) {
  let held = holds.get(dir);
  if (!held) holds.set(dir, (held = { count: 0, release: undefined, storage: undefined }));
  if (held.count === 0) {
    ownDirectory(dir);
    const release = lock(dir);
    try {
      // What a save that died left behind: a copy of every keyfile, under a
      // name no later save uses. A save takes milliseconds, so an old one is
      // nobody's any more.
      for (const name of fs.readdirSync(dir)) {
        if (!/^storage\..+\.tmp$/.test(name)) continue;
        const left = path.join(dir, name);
        const stat = fs.lstatSync(left, { throwIfNoEntry: false });
        if (stat && Date.now() - stat.mtimeMs > STALE_MS) fs.rmSync(left, { force: true });
      }
      sweepLocks(dir);
      // Read again at every taking: another process may have used the directory meanwhile.
      if (held.storage) held.storage.reload();
      else held.storage = storage(dir);
    } catch (e) {
      release();
      throw e;
    }
    held.release = release;
  }
  held.count += 1;
  let done = false;
  return {
    storage: held.storage,
    release: () => {
      if (done) return;
      done = true;
      if (--held.count === 0) held.release();
    },
  };
}

// The options a call of the browser entry takes, and the hold on the directory to release once done with them.
async function prepare(options) {
  if (typeof options?.dir !== "string") throw new TypeError("options.dir names the wallet's directory");
  if (options.storage !== undefined) throw new TypeError("options.storage is not taken in Node: options.dir takes its place");
  if (options.module !== undefined) {
    throw new TypeError("options.module is not taken in Node: options.dir takes its place, with the module loaded from options.source");
  }
  const dir = path.resolve(options.dir);
  const source = normalise(options.source ?? DEFAULT_SOURCE);
  if (remote(source) && options.moduleHash === undefined) {
    throw new Error(
      `the wallet module from ${source} would run on this server with all of its rights, as whatever that host serves at each start: ` +
        "pass options.moduleHash, the hash of a build you trust (ShieldedWallet.getModuleHash({ source }) gives the one served now), " +
        "or a local copy of the module as options.source",
    );
  }
  const asked = JSON.stringify([source, options.network ?? null, options.walletUrl ?? null, options.moduleHash ?? null]);
  let known = prepared.get(dir);
  if (known && known.asked !== asked) {
    // Not taken silently: the source decides whose code runs with the keys.
    throw new Error(`the wallet in ${dir} is already loaded with another source, moduleHash, network or walletUrl`);
  }
  if (!known && prepared.size) {
    throw new Error(`one wallet directory per process: this one uses ${[...prepared.keys()][0]} (options.name keeps several wallets in it)`);
  }
  const held = hold(dir);
  try {
    if (!known) {
      // Entered before it runs: a failure, the first lines' included, takes it out again.
      const entry = (known = { asked, ready: undefined });
      prepared.set(dir, entry);
      entry.ready = (async () => {
        try {
          const cache = path.join(dir, "module");
          // Copies an earlier version imported the module from: nothing is run from this directory now.
          try {
            for (const old of fs.readdirSync(cache)) {
              if (/^glass_wallet.*\.mjs$/.test(old)) fs.rmSync(path.join(cache, old), { force: true });
            }
          } catch {}
          let glue, wasm;
          let network = options.network;
          if (options.moduleHash !== undefined) {
            ({ glue, wasm } = await loadPinned(source, options.moduleHash, cache));
            // The manifest only for the network, and not at all if that is given.
            network ??= (await manifest(source)).network;
          } else {
            const loaded = await load(source);
            ({ glue, wasm } = loaded);
            network ??= loaded.network;
          }
          // From memory: the bytes just read (and checked, if pinned) are
          // the ones that run, and nothing on disk can stand in for them.
          const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
          if (typeof module.GlassWallet?.use_storage !== "function") {
            throw new Error(`the wallet module at ${source} does not take a storage yet: it cannot run outside a browser`);
          }
          await module.default({ module_or_path: wasm });
          await loadMorps(module.GlassWallet, network, () => read(source, "morps-keys.bin"));
          return {
            module,
            source,
            network,
            walletUrl: options.walletUrl ?? new URL("..", source.startsWith("file:") ? DEFAULT_SOURCE : source).href,
          };
        } catch (e) {
          // Nothing is open: a later call may try again.
          if (prepared.get(dir) === entry) prepared.delete(dir);
          throw e;
        }
      })();
    }
    // What is asked of this call, over what the directory was prepared with.
    const base = await known.ready;
    return {
      options: { ...base, storage: held.storage, name: options.name, sync: options.sync, syncIntervalMs: options.syncIntervalMs },
      release: held.release,
    };
  } catch (e) {
    held.release();
    throw e;
  }
}

// A static call, holding the directory while it runs.
async function holding(options, call) {
  const { options: prepared, release } = await prepare(options);
  try {
    return await call(prepared);
  } finally {
    release();
  }
}

export const ShieldedWallet = {
  async getModuleHash(options = {}) {
    // Only read, not run: a remote source needs no pin for it, but plain http to another machine is still refused.
    const source = normalise(options.source ?? DEFAULT_SOURCE);
    remote(source);
    const { glue, wasm } = await load(source);
    return moduleHash(glue, wasm);
  },
  async initialize(params = {}) {
    const { options, release } = await prepare(params.options);
    try {
      const made = await Wallet.initialize({ mnemonicOrSeed: params.mnemonicOrSeed, replace: params.replace, create: params.create, options });
      // The directory stays held until the last of its wallets is cleaned up.
      const cleanup = made.wallet.cleanup;
      made.wallet.cleanup = async () => {
        try {
          await cleanup.call(made.wallet);
        } finally {
          release();
        }
      };
      return made;
    } catch (e) {
      release();
      throw e;
    }
  },
  async exists(options) {
    return holding(options, (prepared) => Wallet.exists(prepared));
  },
  async remove(options) {
    return holding(options, (prepared) => Wallet.remove(prepared));
  },
  async importKeyfile(keyfile, options, extra) {
    return holding(options, (prepared) => Wallet.importKeyfile(keyfile, prepared, extra));
  },
  // A wallet made here is one of the browser entry's class.
  [Symbol.hasInstance](value) {
    return value instanceof Wallet;
  },
};
