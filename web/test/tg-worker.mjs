// One Telegram wallet app, in a worker thread of its own: the browser
// globals the wallet module expects and a fake `Telegram.WebApp` (signed
// initData from the test, DeviceStorage and SecureStorage of this device,
// CloudStorage of the account through the main thread), then the wallet's
// exports callable over the port. The relay bot and the node are real.
import { parentPort, workerData } from "node:worker_threads";
import "fake-indexeddb/auto";

class Storage {
  #map;
  constructor(from = {}) {
    this.#map = new Map(Object.entries(from));
  }
  getItem(k) {
    return this.#map.has(String(k)) ? this.#map.get(String(k)) : null;
  }
  setItem(k, v) {
    this.#map.set(String(k), String(v));
  }
  removeItem(k) {
    this.#map.delete(String(k));
  }
  clear() {
    this.#map.clear();
  }
  key(i) {
    return [...this.#map.keys()][i] ?? null;
  }
  get length() {
    return this.#map.size;
  }
  dump() {
    return Object.fromEntries(this.#map);
  }
}

const local = new Storage(workerData.storage?.local);
const session = new Storage(workerData.storage?.session);
// Node has accessors of these names that throw without a backing file;
// replaced outright.
for (const [name, store] of [["localStorage", local], ["sessionStorage", session]]) {
  Object.defineProperty(globalThis, name, { value: store, configurable: true, writable: true });
}
globalThis.window = globalThis;
globalThis.self = globalThis;
// Node's Web Locks are one manager for every thread, while each real app is
// alone in its own browser context: without `navigator.locks` the wallet
// takes its lock-free path, and a closed app leaves no lock behind.
Object.defineProperty(globalThis, "navigator", {
  value: { userAgent: "node test app", language: "en", hardwareConcurrency: 1 },
  configurable: true,
  writable: true,
});
// wasm-bindgen's `web_sys::window()` is `globalThis instanceof Window`.
globalThis.Window = class Window {
  static [Symbol.hasInstance](x) {
    return x === globalThis;
  }
};
// The page's own event target (the wallet listens for `storage` from other
// tabs; there are none here).
globalThis.addEventListener = () => {};
globalThis.removeEventListener = () => {};
// A browser wallet (`workerData.browser`) is a page of its own site.
globalThis.location = workerData.location ?? { origin: "null", href: "webxdc://app/index.html", pathname: "/index.html" };
globalThis.document = {
  visibilityState: "visible",
  getElementById: (id) => (id === "network" ? { textContent: JSON.stringify(workerData.network) } : null),
  createElement: () => {
    throw new Error("no DOM in the test app");
  },
  body: { append() {}, appendChild() {}, removeChild() {} },
  addEventListener() {},
  removeEventListener() {},
};

// The Telegram client's storages: this device's own, kept across a close by
// the dump; the account's cloud, on the main thread for all its devices.
const deviceStore = new Map(Object.entries(workerData.device ?? {}));
const secureStore = new Map(Object.entries(workerData.secure ?? {}));
const local2 = (map) => ({
  setItem(k, v, cb) {
    map.set(k, String(v));
    cb?.(null, true);
  },
  getItem(k, cb) {
    cb(null, map.has(k) ? map.get(k) : null);
  },
  removeItem(k, cb) {
    map.delete(k);
    cb?.(null, true);
  },
});
let cloudIds = 0;
const cloudCalls = new Map();
const cloudCall = (method) => (...args) => {
  const cb = typeof args.at(-1) === "function" ? args.pop() : null;
  const id = ++cloudIds;
  cloudCalls.set(id, cb);
  parentPort.postMessage({ t: "cloud", id, method, args });
};
if (!workerData.browser) globalThis.Telegram = {
  WebApp: {
    initData: workerData.initData,
    initDataUnsafe: { user: workerData.user },
    version: "9.6",
    platform: "test",
    ready() {},
    expand() {},
    close() {
      parentPort.postMessage({ t: "closed" });
    },
    openTelegramLink(url) {
      parentPort.postMessage({ t: "link", url });
    },
    DeviceStorage: local2(deviceStore),
    SecureStorage: workerData.noSecure ? undefined : local2(secureStore),
    CloudStorage: {
      setItem: cloudCall("setItem"),
      getItem: cloudCall("getItem"),
      getItems: cloudCall("getItems"),
      removeItems: cloudCall("removeItems"),
      getKeys: cloudCall("getKeys"),
    },
  },
};

const wallet = await import(workerData.bundle);
wallet.subscribeEvents?.((event) => parentPort.postMessage({ t: "event", event }));

parentPort.on("message", async (m) => {
  if (m.t === "cloudres") {
    const cb = cloudCalls.get(m.id);
    cloudCalls.delete(m.id);
    return void cb?.(m.err ?? null, m.value);
  }
  if (m.t === "dump") {
    return void parentPort.postMessage({
      t: "dump",
      id: m.id,
      storage: { local: local.dump(), session: session.dump() },
      device: Object.fromEntries(deviceStore),
      secure: Object.fromEntries(secureStore),
    });
  }
  if (m.t !== "call") return;
  try {
    const result = m.fn === "storageGet" ? local.getItem(m.args[0]) : await wallet[m.fn](...m.args);
    parentPort.postMessage({ t: "result", id: m.id, ok: result === undefined ? null : JSON.parse(JSON.stringify(result, (_, v) => (typeof v === "bigint" ? Number(v) : v))) });
  } catch (e) {
    if (process.env.DEBUG) console.error(`[${m.fn}] ${e?.stack ?? e}${e?.cause ? ` (cause: ${e.cause?.stack ?? e.cause})` : ""}`);
    parentPort.postMessage({ t: "result", id: m.id, err: String(e?.message ?? e) });
  }
});
parentPort.postMessage({ t: "ready" });
