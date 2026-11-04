// The bridge variant's transport (docs/chat-wallet.md, "Bridge variant"):
// the wallet runs inside the mini-app, and a stateless bridge bot in the
// chat proxies its node calls and relays messages between owners. Loaded
// before the wasm (xdc-bridge/main.js imports it first), it:
//
// - replaces `window.fetch` for URLs under the node bases `#network` names
//   (`publisher`, `vrpc`, `archive`, `validator_url`): each call goes out as
//   `{ req, call: "http", args: [{ method, url, headers?, body? | body_b64? }] }`
//   and the bridge answers `{ res, ok: { status, content_type?, body | body_b64 } }`,
//   from which a `Response` is made. The wasm's transport (reqwest) calls the
//   page's fetch, so no Rust changes. Relative URLs (the wasm itself, the
//   fonts) go to the real fetch; any other absolute URL (the price, an
//   explorer) rejects at once: the sandbox has no network;
// - exports `call(name, ...args)` for the bridge's other calls (`card`,
//   `relay`), and `onPush(listener)` for its pushes `{ push: { ... } }`, each
//   given with its status-update serial so a listener can skip those it
//   handled in an earlier session (updates replay on open);
// - keeps the owner's own Delta Chat address, which the bridge pushes as
//   `{ push: { me } }` on first contact, in localStorage (`me()`);
// - carries the wallet's own sealed copies, `{ sync: { v, z, box } }`
//   (client/src/wallet-sync.js): `sendSync(payload)` posts one, and
//   `onSync(listener)` hears every one in the stream, the app's own
//   included, with its serial. The bridge ignores them.
//
// Request ids are a random per-session prefix plus a counter; an answer to
// any other id is dropped.

const network = JSON.parse(document.getElementById("network").textContent);
const BASES = [network.publisher, network.vrpc, network.archive, network.validator_url]
  .filter((u) => typeof u === "string" && u)
  .map((u) => u.replace(/\/+$/, ""));

const ME_KEY = "glass_chat_me";
const NAME_KEY = "glass_chat_name";
// The invite link of the bridge this app talks through: named on this
// wallet's requests (record 9), so other bridges can reach it.
const BRIDGE_KEY = "glass_chat_bridge";
const PREFIX = Math.random().toString(36).slice(2, 8);
let counter = 0;
const pending = new Map();
const pushListeners = new Set();

function xdc() {
  const api = globalThis.webxdc;
  if (!api) throw new Error("Not running inside a chat: window.webxdc is missing");
  return api;
}

function send(payload) {
  return new Promise((resolve, reject) => {
    const id = `${PREFIX}-${++counter}`;
    pending.set(id, { resolve, reject });
    try {
      xdc().sendUpdate({ payload: { req: id, ...payload } }, "");
    } catch (e) {
      pending.delete(id);
      reject(e);
    }
  });
}

export function call(name, ...args) {
  return send({ call: name, args });
}

const stored = (key) => {
  try {
    return localStorage.getItem(key) || "";
  } catch {
    return "";
  }
};
const store = (key, value) => {
  try {
    if (typeof value === "string" && value) localStorage.setItem(key, value);
  } catch {}
};

export function me() {
  return stored(ME_KEY);
}

export function myName() {
  return stored(NAME_KEY);
}

export function bridgeInvite() {
  return stored(BRIDGE_KEY);
}

// Who this owner is and which bridge this is, asked for when no first push
// told us yet (the bridge answers `me` with `{ addr, name, bridge }`).
export async function identify() {
  if (me() && bridgeInvite()) return;
  const answer = await call("me");
  store(ME_KEY, answer?.addr);
  store(NAME_KEY, answer?.name);
  store(BRIDGE_KEY, answer?.bridge);
}

// Pushes replayed before any listener is in place (a host that replays as
// the listener is set, before the wallet module has registered its own):
// kept, and handed to the first listener.
const earlyPushes = [];

export function onPush(listener) {
  pushListeners.add(listener);
  for (const [push, serial] of earlyPushes.splice(0)) {
    try {
      listener(push, serial);
    } catch {}
  }
  return () => pushListeners.delete(listener);
}

// Sync updates heard before the wallet module listens, handed to its first
// listener as pushes are.
const syncListeners = new Set();
const earlySync = [];

export function sendSync(payload) {
  xdc().sendUpdate({ payload: { sync: payload } }, "");
}

export function onSync(listener) {
  syncListeners.add(listener);
  for (const [payload, serial] of earlySync.splice(0)) {
    try {
      listener(payload, serial);
    } catch {}
  }
  return () => syncListeners.delete(listener);
}

// Whether the stream holds the wallet's sealed copy: this chat's wallet
// opens on this device with its 12 words.
let synced = false;
const syncedListeners = new Set();

export function walletSynced() {
  return synced;
}

export function onSynced(listener) {
  syncedListeners.add(listener);
  return () => syncedListeners.delete(listener);
}

