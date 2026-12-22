// The page's GlassWallet over the wallet in a worker (docs/wallet-worker.md):
// the module's names, its instances run in the worker (wallet-worker.js).
// Static calls that only parse or read run on the page's own copy of the
// module, synchronously; the rest are calls to the worker, as are an
// instance's methods, except those that take no argument, which answer from
// the snapshot the worker sends with every call's answer. Every write the
// worker's wallet makes is saved here, in localStorage, before the call
// that made it settles. A browser without workers gets the module itself.

import pageInit, * as page from "../pkg/glass_wallet.js";
import { SNAPSHOT, packError, unpackError } from "./wallet-worker.js";

// Static calls answered on the page: they parse, derive or read, and the
// page calls them synchronously. Those that write (`clear_keyfile`,
// `clear_gift`, `import_keyfile`) write the page's localStorage, which the
// next call carries to the worker (`changes`).
const PAGE_STATICS = new Set([
  "checked_keyfile", "clear_gift", "clear_keyfile", "exists", "gift_address",
  "gift_secret", "import_keyfile", "keyfile_addresses", "keyfile_identity",
  "keyfile_owner", "load_prover", "max_handoff_file_bytes", "network_id",
  "parse_request", "previous_network_keyfile", "stored_mnemonic",
  "stored_on_other_network", "usable_bridge_status", "usable_lightning_request",
]);
// An instance's synchronous setters: posted, not awaited. Messages keep
// their order, so the next call sees them.
const SETTERS = new Set(["set_courier", "set_collect_couriers"]);

const workers = typeof Worker === "function" && typeof WALLET_WORKER_URL === "string";

let worker = null;
let calls = 0;
const pending = new Map();
// What the page last told the worker localStorage holds, or heard from it.
const sent = new Map();
// A write the page could not save, until the call it belongs to fails.
let writeFailure = null;
// Each wallet's snapshot and its event listeners, by handle.
const wallets = new Map();
// Events wait for the answer of the call that raised them, so a listener
// reads the wallet as that call left it.
let events = [];
let parkedAtHide = false;

function entries() {
  const out = [];
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    out.push([key, localStorage.getItem(key)]);
  }
  return out;
}

// What localStorage holds that the worker has not been told: the page's own
// writes and other tabs'.
function changes() {
  const now = new Map(entries());
  for (const [key, value] of now) {
    if (sent.get(key) !== value) {
      sent.set(key, value);
      worker.postMessage({ t: "store", key, value });
    }
  }
  for (const key of [...sent.keys()]) {
    if (!now.has(key)) {
      sent.delete(key);
      worker.postMessage({ t: "store", key, value: null });
    }
  }
}

function call(h, m, a) {
  changes();
  const id = ++calls;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    worker.postMessage({ t: "call", id, h, m, a });
  });
}

function flushEvents() {
  const now = events;
  events = [];
  for (const { h, event } of now) for (const listener of wallets.get(h)?.listeners ?? []) listener(event);
}

function absorb(snapshots) {
  for (const [h, { values, status }] of Object.entries(snapshots)) {
    const w = wallets.get(Number(h));
    if (!w) continue;
    // A getter that failed keeps what it last read: it fails while another
    // call holds the wallet, which a read here waited for before.
    for (const [name, read] of Object.entries(values)) if (!("error" in read) || !(name in w.values)) w.values[name] = read;
    Object.assign(w.status, status);
  }
}

function receive({ data }) {
  switch (data.t) {
    case "write": {
      try {
        if (data.value === null) localStorage.removeItem(data.key);
        else localStorage.setItem(data.key, data.value);
        if (data.value === null) sent.delete(data.key);
        else sent.set(data.key, data.value);
        worker.postMessage({ t: "ack", n: data.n });
      } catch (error) {
        writeFailure ??= error;
        worker.postMessage({ t: "nack", n: data.n, error: packError(error) });
      }
      return;
    }
    case "event":
      events.push(data);
      if (pending.size === 0) flushEvents();
      return;
    case "done": {
      const call = pending.get(data.id);
      pending.delete(data.id);
      // A wallet the call made is adopted first: its snapshot is in this answer.
      const made = data.ok && data.instance ? adopt(data.instance) : undefined;
      // So is one the answer carries as a member (`create`'s `wallet`).
      const value = data.ok && data.members
        ? { ...data.value, ...Object.fromEntries(Object.entries(data.members).map(([key, member]) => [key, adopt(member)])) }
        : data.value;
      absorb(data.snapshots);
      if (writeFailure) {
        // The worker's copy holds what could not be saved: it takes the
        // page's again, and the call fails as a write here would have.
        const error = writeFailure;
        writeFailure = null;
        sent.clear();
        const now = entries();
        for (const [key, value] of now) sent.set(key, value);
        worker.postMessage({ t: "reset", entries: now });
        call?.reject(error);
      } else if (data.ok) {
        call?.resolve(data.instance ? made : value);
      } else {
        call?.reject(unpackError(data.error));
      }
      flushEvents();
      return;
    }
  }
}

