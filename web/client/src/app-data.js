// What the browser keeps for a wallet that its keyfile and backup do not:
// payee labels, the requests it made, its gifts, hidden Activity rows and the
// couriers it chose. The wallet carries it as an opaque blob (`app_data`), so
// the 12 words bring it back. Per-tab caches (issued-ahead requests, prices,
// drafts) are not in it.
import { keepRequestHistory } from "./request-history.js";

export const APP_DATA_VERSION = 1;
// The wallet refuses more (`MAX_APP_DATA_BYTES`); leave room for the envelope.
export const APP_DATA_BUDGET = 60 * 1024;
export const REQUESTS = "glass_requests";
export const PAYEES = "glass_payees";
export const HIDDEN = "glass_hidden_requests";
export const COURIERS = "glass_couriers";
export const GIFTS = "glass_given_gifts";
// The addresses of gifts removed here, so a blob that still holds one does
// not bring it back.
export const REMOVED_GIFTS = "glass_removed_gifts";
// Wallet-scoped metadata among them; the rest live in plain `localStorage`.
export const APP_DATA_METADATA_KEYS = Object.freeze([REQUESTS, PAYEES, HIDDEN, REMOVED_GIFTS]);
const PAYEES_KEPT = 200;
const STATUSES = ["not_ready", "ready", "claimed"];

const bytes = (keys) => new TextEncoder().encode(JSON.stringify({ v: APP_DATA_VERSION, keys })).length;
const isObject = (value) => value && typeof value === "object" && !Array.isArray(value);

// `keys` maps each name to its value; empty ones are left out. Oldest rows go
// first when it does not fit.
export function encodeAppData(keys) {
  const kept = {};
  for (const [name, value] of Object.entries(keys)) {
    if (Array.isArray(value) ? value.length : isObject(value) && Object.keys(value).length) kept[name] = value;
  }
  if (!Object.keys(kept).length) return "";
  for (const name of [REQUESTS, HIDDEN, GIFTS, PAYEES, REMOVED_GIFTS]) {
    while (bytes(kept) > APP_DATA_BUDGET && Object.keys(kept[name] ?? {}).length) {
      // Requests are newest first; the others are oldest first.
      if (name === REQUESTS) kept[name] = kept[name].slice(0, -1);
      else kept[name] = Array.isArray(kept[name]) ? kept[name].slice(1) : Object.fromEntries(Object.entries(kept[name]).slice(1));
    }
  }
  return JSON.stringify({ v: APP_DATA_VERSION, keys: kept });
}

// The keys a blob holds; none if it is empty, unreadable or of a version this
// build does not know.
export function decodeAppData(raw) {
  try {
    const parsed = JSON.parse(raw);
    if (parsed?.v === APP_DATA_VERSION && isObject(parsed.keys)) return parsed.keys;
  } catch {}
  return {};
}

const union = (local, incoming, id = (item) => JSON.stringify(item)) => {
  const seen = new Set(local.map(id));
  return [...local, ...incoming.filter((item) => !seen.has(id(item)) && seen.add(id(item)))];
};

// What a key holds locally with `incoming` from the wallet put back under it.
// Local values win, so a restore never overwrites what is newer here.
export function mergeKey(name, local, incoming) {
  if (name === REQUESTS) {
    if (!Array.isArray(incoming)) return local;
    const rows = union(local, incoming.filter((row) => isObject(row) && typeof row.request === "string" && !row.faucet), (row) => row.request);
    return keepRequestHistory(rows.sort((a, b) => Date.parse(b.created) - Date.parse(a.created) || 0));
  }
  if (name === PAYEES) {
    return isObject(incoming) ? Object.fromEntries(Object.entries({ ...incoming, ...local }).slice(-PAYEES_KEPT)) : local;
  }
  if (name === HIDDEN || name === REMOVED_GIFTS) return Array.isArray(incoming) ? union(local, incoming.filter((hash) => typeof hash === "string")).slice(-PAYEES_KEPT) : local;
  if (name === COURIERS) return Array.isArray(incoming) ? union(local, incoming.filter((url) => typeof url === "string")) : local;
  return local;
}

