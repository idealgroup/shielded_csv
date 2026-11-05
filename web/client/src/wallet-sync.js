// The chat wallet's state kept in its own update stream (docs/chat-wallet.md,
// "One wallet on several devices"): pure pieces, with no wallet and no
// host, so they can be tested alone. client-wallet.js drives them.
//
// Two kinds of entry (three in Telegram), each sealed under a key derived
// from the wallet's 12 words and posted as a webxdc update
// `{ sync: { v, z, box } }`:
//
// - a claim `{ t: "claim", dev, at }`: the device `dev` takes the wallet
//   over. The highest claim, by `at` then `dev`, holds it; a claim names
//   itself `at:dev`;
// - a snapshot `{ t: "snap", dev, claim, seq, keyfile, local, handover? }`:
//   the wallet's keyfile (hex, as localStorage keeps it) and the app's own
//   state beside it, written under `claim`, numbered `seq` one past the
//   highest seen. A holder that sees a newer claim writes a last snapshot
//   with `handover` naming it, so the device taking over starts from it;
// - a marker `{ t: "gone", dev, at }` (Telegram): the wallet was deleted, its
//   copies removed and this left in their place, so a device still holding
//   it learns of it. A claim made after it (the same words restored) outranks
//   it.
//
// The stream goes to every member of the chat, the bridge included: the
// bridge's account keeps these updates as it keeps any, and cannot open
// them without the words.

const SALT = "shielded-wallet sync";
const INFO = "shielded-wallet sync v1";

const utf8 = new TextEncoder();

export function normalizeWords(words) {
  return String(words || "").trim().toLowerCase().split(/\s+/).filter(Boolean).join(" ");
}

// AES-GCM-256 under HKDF-SHA256 of the words. The words carry 128 bits of
// entropy, so a slow password hash buys nothing here.
export async function syncKey(words) {
  const normalized = normalizeWords(words);
  if (!normalized) throw new Error("The 12 words are needed");
  const base = await crypto.subtle.importKey("raw", utf8.encode(normalized), "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: utf8.encode(SALT), info: utf8.encode(INFO) },
    base,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}

function toBase64(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

function fromBase64(text) {
  return Uint8Array.from(atob(text), (c) => c.charCodeAt(0));
}

async function through(stream, bytes) {
  const out = new Blob([bytes]).stream().pipeThrough(stream);
  return new Uint8Array(await new Response(out).arrayBuffer());
}

const canZip = typeof CompressionStream === "function" && typeof DecompressionStream === "function";

// `{ v: 1, z, box }`: box = nonce (12) ‖ AES-GCM ciphertext, base64; `z`
// when the plaintext was gzipped first (snapshots are mostly hex).
export async function sealSync(key, entry) {
  let plain = utf8.encode(JSON.stringify(entry));
  const z = canZip ? 1 : 0;
  if (z) plain = await through(new CompressionStream("gzip"), plain);
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, key, plain));
  const box = new Uint8Array(12 + sealed.length);
  box.set(nonce);
  box.set(sealed, 12);
  return { v: 1, z, box: toBase64(box) };
}

// The entry, or a rejection: other words, another wallet, a damaged box.
export async function openSync(key, payload) {
  if (payload?.v !== 1 || typeof payload.box !== "string") throw new Error("not a sync entry");
  const bytes = fromBase64(payload.box);
  let plain = new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, key, bytes.slice(12)));
  if (payload.z) {
    if (!canZip) throw new Error("This app cannot unpack the wallet's copy");
    plain = await through(new DecompressionStream("gzip"), plain);
  }
  const entry = JSON.parse(new TextDecoder().decode(plain));
  if (!entry || !["claim", "snap", "gone"].includes(entry.t) || typeof entry.dev !== "string") throw new Error("not a sync entry");
  return entry;
}

export function claimId(claim) {
  return claim ? `${claim.at}:${claim.dev}` : null;
}

function outranks(a, b) {
  if (!b) return true;
  if (a.at !== b.at) return a.at > b.at;
  return a.dev > b.dev;
}

// The claim that holds the wallet, of those in `entries`.
export function winnerOf(entries) {
  let top = null;
  for (const e of entries) if (e.t === "claim" && Number.isFinite(e.at) && outranks(e, top)) top = e;
  return top;
}

// The newest state of the wallet: under the highest claim that has one,
// its own snapshots first (by seq), else a handover to it. A snapshot
// written under an older claim after a newer one was made is a fork and is
// passed over; with no claims at all, the highest seq.
export function latestState(entries) {
  const snaps = entries.filter((e) => e.t === "snap" && Number.isFinite(e.seq) && typeof e.keyfile === "string");
  const claims = entries.filter((e) => e.t === "claim" && Number.isFinite(e.at)).sort((a, b) => (outranks(a, b) ? -1 : 1));
  const best = (list) => list.reduce((top, s) => (!top || s.seq > top.seq || (s.seq === top.seq && s.handover && !top.handover) ? s : top), null);
  for (const claim of claims) {
    const id = claimId(claim);
    const own = best(snaps.filter((s) => s.claim === id));
    const handed = best(snaps.filter((s) => s.handover === id));
    if (own && (!handed || own.seq >= handed.seq)) return own;
    if (handed) return handed;
  }
  return best(snaps);
}

// A short, stable name for a bridge push, so a device taking over skips
// what the other device handled. cyrb53 over the push's JSON (its key order
// is the update's, the same on every device).
export function pushDigest(push) {
  const text = JSON.stringify(push);
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i);
    h1 = Math.imul(h1 ^ c, 2654435761);
    h2 = Math.imul(h2 ^ c, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (4294967296 * (2097151 & h2) + (h1 >>> 0)).toString(36);
}

// Telegram: why this device's wallet is not the account's any more, or null.
// `items` is the cloud's entries in the order they were written, each
// `{ entry, kind }`: `entry` as opened under this wallet's words (null when
// it does not open, being another wallet's) and `kind` as the index names it.
// - "deleted": this wallet's `gone` marker, with no claim of its own made
//   after it;
// - "other": the last claim written is another wallet's (it was opened, or
//   made, on this account after this one).
export function displacedBy(items) {
  const own = items.map((item) => item.entry).filter(Boolean);
  const goneAt = Math.max(0, ...own.filter((e) => e.t === "gone").map((e) => Number(e.at) || 0));
  const claimAt = Math.max(0, ...own.filter((e) => e.t === "claim").map((e) => Number(e.at) || 0));
  if (goneAt && claimAt <= goneAt) return "deleted";
  const claims = items.filter((item) => (item.entry ? item.entry.t === "claim" : item.kind === "claim"));
  if (claims.length && !claims.at(-1).entry) return "other";
  return null;
}
