// The chat wallet's host inside Telegram (docs/telegram-wallet.md): what
// Delta Chat and the bridge give the chat app, built on Telegram's Mini App
// APIs and the relay bot, so the same app runs here unchanged where it can.
//
// - `globalThis.glassBridge`: the transport client-wallet.js drives. `relay`
//   posts a sealed message to the relay bot for a Telegram account
//   (`tg:<id>`); the bot's mailbox comes back as pushes, each with the
//   mailbox id as its serial, and handled ones are acknowledged so the bot
//   drops them. Wallet keys never go to the bot: they are taken off a relay
//   here and put back on a push from the contact list. `sendSync`/`onSync`
//   keep the wallet's sealed copies (wallet-sync.js) in CloudStorage.
// - `globalThis.webxdc`: the few host calls the screens make (`selfAddr`,
//   `sendToChat` as Telegram's share sheet).
// - Storage: the 12 words in SecureStorage (DeviceStorage where a client has
//   none), and the page's localStorage mirrored, encrypted under the words,
//   to DeviceStorage after every change and read back by `boot()` before the
//   app starts.
//
// Node calls are the page's own fetch: a Mini App has the network.

const tg = globalThis.Telegram?.WebApp;
const network = JSON.parse(document.getElementById("network").textContent);
const RELAY = String(network.relay || "").replace(/\/+$/, "");
const BOT_LINK = String(network.bot || "");
const user = tg?.initDataUnsafe?.user ?? null;
const ME = user ? `tg:${user.id}` : "";
// What a payment request names as the payee: the request format
// (crates/wallet/src/request.rs) takes only an e-mail-shaped address, so a
// Telegram account is `<id>@telegram.invalid`, which no mail system can
// deliver to. Relays to it go to `tg:<id>`.
const REQUEST_ADDR = user ? `${user.id}@telegram.invalid` : "";
const addrOf = (to) => String(to || "").replace(/^(\d+)@telegram\.invalid$/, "tg:$1");
const NAME = user ? [user.first_name, user.last_name].filter(Boolean).join(" ") : "";

const WORDS_KEY = "glass_words";
const LOCAL_KEY = "glass_local";
const SYNC_INDEX = "sync_index";
const POLL_MS = 4000;
const MIRROR_MS = 2000;
const utf8 = new TextEncoder();

// Telegram's storages take callbacks; these are promises.
function stored(store, method, ...args) {
  return new Promise((resolve, reject) => {
    if (!store || typeof store[method] !== "function") return reject(new Error(`no ${method}`));
    try {
      store[method](...args, (err, value) => (err ? reject(new Error(String(err))) : resolve(value)));
    } catch (e) {
      reject(e);
    }
  });
}
const cloud = (method, ...args) => stored(tg?.CloudStorage, method, ...args);
const device = (method, ...args) => stored(tg?.DeviceStorage, method, ...args);
const secure = (method, ...args) => stored(tg?.SecureStorage, method, ...args);

const toBase64 = (bytes) => {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
};
const fromBase64 = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));

// ---- The words and the device mirror -------------------------------------

let words = "";
// Set once the wallet is being deleted: nothing more is written anywhere.
let forgotten = false;
// Set while this device's wallet is not the account's (another wallet holds
// it, or this one was deleted on another device): the bot's mailbox is the
// account's wallet's to read, so it is left alone.
let aside = false;
let deviceKey = null;
let lastMirror = null;