// What the wasm wallet `w` says is its own, from its raw history (`direction`
// is "sent" or "received"): the addresses it paid and the couriers it uses.
export function ownedBy(w) {
  const history = w.history();
  return {
    funded: new Set(history.filter((t) => t.direction === "sent").map((t) => t.counterparty)),
    couriers: new Set([w.contacts_courier(), ...w.contacts().flatMap((c) => [c.courier, c.card_courier]), ...history.flatMap((t) => [t.courier, t.request_courier])].filter(Boolean)),
  };
}

// The app data over the browser's stores: `metadata` is the wallet-scoped
// store (`createWalletMetadata`), `storage` the plain one for the couriers,
// `gifts` the given-gift store, and `addressOf(secret)` the address a gift
// secret names here. The gift store and the couriers list are the browser's,
// not a wallet's, so the blob takes only what this wallet owns (`encode`).
export function createAppData({ metadata, storage, gifts, addressOf }) {
  const parse = (raw, fallback) => {
    try { return JSON.parse(raw) ?? fallback; } catch { return fallback; }
  };
  const emptyOf = (name) => (name === PAYEES ? {} : []);
  // `owned.funded`: the addresses this wallet's history paid; `owned.couriers`:
  // the couriers this wallet uses (its collection courier, its contacts', the
  // ones its payments named).
  const localKeys = (owned) => {
    const keys = {};
    for (const name of APP_DATA_METADATA_KEYS) keys[name] = parse(metadata.getItem(name), emptyOf(name));
    keys[REQUESTS] = Array.isArray(keys[REQUESTS]) ? keys[REQUESTS].filter((row) => !row?.faucet) : [];
    const used = parse(storage.getItem(COURIERS), []);
    keys[COURIERS] = Array.isArray(used) ? used.filter((url) => owned.couriers.has(url)) : [];
    // A gift is this wallet's only if its history paid the gift's address.
    keys[GIFTS] = gifts.list()
      .filter((gift) => owned.funded.has(gift.address ?? addressOf(gift.secret)))
      .map(({ id, ...gift }) => gift);
    return keys;
  };
  return {
    // The blob for what is stored here that `owned` says is this wallet's.
    encode: (owned) => encodeAppData(localKeys(owned)),
    // Put `raw`'s values back where the browser lacks them, as one
    // synchronous change under the wallet lock (`metadata.bind().transact`).
    // Whether anything changed.
    merge(raw, view) {
      const incoming = decodeAppData(raw);
      let changed = false;
      for (const name of APP_DATA_METADATA_KEYS) {
        if (!(name in incoming)) continue;
        const local = parse(view.getItem(name), emptyOf(name));
        const next = mergeKey(name, Array.isArray(local) === Array.isArray(emptyOf(name)) ? local : emptyOf(name), incoming[name]);
        if (JSON.stringify(next) !== JSON.stringify(local)) { view.setItem(name, JSON.stringify(next)); changed = true; }
      }
      if (COURIERS in incoming) {
        const local = parse(storage.getItem(COURIERS), []);
        const next = mergeKey(COURIERS, Array.isArray(local) ? local : [], incoming[COURIERS]);
        if (JSON.stringify(next) !== JSON.stringify(local)) { storage.setItem(COURIERS, JSON.stringify(next)); changed = true; }
      }
      if (Array.isArray(incoming[GIFTS])) {
        const held = new Set(gifts.list().map((gift) => gift.secret));
        const removed = new Set(parse(view.getItem(REMOVED_GIFTS), []));
        for (const { status, ...gift } of incoming[GIFTS]) {
          if (!isObject(gift) || typeof gift.secret !== "string" || held.has(gift.secret)) continue;
          if (removed.has(gift.address ?? addressOf(gift.secret))) continue;
          try {
            const added = gifts.add(gift);
            if (STATUSES.includes(status)) gifts.advance(added.id, status);
            held.add(gift.secret);
            changed = true;
          } catch {}
        }
      }
      return changed;
    },
  };
}
