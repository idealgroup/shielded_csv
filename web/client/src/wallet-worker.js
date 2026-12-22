// The wallet's module in a worker (docs/wallet-worker.md): it answers the
// page's proxy (wallet-proxy.js), keeps the page's localStorage in a copy
// whose writes it posts back, and holds every request until the writes made
// before it are saved. `serve` takes the module's exports and a port, so the
// page runs the same code in place of a worker where it has none.

import { duringRestart, restartsSeen, watchRestarts } from "./maintenance.js";

// The instance methods that take no argument and are read synchronously on
// the page: each call's answer carries them (`snapshot`). `mnemonic` and
// `export_keyfile` are secrets and are asked for only when wanted.
export const SNAPSHOT = [
  "address", "addresses", "app_data", "balance", "contacts", "contacts_courier",
  "escrow_capacity", "failed_incoming", "history", "holds_receipt", "identity",
  "incoming", "instance", "introductions", "named_accounts", "paid_introduced_requests",
  "pending_nullifier", "ratchet_pending", "received_requests", "requests",
  "sent_requests", "share_card", "tips", "withdrawal_states",
];

// An error as a message carries it: structured cloning keeps an Error's
// name and message but not what the module set on it (`paymentOutcome`).
export function packError(error) {
  if (!(error instanceof Error)) return { thrown: error };
  return { name: error.name, message: error.message, props: { ...error } };
}

export function unpackError(packed) {
  if ("thrown" in packed) return packed.thrown;
  return Object.assign(new Error(packed.message), { name: packed.name }, packed.props);
}

// Serve the module `glass` (the wasm-bindgen exports, initialised) on
// `port` (postMessage / onmessage), over the storage `entries` the page
// read. `scope` is the global whose `fetch` the module calls.
export function serve({ glass, port, entries, scope }) {
  const { GlassWallet, GlassGiftSweep } = glass;
  const store = new Map(entries);
  // Writes posted and not yet saved by the page, by number.
  let written = 0;
  let saved = 0;
  let failure = null;
  const waiting = [];
  const settle = () => {
    while (waiting.length && (failure || waiting[0].upTo <= saved)) {
      const { resolve, reject } = waiting.shift();
      failure ? reject(failure) : resolve();
    }
  };
  const post = (message) => port.postMessage(message);
  const write = (key, value) => {
    if (failure) throw failure;
    if (value === null) store.delete(key);
    else store.set(key, value);
    post({ t: "write", n: ++written, key, value });
  };
  GlassWallet.use_storage({
    getItem: (key) => (store.has(key) ? store.get(key) : null),
    setItem: (key, value) => write(key, String(value)),
    removeItem: (key) => write(key, null),
  });
  // A call that failed on a service's `503` (`serviceUnavailable`, set by
  // the module) while the site gave its restart answer fails as
  // `restarting` (maintenance.js); any other failure stays the module's.
  watchRestarts(scope);
  // No request leaves before the writes made before it are saved: the
  // wallet saves a signed state before it submits it.
  const fetch = scope.fetch.bind(scope);
  scope.fetch = (...args) => {
    const upTo = written;
    if (upTo <= saved && !failure) return fetch(...args);
    return new Promise((resolve, reject) => {
      waiting.push({ upTo, resolve, reject });
      settle();
    }).then(() => fetch(...args));
  };

  // Instances by handle, and the requests each wallet's snapshot answers
  // `request_status` for.
  const held = new Map();
  let handles = 0;
  const watched = new Map();
  const hold = (value) => {
    if (value instanceof GlassWallet) {
      const h = ++handles;
      held.set(h, value);
      watched.set(h, new Set());
      return { handle: h, kind: "wallet" };
    }
    if (GlassGiftSweep && value instanceof GlassGiftSweep) {
      const h = ++handles;
      held.set(h, value);
      return { handle: h, kind: "sweep", recipient: value.recipient() };
    }
    return null;
  };
  const read = (fn) => {
    try {
      return { value: fn() };
    } catch (error) {
      return { error: packError(error) };
    }
  };
  // Each wallet as the call left it.
  const snapshots = () => {
    const out = {};
    for (const [h, w] of held) {
      if (!(w instanceof GlassWallet)) continue;
      const values = {};
      for (const name of SNAPSHOT) values[name] = read(() => w[name]());
      const status = {};
      for (const request of watched.get(h)) status[request] = read(() => w.request_status(request));
      out[h] = { values, status };
    }
    return out;
  };
  const events = new Set();

  port.onmessage = async ({ data }) => {
    switch (data.t) {
      case "ack":
        saved = Math.max(saved, data.n);
        settle();
        return;
      case "nack":
        failure = unpackError(data.error);
        settle();
        return;
      case "store":
        // Another tab's write, or the page's own: the copy follows.
        if (data.value === null) store.delete(data.key);
        else store.set(data.key, data.value);
        return;
      case "reset":
        store.clear();
        for (const [key, value] of data.entries) store.set(key, value);
        failure = null;
        written = saved;
        settle();
        return;
      case "page":
        scope.dispatchEvent?.(new Event(data.event));
        return;
      case "free":
        held.get(data.h)?.free();
        held.delete(data.h);
        watched.delete(data.h);
        return;
      case "watch":
        for (const request of data.requests) watched.get(data.h)?.add(request);
        return;
      case "set":
        // A synchronous setter the page does not wait for.
        try {
          held.get(data.h)[data.m](...data.a);
        } catch {}
        return;
      case "call": {
        const { id, h, m, a } = data;
        const since = restartsSeen();
        let reply;
        try {
          let value;
          if (h == null) {
            value = await GlassWallet[m](...a);
          } else {
            const target = held.get(h);
            if (!target) throw new Error("This wallet was closed");
            if (m === "subscribe") {
              if (!events.has(h)) {
                events.add(h);
                target.subscribe((event) => post({ t: "event", h, event }));
              }
              value = undefined;
            } else if (m === "set_clock") {
              target.set_clock(() => Math.floor(Date.now() / 1000));
              value = undefined;
            } else {
              value = await target[m](...a);
            }
          }
          const instance = hold(value);
          if (instance) {
            reply = { id, ok: true, instance };
          } else {
            // An answer may carry an instance as a member (`create` answers
            // `{ wallet, address, mnemonic }`). Posted as it is, the wallet
            // would reach the page as a copy of its fields with no methods,
            // so each such member is held here and named by its handle.
            let members;
            if (value && Object.getPrototypeOf(value) === Object.prototype) {
              for (const [key, member] of Object.entries(value)) {
                const made = hold(member);
                if (!made) continue;
                (members ??= {})[key] = made;
                value = { ...value, [key]: undefined };
              }
            }
            reply = members ? { id, ok: true, value, members } : { id, ok: true, value };
          }
        } catch (error) {
          reply = { id, ok: false, error: packError(duringRestart(error, since)) };
        }
        reply.t = "done";
        reply.upTo = written;
        reply.snapshots = snapshots();
        post(reply);
        return;
      }
    }
  };
}