// Whether this app message's stream shows a wallet at work (a card
// minted, a relay sent): the same message opened on another device of the
// profile, or on this one before its storage went, has a wallet, and a
// second one made here would be a second wallet at the same address.
// Storage is per device, so a device without the wallet sees only this.
let elsewhere = false;
const elsewhereListeners = new Set();
const WALLET_CALLS = new Set(["relay", "link", "card"]);

export function walletElsewhere() {
  return elsewhere;
}

export function onElsewhere(listener) {
  elsewhereListeners.add(listener);
  return () => elsewhereListeners.delete(listener);
}

function onUpdate(update) {
  const payload = update?.payload;
  if (!payload || typeof payload !== "object") return;
  if (payload.sync && typeof payload.sync === "object") {
    if (!synced) {
      synced = true;
      for (const listener of syncedListeners) {
        try {
          listener();
        } catch {}
      }
    }
    const serial = Number(update.serial) || 0;
    if (!syncListeners.size) earlySync.push([payload.sync, serial]);
    for (const listener of syncListeners) {
      try {
        listener(payload.sync, serial);
      } catch {}
    }
    return;
  }
  if (payload.req !== undefined && WALLET_CALLS.has(payload.call)) {
    if (!elsewhere) {
      elsewhere = true;
      for (const listener of elsewhereListeners) {
        try {
          listener();
        } catch {}
      }
    }
    return;
  }
  if ("res" in payload) {
    const waiting = pending.get(payload.res);
    if (!waiting) return;
    pending.delete(payload.res);
    if ("err" in payload) waiting.reject(new Error(String(payload.err)));
    else waiting.resolve(payload.ok);
  } else if (payload.push && typeof payload.push === "object") {
    if (typeof payload.push.me === "string" && payload.push.me) {
      store(ME_KEY, payload.push.me);
      store(NAME_KEY, payload.push.name);
      store(BRIDGE_KEY, payload.push.bridge);
    }
    if (!pushListeners.size) earlyPushes.push([payload.push, Number(update.serial) || 0]);
    for (const listener of pushListeners) {
      try {
        listener(payload.push, Number(update.serial) || 0);
      } catch {}
    }
  }
}

// Settled once the host has handed over every update it held when the
// listener was set (webxdc's `setUpdateListener` promise): what the stream
// says about this chat's wallet is known from then on.
let replay = Promise.resolve();
try {
  replay = Promise.resolve(xdc().setUpdateListener(onUpdate, 0)).catch(() => {});
} catch {}

export function replayed() {
  return replay;
}

// fetch over the bridge

const nativeFetch = globalThis.fetch.bind(globalThis);

function routed(url) {
  return BASES.some((base) => url === base || url.startsWith(base + "/"));
}

const bytesToBase64 = (bytes) => btoa(String.fromCharCode(...bytes));
const base64ToBytes = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));

async function bridgedFetch(input, init = {}) {
  const request = input instanceof Request ? input : new Request(input, init);
  const url = request.url;
  const method = request.method || "GET";
  const headers = {};
  request.headers.forEach((value, key) => (headers[key] = value));
  const http = { method, url, headers };
  if (method !== "GET" && method !== "HEAD") {
    const bytes = new Uint8Array(await request.arrayBuffer());
    if (bytes.length) {
      const type = headers["content-type"] || "";
      const text = /json|text|urlencoded/i.test(type) ? new TextDecoder("utf-8", { fatal: true }) : null;
      try {
        if (text) http.body = text.decode(bytes);
        else http.body_b64 = bytesToBase64(bytes);
      } catch {
        http.body_b64 = bytesToBase64(bytes);
      }
    }
  }
  // As every call: `{ req, call: "http", args: [{ method, url, headers, body }] }`.
  const answer = await call("http", http);
  if (!answer || typeof answer !== "object") throw new TypeError("The bridge gave no answer");
  const status = Number(answer.status) || 200;
  const body = typeof answer.body_b64 === "string" ? base64ToBytes(answer.body_b64) : String(answer.body ?? "");
  const responseHeaders = { ...(answer.headers || {}) };
  if (typeof answer.content_type === "string" && answer.content_type) responseHeaders["content-type"] = answer.content_type;
  // 204 and 304 take no body.
  const response = new Response(status === 204 || status === 304 ? null : body, { status, headers: responseHeaders });
  // A made Response has no URL; the wasm's transport reads it (reqwest).
  Object.defineProperty(response, "url", { value: url });
  return response;
}

globalThis.fetch = function fetch(input, init) {
  const url = typeof input === "string" ? input : input instanceof URL ? input.href : input?.url;
  if (typeof url === "string" && routed(url.replace(/\/+$/, "") === url ? url : url)) return bridgedFetch(input, init);
  if (typeof url === "string" && /^https?:\/\//i.test(url)) {
    return Promise.reject(new TypeError(`No network in the chat wallet: ${url.split("/").slice(0, 3).join("/")}`));
  }
  return nativeFetch(input, init);
};

globalThis.glassBridge = { call, onPush, me, myName, bridgeInvite, identify, walletElsewhere, onElsewhere, sendSync, onSync, walletSynced, onSynced, replayed };
