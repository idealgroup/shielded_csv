// One chat wallet app, in a worker thread of its own: the browser globals
// the wallet module expects, `webxdc` wired to the main thread (the test
// bridge), and the wallet's exports callable over the port.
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
globalThis.location = { origin: "null", href: "webxdc://app/index.html", pathname: "/index.html" };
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
// The card line the app last minted (client-wallet.js leaves it here for a
// fake bridge), handed to the test bridge as a forwarded card.
globalThis.fakeBridge = {};

let listener = null;
let replayDone = null;
globalThis.webxdc = {
  selfAddr: workerData.selfAddr,
  selfName: workerData.selfName,
  sendUpdateInterval: 1000,
  sendUpdateMaxSize: 100 * 1024,
  sendUpdate(update) {
    parentPort.postMessage({ t: "update", payload: update.payload });
  },
  setUpdateListener(cb, since = 0) {
    listener = cb;
    parentPort.postMessage({ t: "replay", since });
    // Settled once the bridge has replayed the stream, as a host settles it.
    return new Promise((resolve) => (replayDone = resolve));
  },
  sendToChat(message) {
    parentPort.postMessage({ t: "sendToChat", message });
    return Promise.resolve();
  },
  importFiles() {
    return Promise.resolve([]);
  },
};

const wallet = await import(workerData.bundle);
wallet.subscribeEvents?.((event) => parentPort.postMessage({ t: "event", event }));

parentPort.on("message", async (m) => {
  if (m.t === "deliver") return void listener?.(m.update);
  if (m.t === "replayed") return void replayDone?.();
  if (m.t === "dump") return void parentPort.postMessage({ t: "dump", id: m.id, storage: { local: local.dump(), session: session.dump() } });
  if (m.t !== "call") return;
  try {
    const result =
      m.fn === "lastCard"
        ? globalThis.fakeBridge.lastCard
        : m.fn === "storageGet"
          ? local.getItem(m.args[0])
          : m.fn === "restoreBackupBase64"
            ? await wallet.restoreBackupFile(new File([Buffer.from(m.args[0], "base64")], m.args[1]), m.args[2])
          : await wallet[m.fn](...m.args);
    parentPort.postMessage({ t: "result", id: m.id, ok: result === undefined ? null : JSON.parse(JSON.stringify(result, (_, v) => (typeof v === "bigint" ? Number(v) : v))) });
  } catch (e) {
    parentPort.postMessage({ t: "result", id: m.id, err: String(e?.message ?? e) });
  }
});
parentPort.postMessage({ t: "ready" });