async function keyFor(text) {
  const base = await crypto.subtle.importKey("raw", utf8.encode(text.trim().toLowerCase().split(/\s+/).join(" ")), "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: utf8.encode("shielded-wallet device"), info: utf8.encode("shielded-wallet device v1") },
    base,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}

async function readWords() {
  try {
    const value = await secure("getItem", WORDS_KEY);
    if (value) return value;
  } catch {}
  try {
    const value = await device("getItem", WORDS_KEY);
    if (value) return value;
  } catch {}
  return "";
}

// The wallet made, restored or opened here: its words kept on the device.
async function walletStored(mnemonic) {
  if (!mnemonic || mnemonic === words) return;
  words = mnemonic;
  deviceKey = await keyFor(words);
  try {
    await secure("setItem", WORDS_KEY, words);
  } catch {
    await device("setItem", WORDS_KEY, words).catch(() => {});
  }
  lastMirror = null;
  await mirror();
}

function snapshotLocal() {
  const all = {};
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (key?.startsWith("glass_")) all[key] = localStorage.getItem(key);
  }
  return JSON.stringify(all);
}

// The page's storage, sealed, into DeviceStorage when it changed.
async function mirror() {
  if (!deviceKey || forgotten) return;
  const plain = snapshotLocal();
  if (plain === lastMirror) return;
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, deviceKey, utf8.encode(plain)));
  const box = new Uint8Array(12 + sealed.length);
  box.set(nonce);
  box.set(sealed, 12);
  await device("setItem", LOCAL_KEY, toBase64(box));
  lastMirror = plain;
}

// Before the app starts: the words, then the page's storage as the mirror
// last held it (the client may have cleared the page's own).
async function restoreMirror() {
  words = await readWords();
  if (!words) return;
  deviceKey = await keyFor(words);
  const value = await device("getItem", LOCAL_KEY).catch(() => null);
  if (!value) return;
  try {
    const bytes = fromBase64(value);
    const plain = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, deviceKey, bytes.slice(12)));
    const all = JSON.parse(plain);
    for (const [key, item] of Object.entries(all)) if (typeof item === "string") localStorage.setItem(key, item);
    lastMirror = snapshotLocal();
  } catch {}
}

// ---- The relay bot ---------------------------------------------------------

