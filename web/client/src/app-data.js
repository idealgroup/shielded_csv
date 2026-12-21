// What the browser keeps for a wallet that its keyfile and backup do not:
// payee labels, Activity's entry labels, the requests it made, its gifts, hidden Activity rows and the
// couriers it chose. The wallet carries it as an opaque blob (`app_data`), so
// the 12 words bring it back. Per-tab caches (issued-ahead requests, prices,
// drafts) are not in it.
import { keepRequestHistory } from "./request-history.js";

export const APP_DATA_VERSION = 1;
// The wallet refuses more (`MAX_APP_DATA_BYTES`); leave room for the envelope.
export const APP_DATA_BUDGET = 60 * 1024;
export const REQUESTS = "glass_requests";
export const PAYEES = "glass_payees";
// Activity's entry labels: `{ "coin:<coin>" | "gift:<address>": text }`.
export const ENTRY_LABELS = "glass_entry_labels";
export const HIDDEN = "glass_hidden_requests";
export const COURIERS = "glass_couriers";
export const GIFTS = "glass_given_gifts";
// The addresses of gifts marked removed, so a blob that still holds one does
// not bring it back. The app writes none; the list travels and merges as it
// is.
export const REMOVED_GIFTS = "glass_removed_gifts";
// Wallet-scoped metadata among them; the rest live in plain `localStorage`.
export const APP_DATA_METADATA_KEYS = Object.freeze([REQUESTS, PAYEES, ENTRY_LABELS, HIDDEN, REMOVED_GIFTS]);
const PAYEES_KEPT = 200;
const STATUSES = ["not_ready", "ready", "claimed"];
const SECRET = /^[0-9a-f]{32}$/;

const bytes = (keys) => new TextEncoder().encode(JSON.stringify({ v: APP_DATA_VERSION, keys })).length;
const isObject = (value) => value && typeof value === "object" && !Array.isArray(value);

