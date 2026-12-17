// Giver-side gift links are cash. Never rewrite a shared array from a tab's
// cached Activity state: that can erase another tab's newly funded gift.
const LEGACY_KEY = "shielded_csv_gifts";
const PREFIX = "shielded_csv_given_gift:";
const SECRET = /^[0-9a-f]{32}$/;
const ID = /^[a-z0-9-]+$/;
const STATUSES = ["not_ready", "ready", "claimed"];
const TAKEN_BACK = ":taken_back";

// Legacy records need a stable identity before WASM has loaded. SHA-256 of
// this fixed-size, domain-tagged input keeps markers independent of array
// positions without leaving the cash secret in their keys. This is a UI
// storage identifier, not a protocol hash or credential.
const LEGACY_DOMAIN = "shielded_csv gift id:";
const SHA256_IV = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
const SHA256_K = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

function legacyId(secret) {
  // SECRET validation makes this ASCII input exactly 46 bytes, so its
  // SHA-256 padding and length fit a single 64-byte compression block.
  const input = new TextEncoder().encode(LEGACY_DOMAIN + secret);
  const words = new Uint32Array(64);
  for (let i = 0; i < input.length; i++) words[i >>> 2] |= input[i] << (24 - (i & 3) * 8);
  words[input.length >>> 2] |= 0x80 << (24 - (input.length & 3) * 8);
  words[15] = input.length * 8;
  const rotate = (word, count) => (word >>> count) | (word << (32 - count));
  for (let i = 16; i < 64; i++) {
    const x = words[i - 15], y = words[i - 2];
    const s0 = rotate(x, 7) ^ rotate(x, 18) ^ (x >>> 3);
    const s1 = rotate(y, 17) ^ rotate(y, 19) ^ (y >>> 10);
    words[i] = words[i - 16] + s0 + words[i - 7] + s1;
  }
  let [a, b, c, d, e, f, g, h] = SHA256_IV;
  for (let i = 0; i < 64; i++) {
    const s1 = rotate(e, 6) ^ rotate(e, 11) ^ rotate(e, 25);
    const choose = (e & f) ^ (~e & g);
    const t1 = (h + s1 + choose + SHA256_K[i] + words[i]) >>> 0;
    const s0 = rotate(a, 2) ^ rotate(a, 13) ^ rotate(a, 22);
    const majority = (a & b) ^ (a & c) ^ (b & c);
    const t2 = (s0 + majority) >>> 0;
    h = g; g = f; f = e; e = (d + t1) >>> 0;
    d = c; c = b; b = a; a = (t1 + t2) >>> 0;
  }
  return `legacy-${[a, b, c, d, e, f, g, h].map((word, i) => ((word + SHA256_IV[i]) >>> 0).toString(16).padStart(8, "0")).join("")}`;
}