// A wallet or gift sweep the worker holds, as the page uses it.
function adopt(instance) {
  const h = instance.handle;
  if (instance.kind === "sweep") {
    return {
      recipient: () => instance.recipient,
      sign: (request) => call(h, "sign", [request]),
      free: () => worker.postMessage({ t: "free", h }),
    };
  }
  const state = { values: {}, status: {}, listeners: new Set() };
  wallets.set(h, state);
  const own = {
    subscribe(listener) {
      const first = state.listeners.size === 0;
      state.listeners.add(listener);
      if (first) call(h, "subscribe", []).catch(() => {});
    },
    set_clock() {
      call(h, "set_clock", []).catch(() => {});
    },
    // How this wallet's own `request` stands: from the snapshot once the
    // worker has been asked to carry it, else a promise of the answer.
    request_status(request) {
      const read = state.status[request];
      if (read) {
        if ("error" in read) throw unpackError(read.error);
        return read.value;
      }
      worker.postMessage({ t: "watch", h, requests: [request] });
      return call(h, "request_status", [request]);
    },
    free() {
      wallets.delete(h);
      worker.postMessage({ t: "free", h });
    },
  };
  for (const name of SNAPSHOT) {
    own[name] = () => {
      const read = state.values[name];
      if (!read) throw new Error("The wallet is still loading");
      if ("error" in read) throw unpackError(read.error);
      return read.value;
    };
  }
  for (const name of SETTERS) own[name] = (...a) => worker.postMessage({ t: "set", h, m: name, a });
  return new Proxy(own, {
    get(target, name) {
      if (name in target || typeof name !== "string" || name === "then" || !/^[a-z][a-z0-9_]*$/.test(name)) return target[name];
      return (...a) => call(h, name, a);
    },
  });
}

// Start the module on the page and the wallet's worker: what the module's
// `init` is to the page.
export default async function init(options) {
  await pageInit(options);
  if (!workers) return;
  const wasm = String(options?.module_or_path ?? "");
  worker = new Worker(WALLET_WORKER_URL);
  const now = entries();
  for (const [key, value] of now) sent.set(key, value);
  try {
    await new Promise((resolve, reject) => {
      worker.onmessage = ({ data }) => {
        if (data.t === "ready") resolve();
        else if (data.t === "failed") reject(unpackError(data.error));
      };
      worker.onerror = (event) => reject(event.error ?? new Error(event.message || "The wallet's worker did not start"));
      worker.postMessage({ t: "init", wasm, entries: now });
    });
  } catch (error) {
    // A worker that did not start serves nothing: `init` again starts
    // another (the page's module, once in, stays in).
    worker.terminate();
    worker = null;
    sent.clear();
    throw error;
  }
  worker.onmessage = receive;
  worker.onerror = null;
  // The worker's module listens for the page being left (it stops a call
  // whose requests the leaving aborted); a page brought back from the
  // back/forward cache with a call so stopped reloads, as the module would.
  addEventListener("pagehide", () => {
    parkedAtHide = pending.size > 0;
    worker.postMessage({ t: "page", event: "pagehide" });
  });
  addEventListener("pageshow", (event) => {
    worker.postMessage({ t: "page", event: "pageshow" });
    if (event.persisted && parkedAtHide) location.reload();
  });
}

const statics = {
  set_morps_keys(keys) {
    page.GlassWallet.set_morps_keys(keys);
    if (worker) call(null, "set_morps_keys", [keys]).catch(() => {});
  },
};

export const GlassWallet = workers
  ? new Proxy(statics, {
      get(target, name) {
        if (name in target) return target[name];
        if (typeof name !== "string" || PAGE_STATICS.has(name) || !/^[a-z][a-z0-9_]*$/.test(name)) return page.GlassWallet[name];
        return (...a) => call(null, name, a);
      },
    })
  : page.GlassWallet;
