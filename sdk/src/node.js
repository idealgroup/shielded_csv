// Run the wallet on a server (Node.js 22 or newer): the same `ShieldedWallet`
// as in the browser, with the wallets kept in a directory instead of
// localStorage, through the module's storage option.
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { moduleHash, pinnedFiles } from "./engine.js";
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

const inUse = (pid, dir) => new WalletInUseError(`the wallet in ${dir} is open in another process (pid ${pid})`);

// One process per wallet directory while it has a wallet open, refused
// early. It is a courtesy: what keeps two processes from saving over each
// other is the save lock and the check every save makes (`storage`), which
// also hold where this lock cannot see, as between two containers on one
// volume. Returns the lock's release.
function lock(dir) {
  const file = path.join(dir, "lock");
  for (let attempt = 0; ; attempt++) {
    try {
      fs.writeFileSync(file, String(process.pid), { flag: "wx", mode: 0o600 });
      break;
    } catch (e) {
      if (e.code !== "EEXIST" || attempt > 2) throw e;
    }
    let seen;
    try {
      seen = fs.readFileSync(file, "utf8");
    } catch (e) {
      if (e.code === "ENOENT") continue; // released meanwhile
      throw e;
    }
    // Our own pid is a lock left by an earlier process that had it (pid 1 in a container).
    const pid = Number(seen);
    if (pid !== process.pid && alive(pid)) throw inUse(pid, dir);
    // Left by a process that died. Take it away under a name of our own and
    // look at what was taken: another process may have replaced it since.
    const taken = `${file}.${process.pid}.${crypto.randomUUID()}`;
    try {
      fs.renameSync(file, taken);
    } catch (e) {
      if (e.code === "ENOENT") continue;
      throw e;
    }
    const was = fs.readFileSync(taken, "utf8");
    if (was !== seen) {
      // That was a live process's new lock: give it back.
      try {
        fs.linkSync(taken, file);
      } catch {}
      fs.rmSync(taken, { force: true });
      throw inUse(was, dir);
    }
    fs.rmSync(taken, { force: true });
  }
  const release = () => {
    process.off("exit", release);
    try {
      if (fs.readFileSync(file, "utf8") === String(process.pid)) fs.rmSync(file);
    } catch {}
  };
  process.on("exit", release);
  return release;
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

// Held while a save checks the file and renames over it, so that two savers,
// also in two containers on one volume, take turns. A save holds it for
// milliseconds: one older than STALE_MS was left by a saver that died, and is
// taken over. Returns the lock's release.
const STALE_MS = 5000;

function saveLock(file) {
  const lockFile = `${file}.lock`;
  const token = crypto.randomUUID();
  const until = Date.now() + 2 * STALE_MS;
  for (;;) {
    try {
      fs.writeFileSync(lockFile, token, { flag: "wx", mode: 0o600 });
      return () => {
        try {
          if (fs.readFileSync(lockFile, "utf8") === token) fs.rmSync(lockFile);
        } catch {}
      };
    } catch (e) {
      if (e.code !== "EEXIST") throw e;
    }
    let age;
    try {
      age = Date.now() - fs.statSync(lockFile).mtimeMs;
    } catch (e) {
      if (e.code === "ENOENT") continue;
      throw e;
    }
    if (age > STALE_MS) {
      // Taken away under a name of our own, and given back if what was taken
      // is a new saver's lock that replaced the stale one meanwhile.
      const taken = `${lockFile}.${crypto.randomUUID()}`;
      try {
        fs.renameSync(lockFile, taken);
      } catch (e) {
        if (e.code === "ENOENT") continue;
        throw e;
      }
      if (Date.now() - fs.statSync(taken).mtimeMs <= STALE_MS) {
        try {
          fs.linkSync(taken, lockFile);
        } catch {}
      }
      fs.rmSync(taken, { force: true });
      continue;
    }
    if (Date.now() > until) throw new Error(`could not save the wallet in ${path.dirname(file)}: ${lockFile} stayed taken`);
    // The storage is called synchronously, so the wait is too.
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5);
  }
}

// The directory's wallets as one JSON file, `{ generation, data }`.
//
// A save writes a new file beside it, syncs it, renames it over the old one
// and syncs the directory, so a crash or a power loss leaves the old or the
// new one whole, and a save that returned stays: the wallet submits a signed
// state only after it. Each save first checks, under the save lock, that the
// file is still the one this process last read or wrote, and refuses
// otherwise: a second process on the same directory cannot save its older
// state over this one's.
function storage(file) {
  const read = () => {
    let text;
    try {
      text = fs.readFileSync(file, "utf8");
    } catch (e) {
      if (e.code === "ENOENT") return { generation: 0, data: {} };
      throw e;
    }
    let stored;
    try {
      stored = JSON.parse(text);
    } catch {}
    const { generation, data } = stored ?? {};
    const keyfiles = typeof data === "object" && data !== null && !Array.isArray(data) && Object.values(data).every((value) => typeof value === "string");
    if (!Number.isSafeInteger(generation) || generation < 1 || !keyfiles) {
      // Not repaired: what is left of it may be all there is of a wallet's keys.
      throw new Error(`${file} is not a wallet storage file: it was left as it is. Restore it from a backup, or use another options.dir`);
    }
    return { generation, data };
  };
  let { generation, data } = read();
  const save = (next) => {
    // A new name, created here: a file or a symlink planted beside the
    // keyfiles is never written through, and two savers never share one.
    const tmp = `${file}.${crypto.randomUUID()}.tmp`;
    const fd = fs.openSync(tmp, "wx", 0o600);
    let renamed = false;
    try {
      try {
        // Every byte or an error: a short write on a full disk must not take the old file's place.
        fs.writeFileSync(fd, JSON.stringify({ generation: generation + 1, data: next }));
        fs.fsyncSync(fd);
      } finally {
        fs.closeSync(fd);
      }
      const unlock = saveLock(file);
      try {
        if (read().generation !== generation) {
          throw new Error(`another process changed the wallet in ${path.dirname(file)}: this one must stop using it`);
        }
        fs.renameSync(tmp, file);
        renamed = true;
        // The file is this save's from here, whatever follows: a later save
        // checks against it, not against the one it replaced.
        generation += 1;
        data = next;
      } finally {
        unlock();
      }
    } finally {
      if (!renamed) fs.rmSync(tmp, { force: true });
    }
    // The rename is durable only once the directory entry is.
    const dir = fs.openSync(path.dirname(file), "r");
    try {
      fs.fsyncSync(dir);
    } finally {
      fs.closeSync(dir);
    }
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

/** @internal For the tests: a directory's storage, over its `storage.json`. */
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

// One of the source's files, from a directory or a URL.
async function read(source, name) {
  const url = new URL(name, source);
  if (url.protocol === "file:") return fs.readFileSync(url);
  const response = await fetch(url);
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
// their storage. Done once: a process holds one directory, loaded from one
// source for one network, since the module keeps one storage. Its wallets
// are told apart by `options.name`.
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
        const left = path.join(dir, name);
        if (/^storage\.json\..+\.tmp$/.test(name) && Date.now() - fs.statSync(left).mtimeMs > STALE_MS) fs.rmSync(left, { force: true });
      }
      // Read again at every taking: another process may have used the directory meanwhile.
      if (held.storage) held.storage.reload();
      else held.storage = storage(path.join(dir, "storage.json"));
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