async function relayCall(method, path, body) {
  if (!RELAY) throw new Error("This build names no relay bot");
  const res = await fetch(`${RELAY}${path}`, {
    method,
    headers: { "content-type": "application/json", "x-telegram-init-data": tg?.initData || "" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) throw new Error(text || `relay bot answered ${res.status}`);
  return text ? JSON.parse(text) : null;
}

const pushListeners = new Set();
const earlyPushes = [];
const delivered = new Set();

function contactKey(addr) {
  try {
    return JSON.parse(localStorage.getItem("glass_chat_contacts") || "{}")[addr]?.key || null;
  } catch {
    return null;
  }
}

function deliverPush(push, serial) {
  if (!pushListeners.size) return void earlyPushes.push([push, serial]);
  for (const listener of pushListeners) {
    try {
      listener(push, serial);
    } catch {}
  }
}

// The mailbox, oldest first: each message once per session, with the
// sender's wallet key back on it from the contact list.
async function fetchInbox() {
  if (forgotten || aside) return;
  const answer = await relayCall("GET", "/inbox");
  for (const item of answer?.items ?? []) {
    if (delivered.has(item.id)) continue;
    delivered.add(item.id);
    const push = { ...(item.payload ?? {}), from: item.from, name: item.name };
    if (typeof push.box === "string" && !push.from_key) {
      const key = contactKey(item.from);
      if (key) push.from_key = key;
    }
    deliverPush(push, item.id);
  }
  await ackHandled().catch(() => {});
}

// Messages the wallet has staged and handled: those at or below its replay
// cursor and no longer in its queue. The bot drops them.
async function ackHandled() {
  const seen = Number(localStorage.getItem("glass_push_seen")) || 0;
  let staged = [];
  try {
    staged = JSON.parse(localStorage.getItem("glass_chat_pending_pushes") || "[]").map((item) => item.serial);
  } catch {}
  const open = new Set(staged);
  const done = [...delivered].filter((id) => id <= seen && !open.has(id));
  if (!done.length) return;
  await relayCall("POST", "/ack", { ids: done });
  for (const id of done) delivered.delete(id);
}

export function onPush(listener) {
  pushListeners.add(listener);
  for (const [push, serial] of earlyPushes.splice(0)) {
    try {
      listener(push, serial);
    } catch {}
  }
  return () => pushListeners.delete(listener);
}

export async function call(name, args = {}) {
  switch (name) {
    case "me":
      return { addr: ME, name: NAME, bridge: BOT_LINK };
    case "ping":
      return true;
    case "relay": {
      // The bot is told whom to reach, and nothing about wallets.
      const { kind, box, eph } = args.payload ?? {};
      const payload = { kind };
      if (typeof box === "string") payload.box = box;
      if (typeof eph === "string") payload.eph = eph;
      await relayCall("POST", "/relay", { to: addrOf(args.to), payload });
      return true;
    }
    case "pick":
      // The wallet's one-time key for the hello, so the bot sends it at the
      // pick (a public key of no wallet's: not a wallet key).
      await relayCall("POST", "/pick", typeof args.eph === "string" ? { eph: args.eph } : {});
      return true;
    case "invite": {
      const { link } = await relayCall("POST", "/invite", {});
      shareLink(link, "Try my Shielded Wallet in Telegram (test coins only). Tap the link and create your wallet: I'll be in your contacts. It works for a week.");
      return link;
    }
    case "scan":
      return scanQr();
    case "share":
      shareLink(String(args.link || ""), String(args.text || ""));
      return true;
    default:
      throw new Error(`${name} is not part of the Telegram wallet`);
  }
}

// ---- The wallet's copies in CloudStorage ----------------------------------
//
// `sync_index`: `[{ id, k, n }]`, oldest first, each entry's JSON split over
// `sync_<id>_<i>` (4000 characters each). `k` is the entry's kind: `claim`,
// `snap`, or `gone` (a wallet deleted, sealed under its words, so a device
// still holding it learns of it). The last few of each are kept; older ones
// are removed. The kind goes with each entry to the wallet module, which
// cannot open another wallet's entries but can tell their claims apart.

const syncListeners = new Set();
const earlySync = [];
const seenSync = new Set();
const syncedListeners = new Set();
let synced = false;
const KEEP = { claim: 4, snap: 3, gone: 3 };
const KINDS = Object.keys(KEEP);
// A wallet's own entries make the cloud hold a wallet; `gone` markers alone
// do not, so a deleted wallet's account starts again at Create.
const holdsWallet = (index) => index.some((e) => e.k !== "gone");

async function readIndex() {
  const raw = await cloud("getItem", SYNC_INDEX).catch(() => "");
  try {
    const list = JSON.parse(raw || "[]");
    return Array.isArray(list) ? list : [];
  } catch {
    return [];
  }
}

async function readEntry(entry) {
  const keys = Array.from({ length: entry.n }, (_, i) => `sync_${entry.id}_${i}`);
  const values = await cloud("getItems", keys);
  return JSON.parse(keys.map((k) => values?.[k] ?? "").join(""));
}

function setSynced() {
  if (synced) return;
  synced = true;
  for (const listener of syncedListeners) {
    try {
      listener();
    } catch {}
  }
}

function deliverSync(payload, serial) {
  if (!syncListeners.size) return void earlySync.push([payload, serial]);
  for (const listener of syncListeners) {
    try {
      listener(payload, serial);
    } catch {}
  }
}

async function pollSync() {
  if (forgotten) return;
  const index = await readIndex();
  if (holdsWallet(index)) setSynced();
  for (const entry of index) {
    if (seenSync.has(entry.id)) continue;
    seenSync.add(entry.id);
    try {
      deliverSync({ ...(await readEntry(entry)), k: entry.k }, seenSync.size);
    } catch {}
  }
}

let syncWrites = Promise.resolve();

export function sendSync(payload, kind = "snap") {
  syncWrites = syncWrites.then(async () => {
    if (forgotten) return;
    const { id, n } = await writeParts(payload);
    await writeIndexed(id, KINDS.includes(kind) ? kind : "snap", n);
    if (kind !== "gone") setSynced();
  }).catch(() => {});
  return syncWrites;
}

// One entry's parts written to `sync_<id>_<i>`, then named in the index,
// which keeps the last few of each kind.
async function writeParts(payload) {
  const id = Array.from(crypto.getRandomValues(new Uint8Array(6)), (b) => b.toString(36).padStart(2, "0")).join("").slice(0, 10);
  const text = JSON.stringify(payload);
  const parts = [];
  for (let i = 0; i < text.length; i += 4000) parts.push(text.slice(i, i + 4000));
  for (let i = 0; i < parts.length; i++) await cloud("setItem", `sync_${id}_${i}`, parts[i]);
  seenSync.add(id);
  return { id, n: parts.length };
}

async function writeIndexed(id, k, n) {
  // Read again just before writing, so another device's entry is kept.
  const index = [...(await readIndex()), { id, k, n }];
  const keep = new Set();
  for (const kind of KINDS) for (const e of index.filter((e) => e.k === kind).slice(-KEEP[kind])) keep.add(e.id);
  const dropped = index.filter((e) => !keep.has(e.id));
  await cloud("setItem", SYNC_INDEX, JSON.stringify(index.filter((e) => keep.has(e.id))));
  const stale = dropped.flatMap((e) => Array.from({ length: e.n }, (_, i) => `sync_${e.id}_${i}`));
  if (stale.length) await cloud("removeItems", stale).catch(() => {});
}

// While this device's wallet is not the account's: the mailbox is left to
// the wallet that is (and taken up again when this one takes the account).
function standAside(on) {
  aside = !!on;
  if (!aside) fetchInbox().catch(() => {});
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

export function walletSynced() {
  return synced;
}

export function onSynced(listener) {
  syncedListeners.add(listener);
  return () => syncedListeners.delete(listener);
}

// ---- Deleting the wallet ----------------------------------------------------
//
// Everything this account's wallet left with Telegram and the relay bot: the
// copies in CloudStorage, the mirror and the words on this device, and the
// messages waiting in the bot's mailbox. The page's own storage is the wallet
// module's to clear. `gone`, sealed under the words, is left in the cloud in
// the copies' place, so another device still holding the wallet learns it
// was deleted; earlier `gone` markers stay too.
//
// `local`: a wallet that is not the account's (another holds it, or it was
// deleted on another device) goes from this device only; the cloud and the
// mailbox are the account's wallet's.
async function forgetWallet({ local = false, gone = null } = {}) {
  forgotten = true;
  await syncWrites;
  deviceKey = null;
  words = "";
  lastMirror = null;
  if (local) {
    for (const key of [LOCAL_KEY, WORDS_KEY]) await device("removeItem", key).catch(() => {});
    await secure("removeItem", WORDS_KEY).catch(() => {});
    return;
  }
  try {
    const items = (await relayCall("GET", "/inbox"))?.items ?? [];
    if (items.length) await relayCall("POST", "/ack", { ids: items.map((item) => item.id) });
  } catch {}
  // Every copy's parts and the index: by listing the keys, and by the index
  // too (a client without getKeys still names every part there).
  const listed = await cloud("getKeys").catch(() => []);
  const index = await readIndex();
  const partsOf = (e) => Array.from({ length: e.n }, (_, i) => `sync_${e.id}_${i}`);
  const markers = index.filter((e) => e.k === "gone");
  const kept = new Set(markers.flatMap(partsOf));
  const ours = [...new Set([...(Array.isArray(listed) ? listed : []), ...index.flatMap(partsOf), SYNC_INDEX])].filter(
    (key) => (key === SYNC_INDEX || key.startsWith("sync_")) && !kept.has(key),
  );
  await cloud("removeItems", ours);
  if (markers.length) await cloud("setItem", SYNC_INDEX, JSON.stringify(markers)).catch(() => {});
  if (gone) {
    try {
      const { id, n } = await writeParts(gone);
      await writeIndexed(id, "gone", n);
    } catch {}
  }
  for (const key of [LOCAL_KEY, WORDS_KEY]) await device("removeItem", key).catch(() => {});
  await secure("removeItem", WORDS_KEY).catch(() => {});
  synced = false;
  seenSync.clear();
}

// ---- Start ------------------------------------------------------------------

let replay = null;

export function replayed() {
  return replay ?? Promise.resolve();
}

// Before the app's modules load: the device's storage back in place, the
// cloud copies and the mailbox read once.
export async function boot() {
  tg?.ready?.();
  tg?.expand?.();
  await restoreMirror().catch(() => {});
  replay = Promise.all([pollSync().catch(() => {}), fetchInbox().catch(() => {})]).then(() => {});
  setInterval(() => mirror().catch(() => {}), MIRROR_MS);
  const poll = () => {
    if (document.visibilityState === "hidden") return;
    fetchInbox().catch(() => {});
    pollSync().catch(() => {});
  };
  setInterval(poll, POLL_MS);
  document.addEventListener?.("visibilitychange", () => {
    if (document.visibilityState === "visible") poll();
    else mirror().catch(() => {});
  });
}

// Telegram's QR scanner (Bot API 6.4): the first text read, or "" when the
// popup is closed without one.
function scanQr() {
  return new Promise((resolve, reject) => {
    if (typeof tg?.showScanQrPopup !== "function") return reject(new Error("This Telegram app cannot scan codes: paste the request instead"));
    let done = false;
    const finish = (text) => {
      if (done) return;
      done = true;
      tg.offEvent?.("scanQrPopupClosed", closed);
      resolve(text);
    };
    const closed = () => finish("");
    tg.onEvent?.("scanQrPopupClosed", closed);
    tg.showScanQrPopup({ text: "A payment request or a contact link" }, (text) => {
      finish(String(text || ""));
      return true;
    });
  });
}

// Telegram's share sheet: a link and a line, into a chat the user picks.
function shareLink(link, text) {
  const url = `https://t.me/share/url?url=${encodeURIComponent(link)}&text=${encodeURIComponent(text)}`;
  if (tg?.openTelegramLink) tg.openTelegramLink(url);
  else globalThis.open?.(url, "_blank");
}

// The share sheet stands in for "send to a chat": text only.
function shareText(text) {
  shareLink(BOT_LINK, text);
}

globalThis.webxdc = {
  selfAddr: ME,
  selfName: NAME,
  sendUpdateInterval: 1000,
  // CloudStorage holds about 4 MB per user; a copy takes a few slots.
  sendUpdateMaxSize: 1024 * 1024,
  sendUpdate() {},
  setUpdateListener() {
    return Promise.resolve();
  },
  sendToChat(message) {
    if (message?.file) return Promise.reject(new Error("The Telegram wallet keeps its backup in Telegram's cloud by itself"));
    shareText(String(message?.text ?? ""));
    return Promise.resolve();
  },
  importFiles() {
    return Promise.resolve([]);
  },
};

globalThis.glassBridge = {
  call,
  onPush,
  me: () => ME,
  myName: () => NAME,
  chatAddress: () => REQUEST_ADDR,
  // Requests name no invite link: the relay bot reaches a Telegram account
  // by its id alone.
  bridgeInvite: () => "",
  identify: async () => {},
  walletElsewhere: () => false,
  onElsewhere: () => () => {},
  sendSync,
  onSync,
  walletSynced,
  onSynced,
  replayed,
  walletStored,
  forgetWallet,
  standAside,
  // What a `t.me/<bot>?startapp=` link opened the Mini App with.
  startParam: () => String(tg?.initDataUnsafe?.start_param || ""),
  // The mailbox holds only messages not handled yet, whoever handled the
  // rest: a device taking over goes by the handled list alone.
  mailbox: true,
  telegram: true,
};
