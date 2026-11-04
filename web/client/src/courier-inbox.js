// Contacts outside Telegram and the chat bridge, through the node's courier
// (docs/wallet-contacts.md): the pure pieces, with no wallet, so they can be
// tested alone. client-wallet.js drives them.
//
// - A wallet's inbox: one courier mailbox an hour, named
//   SHA-256("glass inbox " ‖ secret ‖ ":" ‖ hour), `hour` being Unix time in
//   whole hours. The secret goes only to the wallet's contacts, in its card,
//   so only they can find the inbox, and the courier cannot tell one hour's
//   mailbox of a wallet from the next. An hour's mailbox takes the courier's
//   64 entries; its entries expire with the courier's lifetime (a week).
// - An inbox message: `{ v: 1, box }` as JSON, `box` sealed between the two
//   wallets' messaging keys as the relay seals (client-wallet.js, `seal`),
//   its kind inside. No key, no kind outside: the reader tries the box under
//   each contact's key.
// - A contact link: `<wallet page>#contact=<secret>.<key>[.<name>]&via=<courier>[&tg=<bot>]`,
//   the secret 32 random bytes and the key the inviter's messaging key (both
//   base64url), the name and the inviter's courier URI-encoded, and the
//   Telegram wallet's bot, whose Mini App opens it too (`telegramLink`:
//   `https://t.me/<bot>?startapp=c<secret><key><name, base64url>`, the
//   courier left out: the Telegram wallet's is the one named). Whoever opens it posts its own card,
//   sealed to that key, inside `{ v: 1, from_key, box }` sealed again under
//   SHA-256("glass contact link key " ‖ secret), into the link's mailbox
//   SHA-256("glass contact link " ‖ secret). The inviter reads the mailbox
//   while the link lives (a week) and answers into the newcomer's inbox. The
//   fragment never reaches a server.

const utf8 = new TextEncoder();
export const HOUR_MS = 60 * 60 * 1000;
export const LINK_MS = 7 * 24 * HOUR_MS;

export function hourOf(ms) {
  return Math.floor(ms / HOUR_MS);
}

async function sha256Hex(text) {
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", utf8.encode(text)));
  return [...digest].map((b) => b.toString(16).padStart(2, "0")).join("");
}

export function inboxMailbox(secret, hour) {
  return sha256Hex(`glass inbox ${secret}:${hour}`);
}

export function linkMailbox(secret) {
  return sha256Hex(`glass contact link ${secret}`);
}

async function linkKey(secret) {
  const raw = await crypto.subtle.digest("SHA-256", utf8.encode(`glass contact link key ${secret}`));
  return crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]);
}

