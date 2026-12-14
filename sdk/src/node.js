// Run the wallet on a server (Node.js 22 or newer): the same `ShieldedWallet`
// as in the browser, with the wallets kept in a directory instead of
// localStorage, through the module's storage option.
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { moduleHash, pinnedFiles } from "./engine.js";
import { DEFAULT_SOURCE, ShieldedWallet as Wallet } from "./index.js";

export { DEFAULT_SOURCE, ShieldedWalletEvent, WalletInUseError } from "./index.js";

function alive(pid) {
  try {
    return pid > 0 && (process.kill(pid, 0), true);
  } catch (e) {
    return e.code === "EPERM";
  }
}

// One process per wallet directory, refused early. It is a courtesy: what
// keeps two processes from saving over each other is the save lock and the
// check every save makes (`storage`), which also hold where this lock cannot
// see, as between two containers on one volume. Returns the lock's release.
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
    if (pid !== process.pid && alive(pid)) throw new Error(`another process (${pid}) is using the wallet in ${dir}`);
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
      throw new Error(`another process (${was}) is using the wallet in ${dir}`);
    }
    fs.rmSync(taken, { force: true });
  }
  const release = () => {
    try {
      if (fs.readFileSync(file, "utf8") === String(process.pid)) fs.rmSync(file);
    } catch {}
  };
  process.on("exit", release);
  return release;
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
    generation += 1;
    data = next;
  };
  return {
    getItem: (key) => data[key] ?? null,
    setItem: (key, value) => save({ ...data, [key]: String(value) }),
    removeItem: (key) => {
      const { [key]: _removed, ...rest } = data;
      save(rest);
    },
  };
}

/** @internal For the tests: a directory's storage, over its `storage.json`. */
export { storage as _storage };

// One of the source's files, from a directory or a URL.
async function read(source, name) {
  if (!/^https?:/i.test(source)) {
    const base = source.startsWith("file:") ? new URL(source) : pathToFileURL(path.resolve(source) + path.sep);
    return fs.readFileSync(new URL(name, base));
  }
  const response = await fetch(new URL(name, source.endsWith("/") ? source : `${source}/`));
  if (!response.ok) throw new Error(`could not load ${name} from ${source}: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

// The manifest and the two files it names: of one build, since one reading
// of the manifest names both. With `hash`, the build it names instead, from
// its own directory, refused unless its bytes are that build's.
async function load(source, hash) {
  if (hash !== undefined) {
    const files = pinnedFiles(hash);
    const [glue, wasm] = await Promise.all([read(source, files.glue), read(source, files.wasm)]);
    if ((await moduleHash(glue, wasm)) !== hash) {
      throw new Error(`the wallet module in ${files.glue.split("/")[0]}/ at ${source} is not the build options.moduleHash names: it was not run`);
    }
    return { glue, wasm, network: JSON.parse((await read(source, "manifest.json")).toString("utf8")).network };
  }
  const manifest = async () => {
    const named = JSON.parse((await read(source, "manifest.json")).toString("utf8"));
    if (typeof named?.glue !== "string" || typeof named?.wasm !== "string" || !named.network) {
      throw new Error(`manifest.json at ${source} does not describe a wallet module`);
    }
    return named;
  };
  let named = await manifest();
  for (let attempt = 0; ; attempt++) {
    try {
      const [glue, wasm] = await Promise.all([read(source, named.glue), read(source, named.wasm)]);
      return { glue, wasm, network: named.network };
    } catch (e) {
      // A deploy since the manifest was read removed the files it named: the manifest now names the new ones.
      const now = await manifest();
      if (attempt > 0 || (now.glue === named.glue && now.wasm === named.wasm)) throw e;
      named = now;
    }
  }
}

// What the wallets in `options.dir` need of Node: the module, loaded, and
// their storage. Done once: a process holds one directory, loaded from one
// source for one network, since the module keeps one storage. Its wallets
// are told apart by `options.name`.
const prepared = new Map();

async function prepare(options) {
  if (typeof options?.dir !== "string") throw new TypeError("options.dir names the wallet's directory");
  const dir = path.resolve(options.dir);
  const asked = JSON.stringify([options.source ?? null, options.network ?? null, options.walletUrl ?? null, options.moduleHash ?? null]);
  let known = prepared.get(dir);
  if (known && known.asked !== asked) {
    // Not taken silently: the source decides whose code runs with the keys.
    throw new Error(`the wallet in ${dir} is already loaded with another source, moduleHash, network or walletUrl`);
  }
  if (!known) {
    if (prepared.size) {
      throw new Error(`one wallet directory per process: this one uses ${[...prepared.keys()][0]} (options.name keeps several wallets in it)`);
    }
    // Entered before it runs: a failure, the first lines' included, takes it out again.
    const entry = (known = { asked, ready: undefined });
    prepared.set(dir, entry);
    entry.ready = (async () => {
      let release;
      try {
        fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
        release = lock(dir);
        const source = options.source ?? DEFAULT_SOURCE;
        const { glue, wasm, network } = await load(source, options.moduleHash);
        // Kept in the wallet directory, since Node imports a module from a
        // file and not from a URL; named by its content, since Node keeps
        // the module it first loaded under a name.
        const cache = path.join(dir, "module");
        fs.mkdirSync(cache, { recursive: true });
        const name = `glass_wallet-${crypto.createHash("sha256").update(glue).digest("hex").slice(0, 16)}.mjs`;
        for (const old of fs.readdirSync(cache)) {
          if (old !== name && /^glass_wallet.*\.mjs$/.test(old)) fs.rmSync(path.join(cache, old));
        }
        fs.writeFileSync(path.join(cache, name), glue);

        const module = await import(pathToFileURL(path.join(cache, name)).href);
        if (typeof module.GlassWallet?.use_storage !== "function") {
          throw new Error(`the wallet module at ${source} does not take a storage yet: it cannot run outside a browser`);
        }
        await module.default({ module_or_path: wasm });
        const remote = /^https?:/i.test(source);
        return {
          module,
          source: remote ? source : pathToFileURL(path.resolve(source) + path.sep).href,
          storage: storage(path.join(dir, "storage.json")),
          network: options.network ?? network,
          walletUrl: options.walletUrl ?? new URL("..", remote ? source : DEFAULT_SOURCE).href,
        };
      } catch (e) {
        // Nothing is open: a later call may try again.
        if (prepared.get(dir) === entry) prepared.delete(dir);
        if (release) {
          process.off("exit", release);
          release();
        }
        throw e;
      }
    })();
  }
  // What is asked of this call, over what the directory was prepared with.
  const base = await known.ready;
  return { ...base, name: options.name, replace: options.replace, sync: options.sync, syncIntervalMs: options.syncIntervalMs };
}

export const ShieldedWallet = {
  async getModuleHash(options = {}) {
    const { glue, wasm } = await load(options.source ?? DEFAULT_SOURCE);
    return moduleHash(glue, wasm);
  },
  async initialize(params = {}) {
    return Wallet.initialize({ mnemonicOrSeed: params.mnemonicOrSeed, options: await prepare(params.options) });
  },
  async exists(options) {
    return Wallet.exists(await prepare(options));
  },
  async remove(options) {
    return Wallet.remove(await prepare(options));
  },
  async importKeyfile(keyfile, options) {
    return Wallet.importKeyfile(keyfile, await prepare(options));
  },
  // A wallet made here is one of the browser entry's class.
  [Symbol.hasInstance](value) {
    return value instanceof Wallet;
  },
};