// `keys` maps each name to its value; empty ones are left out. Oldest rows go
// first when it does not fit, gifts last, since a gift's secret is cash and
// the rest is not: Activity's entry labels (the most cosmetic, and a full
// list is a large share of the budget), requests, hidden rows, payee labels,
// then removal markers (an
// old marker dropped can at worst let a removed gift's row back from another
// copy, its secret still the giver's), then stored gifts, claimed ones first
// (their secrets are spent: losing the record loses no coins). `carried`: gift
// rows whose only copy is the wallet's blob (`merge` could not store them),
// put after the gifts and never left out; where they still do not fit the
// result is null, for the caller to leave the wallet's blob as it is.
// `omitted`, if given, has `carried` set to how many rows were protected so,
// and `gifts` to how many unclaimed gift rows were
// left out.
export function encodeAppData(keys, carried = [], omitted = null) {
  const kept = {};
  for (const [name, value] of Object.entries(keys)) {
    if (Array.isArray(value) ? value.length : isObject(value) && Object.keys(value).length) kept[name] = value;
  }
  const whole = () => (carried.length ? { ...kept, [GIFTS]: [...(kept[GIFTS] ?? []), ...carried] } : kept);
  if (!Object.keys(whole()).length) return "";
  const claimed = (gift) => gift?.status === "claimed";
  if (kept[GIFTS]) kept[GIFTS] = [...kept[GIFTS].filter(claimed), ...kept[GIFTS].filter((gift) => !claimed(gift))];
  const unclaimed = () => (kept[GIFTS] ?? []).filter((gift) => !claimed(gift)).length;
  const gifts = unclaimed();
  for (const name of [ENTRY_LABELS, REQUESTS, HIDDEN, PAYEES, REMOVED_GIFTS, GIFTS]) {
    while (bytes(whole()) > APP_DATA_BUDGET && Object.keys(kept[name] ?? {}).length) {
      // Requests are newest first; the others are oldest first.
      if (name === REQUESTS) kept[name] = kept[name].slice(0, -1);
      else kept[name] = Array.isArray(kept[name]) ? kept[name].slice(1) : Object.fromEntries(Object.entries(kept[name]).slice(1));
    }
  }
  if (omitted) {
    omitted.gifts = gifts - unclaimed();
    omitted.carried = carried.length;
  }
  if (bytes(whole()) > APP_DATA_BUDGET) return null;
  return JSON.stringify({ v: APP_DATA_VERSION, keys: whole() });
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
  // An entry label is text; one that is not is skipped.
  if (name === ENTRY_LABELS) {
    return isObject(incoming) ? Object.fromEntries(Object.entries({ ...Object.fromEntries(Object.entries(incoming).filter(([, text]) => typeof text === "string" && text)), ...local }).slice(-PAYEES_KEPT)) : local;
  }
  // Over the cap, the incoming entries go first: the local ones include
  // whatever was marked here since that blob was written.
  if (name === HIDDEN || name === REMOVED_GIFTS) return Array.isArray(incoming) ? union(local, incoming.filter((hash) => typeof hash === "string")).slice(local.length).concat(local).slice(-PAYEES_KEPT) : local;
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
// `gifts` the given-gift store, `addressOf(secret)` the address a gift
// secret names here, and `courierOf(request)` the courier a request names.
// The gift store and the couriers list are the browser's, not a wallet's, so
// the blob takes only what this wallet owns (`encode`).
export function createAppData({ metadata, storage, gifts, addressOf, courierOf = null }) {
  const parse = (raw, fallback) => {
    try { return JSON.parse(raw) ?? fallback; } catch { return fallback; }
  };
  const emptyOf = (name) => (name === PAYEES || name === ENTRY_LABELS ? {} : []);
  // The request's own text says; the row's record of it is the fallback.
  const courierNamed = (row) => {
    if (courierOf) {
      try { return courierOf(row.request) ?? null; } catch {}
    }
    return typeof row.courier === "string" ? row.courier : null;
  };
  // `owned.funded`: the addresses this wallet's history paid; `owned.couriers`:
  // the couriers this wallet uses (its collection courier, its contacts', the
  // ones its payments named). The couriers its kept requests name count too:
  // a payment to a request made before the courier changed is delivered to
  // the courier that request named, and a restore collects there.
  // `carried`: gift rows from the wallet's app data the browser could not
  // store (`merge`), kept so writing the blob back does not lose them; one
  // whose gift is stored here carries the status the record could not be
  // advanced to, and the higher of the two is written, as a carried row:
  // never trimmed, since the blob is the only record of that status, until
  // the record here takes it and nothing is carried.
  const localKeys = (owned, carried) => {
    const keys = {};
    for (const name of APP_DATA_METADATA_KEYS) keys[name] = parse(metadata.getItem(name), emptyOf(name));
    keys[REQUESTS] = Array.isArray(keys[REQUESTS]) ? keys[REQUESTS].filter((row) => isObject(row) && !row.faucet) : [];
    const named = keys[REQUESTS].map(courierNamed).filter(Boolean);
    const used = parse(storage.getItem(COURIERS), []);
    // A courier a kept request names goes in even if this browser's list
    // lacks it (a blob from before requests' couriers were kept).
    keys[COURIERS] = [...new Set([...(Array.isArray(used) ? used.filter((url) => owned.couriers.has(url)) : []), ...named])];
    // A gift is this wallet's only if its history paid the gift's address.
    const held = new Set(gifts.list().map((gift) => gift.secret));
    const further = new Map(carried.filter((gift) => held.has(gift.secret)).map((gift) => [gift.secret, gift.status]));
    const stored = [];
    const promoted = [];
    for (const { id, ...gift } of gifts.list().filter((gift) => owned.funded.has(gift.address ?? addressOf(gift.secret)))) {
      if (STATUSES.indexOf(further.get(gift.secret)) > STATUSES.indexOf(gift.status)) promoted.push({ ...gift, status: further.get(gift.secret) });
      else stored.push(gift);
    }
    const removed = new Set(Array.isArray(keys[REMOVED_GIFTS]) ? keys[REMOVED_GIFTS] : []);
    const addressFor = (gift) => {
      try { return gift.address ?? addressOf(gift.secret); } catch { return null; }
    };
    keys[GIFTS] = stored;
    return { keys, carried: [...promoted, ...carried.filter((gift) => !held.has(gift.secret) && !removed.has(addressFor(gift)))] };
  };
  return {
    // A blob of only the carried gift rows, for `merge` to try again.
    carriedBlob: (carried) => JSON.stringify({ v: APP_DATA_VERSION, keys: { [GIFTS]: carried } }),
    // The blob for what is stored here that `owned` says is this wallet's,
    // with the gift rows `merge` could not store (`carried`); null where
    // those alone do not fit (`encodeAppData`).
    // `omitted`: as for `encodeAppData`. `landed`: the blob as it would be
    // once the carried rows are stored here, ordinary gift rows then.
    encode: (owned, carried = [], omitted = null, landed = false) => {
      const local = localKeys(owned, carried);
      if (landed) return encodeAppData({ ...local.keys, [GIFTS]: [...local.keys[GIFTS], ...local.carried] }, [], omitted);
      return encodeAppData(local.keys, local.carried, omitted);
    },
    // Put `raw`'s values back where the browser lacks them, as one
    // synchronous change under the wallet lock (`metadata.bind().transact`).
    // `changed`: whether anything changed; `unstored`: the gift rows the
    // gift store refused, for `encode` to carry, since the blob may hold the
    // only copy of a gift's secret, or whose further status it could not
    // write onto the record held here. A malformed row is skipped.
    merge(raw, view) {
      const incoming = decodeAppData(raw);
      let changed = false;
      for (const name of APP_DATA_METADATA_KEYS) {
        if (!(name in incoming)) continue;
        const local = parse(view.getItem(name), emptyOf(name));
        const next = mergeKey(name, Array.isArray(local) === Array.isArray(emptyOf(name)) ? local : emptyOf(name), incoming[name]);
        if (JSON.stringify(next) !== JSON.stringify(local)) { view.setItem(name, JSON.stringify(next)); changed = true; }
      }
      // The couriers the blob lists, and those its requests name: a blob
      // written before requests' couriers were kept can lack one, and the
      // wallet collects only at couriers on this list.
      const named = Array.isArray(incoming[REQUESTS]) ? incoming[REQUESTS].filter((row) => isObject(row) && typeof row.request === "string" && !row.faucet).map(courierNamed).filter(Boolean) : [];
      if (COURIERS in incoming || named.length) {
        const local = parse(storage.getItem(COURIERS), []);
        const next = mergeKey(COURIERS, Array.isArray(local) ? local : [], [...(Array.isArray(incoming[COURIERS]) ? incoming[COURIERS] : []), ...named]);
        if (JSON.stringify(next) !== JSON.stringify(local)) { storage.setItem(COURIERS, JSON.stringify(next)); changed = true; }
      }
      const unstored = [];
      if (Array.isArray(incoming[GIFTS])) {
        const local = new Map(gifts.list().map((gift) => [gift.secret, gift]));
        const held = new Set(local.keys());
        // Every removal either side knows, before the cap trims the list.
        const marked = parse(view.getItem(REMOVED_GIFTS), []);
        const removed = new Set([...(Array.isArray(marked) ? marked : []), ...(Array.isArray(incoming[REMOVED_GIFTS]) ? incoming[REMOVED_GIFTS] : [])]);
        for (const row of incoming[GIFTS]) {
          if (!isObject(row) || !SECRET.test(row.secret)) continue;
          // One held here moves on to the blob's status where that is
          // further along (claimed, say), never back. Best effort: the
          // record stays either way.
          const here = local.get(row.secret);
          if (here) {
            if (STATUSES.indexOf(row.status) > STATUSES.indexOf(here.status)) {
              try {
                gifts.advance(here.id, row.status);
                local.set(row.secret, { ...here, status: row.status });
                changed = true;
              } catch {
                unstored.push(row);
              }
            }
            continue;
          }
          if (held.has(row.secret)) continue;
          const { status, ...gift } = row;
          let address;
          try { address = gift.address ?? addressOf(gift.secret); } catch { continue; }
          if (removed.has(address)) continue;
          // The status in the record itself, in the one write: a second
          // write that failed would leave a claimed gift offered again.
          try { gifts.add(STATUSES.includes(status) ? { ...gift, status } : gift); } catch { unstored.push(row); continue; }
          held.add(gift.secret);
          changed = true;
        }
      }
      return { changed, unstored };
    },
  };
}