export function createGivenGiftStore(storage) {
  const keyFor = (id) => {
    if (typeof id !== "string" || !ID.test(id)) throw new Error("Invalid gift record id");
    return `${PREFIX}${id}`;
  };
  const read = (key) => {
    try {
      return JSON.parse(storage.getItem(key));
    } catch {
      return null;
    }
  };

  return {
    list() {
      try {
        const all = new Map();
        // Read the old array without rewriting it. A gift with a removal
        // marker (`<id>:removed`) stays out of the list, whichever array or
        // record still holds it.
        const legacy = read(LEGACY_KEY);
        for (const gift of Array.isArray(legacy) ? legacy : []) {
          if (!SECRET.test(gift?.secret)) continue;
          const id = legacyId(gift.secret);
          const previous = all.get(id);
          const status = STATUSES.indexOf(gift.status) > STATUSES.indexOf(previous?.status) ? gift.status : previous?.status;
          all.set(id, { ...gift, id, ...(status ? { status } : {}) });
        }
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (!key?.startsWith(PREFIX) || !ID.test(key.slice(PREFIX.length))) continue;
          const gift = read(key);
          if (SECRET.test(gift?.secret)) {
            const id = key.slice(PREFIX.length);
            all.set(id, { ...gift, id });
          }
        }
        return [...all.values()].filter((gift) => !storage.getItem(`${keyFor(gift.id)}:removed`)).map((gift) => {
          // Independent status markers make advancement monotonic even when
          // two tabs finish status queries in the opposite order.
          let rank = STATUSES.indexOf(gift.status);
          for (let i = 0; i < STATUSES.length; i++) {
            if (storage.getItem(`${keyFor(gift.id)}:${STATUSES[i]}`)) rank = Math.max(rank, i);
          }
          // A record saved before records carried the address its secret
          // names on the network it was made on takes the one found for it
          // there since (`locate`).
          const located = typeof gift.address === "string" ? null : storage.getItem(`${keyFor(gift.id)}:address`);
          const found = located ? { ...gift, address: located } : gift;
          return rank < 0 ? found : { ...found, status: STATUSES[rank] };
        }).sort((a, b) => Date.parse(a.created) - Date.parse(b.created));
      } catch {
        return [];
      }
    },

    add(gift) {
      // Strict, synchronous save: the caller must not pay if this fails.
      if (!SECRET.test(gift.secret)) throw new Error("Invalid gift secret");
      // The public record id does not contain the cash secret, so the
      // markers kept beside the record never hold that secret.
      const id = crypto.randomUUID();
      storage.setItem(keyFor(id), JSON.stringify(gift));
      return { ...gift, id };
    },

    advance(id, status) {
      if (!STATUSES.includes(status)) return;
      // This never rewrites the gift record or another gift's secret. A
      // status for a gift that is not listed leaves only an invisible marker.
      storage.setItem(`${keyFor(id)}:${status}`, "1");
    },

    // The record `id`, saved without an address, is of a gift found made
    // on this network, at `address`: kept beside it, as a status is, and
    // never written into the record.
    locate(id, address) {
      if (typeof address !== "string" || !address) return;
      storage.setItem(`${keyFor(id)}:address`, address);
    },

    // A take-back of the gift `id` started in this browser, by the wallet
    // `by` names (`identity`, `instance`): kept beside the record, as a
    // status is, from before its claim starts until that claim settles, so
    // that the claim, resumed after a reload, still reads as a take-back for
    // that wallet alone. Never holds the gift's secret.
    markTakingBack(id, by) {
      storage.setItem(`${keyFor(id)}:taking_back`, JSON.stringify({ identity: by.identity, instance: by.instance ?? null }));
    },
    takingBack(id) {
      try {
        const by = read(`${keyFor(id)}:taking_back`);
        return typeof by?.identity === "string" ? { identity: by.identity, instance: typeof by.instance === "string" ? by.instance : null } : null;
      } catch {
        return null;
      }
    },
    settleTakingBack(id) {
      storage.removeItem(`${keyFor(id)}:taking_back`);
    },

    // The gift `id` was taken back by a wallet in this browser, its coins
    // returned as the coin `coin` (or none known): kept beside the record,
    // as a status is, so Activity tells a gift taken back from one received
    // and names the returned coin's row. Never holds the gift's secret.
    markTakenBack(id, coin) {
      storage.setItem(`${keyFor(id)}${TAKEN_BACK}`, typeof coin === "string" ? coin : "");
    },
    // `{ coin }` for a gift taken back here (`coin` null where none is
    // known), null for one that was not.
    takenBack(id) {
      try {
        const coin = storage.getItem(`${keyFor(id)}${TAKEN_BACK}`);
        return coin === null ? null : { coin: coin || null };
      } catch {
        return null;
      }
    },

    // The coins the gifts taken back here returned, read from the markers
    // alone (`markTakenBack`): a returned coin's row outlasts its gift's
    // record, which Activity stops listing once claimed 7 days ago.
    returnedCoins() {
      const coins = new Set();
      try {
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (!key?.startsWith(PREFIX) || !key.endsWith(TAKEN_BACK)) continue;
          if (!ID.test(key.slice(PREFIX.length, -TAKEN_BACK.length))) continue;
          const coin = storage.getItem(key);
          if (coin) coins.add(coin);
        }
      } catch {}
      return coins;
    },

    handlesStorageEvent(event) {
      return event.key === null || event.key === LEGACY_KEY || event.key?.startsWith(PREFIX);
    },
  };
}