const toB64url = (bytes) => btoa(String.fromCharCode(...bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
const fromB64url = (text) => Uint8Array.from(atob(text.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((text.length + 3) % 4)), (c) => c.charCodeAt(0));
const hexOf = (bytes) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
const bytesOf = (hex) => Uint8Array.from(hex.match(/../g) ?? [], (h) => parseInt(h, 16));

export function newSecret() {
  return toB64url(crypto.getRandomValues(new Uint8Array(32)));
}

export function contactLink(base, { secret, key, name, courier = null, bot = null }) {
  const tail = name ? `.${encodeURIComponent(name).replace(/\./g, "%2E")}` : "";
  const via = courier ? `&via=${encodeURIComponent(courier)}` : "";
  const tg = bot && /^[A-Za-z0-9_]{3,64}$/.test(bot) ? `&tg=${bot}` : "";
  return `${String(base).replace(/#.*$/, "")}#contact=${secret}.${toB64url(bytesOf(key))}${tail}${via}${tg}`;
}

// The same link as Telegram opens it in the bot's Mini App, or null when
// the link names no bot. `startapp` takes 512 of [A-Za-z0-9_-].
export function telegramLink(link) {
  if (!link?.bot) return null;
  return `https://t.me/${link.bot}?startapp=c${link.secret}${toB64url(bytesOf(link.key))}${toB64url(utf8.encode(link.name || ""))}`;
}

// A contact link from a Mini App's start parameter, as `readContactLink`
// reads it, or null.
export function linkFromStart(param) {
  const match = /^c([A-Za-z0-9_-]{43})([A-Za-z0-9_-]{43})([A-Za-z0-9_-]*)$/.exec(String(param || ""));
  if (!match) return null;
  let name = "";
  try {
    name = new TextDecoder().decode(fromB64url(match[3])).slice(0, 64);
  } catch {}
  return `#contact=${match[1]}.${match[2]}${name ? `.${encodeURIComponent(name).replace(/\./g, "%2E")}` : ""}`;
}

// `{ secret, key, name, courier }` of a contact link (the whole URL, or what
// follows its `#`), or null for anything else. `courier` is null when the
// link names none (the reader's own is then the one to use).
export function readContactLink(text) {
  const value = String(text || "");
  const match = /(?:^|[#&\s])contact=([A-Za-z0-9_-]{43})\.([A-Za-z0-9_-]{43})(?:\.([^\s&#]*))?/.exec(value);
  if (!match) return null;
  try {
    const key = fromB64url(match[2]);
    if (key.length !== 32) return null;
    let name = "";
    let courier = null;
    try {
      name = decodeURIComponent(match[3] || "").slice(0, 64);
    } catch {}
    const tg = /[#&]tg=([A-Za-z0-9_]{3,64})/.exec(value);
    try {
      const via = /[#&]via=([^\s&#]+)/.exec(value);
      const url = via ? new URL(decodeURIComponent(via[1])) : null;
      if (url && (url.protocol === "https:" || url.protocol === "http:")) courier = url.href.replace(/\/+$/, "");
    } catch {}
    return { secret: match[1], key: hexOf(key), name, courier, bot: tg ? tg[1] : null };
  } catch {
    return null;
  }
}

async function sealUnder(key, value) {
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, key, utf8.encode(JSON.stringify(value))));
  const out = new Uint8Array(12 + sealed.length);
  out.set(nonce);
  out.set(sealed, 12);
  return out;
}

export async function sealIntro(secret, value) {
  return sealUnder(await linkKey(secret), value);
}

export async function openIntro(secret, bytes) {
  const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, await linkKey(secret), bytes.slice(12));
  return JSON.parse(new TextDecoder().decode(plain));
}

export function inboxMessage(box) {
  return utf8.encode(JSON.stringify({ v: 1, box }));
}

// The box of an inbox message, or null.
export function readInboxMessage(bytes) {
  try {
    const message = JSON.parse(new TextDecoder().decode(bytes));
    return message?.v === 1 && typeof message.box === "string" ? message.box : null;
  } catch {
    return null;
  }
}

// The courier's mailbox API (crates/node/src/courier.rs): POST a body, GET
// the list `{ entries: [{ id, size, posted_at }] }`, GET an entry's body.
export async function post(courier, mailbox, body) {
  const res = await fetch(`${courier}/${mailbox}`, { method: "POST", headers: { "Content-Type": "application/octet-stream" }, body });
  if (res.status === 507) throw new Error("Their inbox is full this hour: try again in a while");
  if (!res.ok) throw new Error(`The courier refused the message (${res.status})`);
}

export async function list(courier, mailbox) {
  const res = await fetch(`${courier}/${mailbox}`, { signal: AbortSignal.timeout(10000) });
  if (!res.ok) throw new Error(`The courier answered ${res.status}`);
  const { entries = [] } = await res.json();
  return entries.filter((e) => typeof e?.id === "string");
}

export async function fetchEntry(courier, mailbox, id) {
  const res = await fetch(`${courier}/${mailbox}/${id}`, { signal: AbortSignal.timeout(10000) });
  if (!res.ok) throw new Error(`The courier answered ${res.status}`);
  return new Uint8Array(await res.arrayBuffer());
}
