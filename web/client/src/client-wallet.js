// The browser wallet over the Glass Coins wasm package (client/pkg, built
// from the glass-wallet-wasm crate). The surface
// is the one the app already speaks — a Lightning-shaped API — mapped onto
// Glass Coins:
//
// - an "invoice" is a payment request (`tscsv1…`, see docs/protocol.md) on a
//   fresh address, naming this wallet's courier from network.json (which
//   index.html carries inline);
// - paying it publishes a coin to that address; once the background cycle
//   sees the payment on the ledger and ratchets on it, `deliver` hands the
//   coin proof to the courier the request named (or downloads it), and the
//   recipient's cycle pulls its addresses' mailboxes from its courier and
//   credits what verifies;
// - the keyfile (the whole wallet, mnemonic included) is kept by the wasm
//   wallet itself, in localStorage.
//
// Calls into the wasm wallet are serialised: it is single-threaded and a
// second call while one is in flight would fail. Across tabs, each call
// holds a Web Lock and starts from the keyfile the last call in any tab
// saved, so tabs share one wallet and none saves over another's payment.
//
// Importing this module starts loading the wasm, so it compiles while the
// page renders.

import init, { GlassWallet } from "../pkg/glass_wallet.js";
import { qrPng } from "./qr-png.js";
import wasmUrl from "../pkg/glass_wallet_bg.wasm";
import { DEMO_STARTING_BALANCE } from "./demo.js";
import { parseRequest as readRequest, withChat, withReply } from "../../xdc/bech32m.mjs";

const network = JSON.parse(document.getElementById("network").textContent);
// The bridge variant of the mini-app (`BRIDGE`, a build-time define; see
// docs/chat-wallet.md, "Bridge variant"): this same wallet inside a webxdc
// app, its node calls proxied and its messages relayed by a stateless bridge
// bot through `web/xdc-bridge/bridge-transport.js`, loaded before this
// module and found at `globalThis.glassBridge`.
const bridge = BRIDGE ? globalThis.glassBridge : null;
const HRP = { main: "scsv", test: "tscsv", local: "rscsv" }[network.chain] ?? "rscsv";
// The courier this wallet's requests name: the network's by default, one
// the user set, or none (`null`), when payers hand proofs over by file.
// Kept as `{ courier }`; every courier set is kept too, since a payment to
// a request issued earlier is delivered to the courier that request named.
const COURIER_KEY = "glass_courier";
const COURIERS_KEY = "glass_couriers";
const DEFAULT_COURIER = network.courier ?? null;
try {
  const chosen = JSON.parse(localStorage.getItem(COURIER_KEY));
  if (chosen && "courier" in chosen) network.courier = chosen.courier;
} catch {}

function couriersUsed() {
  let used = [];
  try {
    used = JSON.parse(localStorage.getItem(COURIERS_KEY)) ?? [];
  } catch {}
  return [...new Set([network.courier, DEFAULT_COURIER, ...used].filter(Boolean))];
}
// Over the bridge every call is a round trip through the chat relay, so the
// cycle runs seldom, and only while the app is on screen.
const BACKGROUND_MS = BRIDGE ? 20000 : 4000;
// Where the wasm wallet keeps its keyfile (`KEYFILE_KEY` in crates/wallet-wasm).
const KEYFILE_KEY = "glass_wallet_keyfile";
// Per tab (sessionStorage): two tabs taking from one shared list could hand
// out one address twice. The list an older version kept for all tabs goes.
const NEXT_REQUEST_KEY = "glass_next_request";
localStorage.removeItem(NEXT_REQUEST_KEY);

let wallet = null;
let ready = null;
let queue = Promise.resolve();
let backgroundTimer = null;
let backgroundRun = 0;
// A payment just made being chased to its hand-over (bridge variant), so
// the background tick stays out of the way meanwhile.
let chasing = null;
const eventSubscribers = new Set();

function isLocalDebugOrigin() {
  const host = globalThis.location?.hostname || "";
  return host === "localhost" || host === "127.0.0.1" || host === "::1";
}

if (isLocalDebugOrigin()) {
  globalThis.debugWallet = () => wallet;
}

function emitWalletEvent(event) {
  for (const subscriber of eventSubscribers) {
    try {
      subscriber(event);
    } catch {}
  }
}

// The keyfile the last wallet call in any tab saved, kept in IndexedDB
// with a count of saves (`seq`): a tab can read another's localStorage
// write late, but an IndexedDB read sees every transaction committed
// before it. The count is in localStorage too (`SEQ_KEY`), so a keyfile the
// wasm saved there in a call that never finished (its tab closed) is told
// from one another tab has moved on from.
const SEQ_KEY = "glass_keyfile_seq";
const shared = new Promise((resolve, reject) => {
  const open = indexedDB.open("glass-wallet", 1);
  open.onupgradeneeded = () => open.result.createObjectStore("keyfile");
  open.onsuccess = () => resolve(open.result);
  open.onerror = () => reject(open.error);
});
shared.catch(() => {});

function sharedKeyfile(write) {
  return shared.then(
    (db) =>
      new Promise((resolve, reject) => {
        const tx = db.transaction("keyfile", write ? "readwrite" : "readonly");
        const store = tx.objectStore("keyfile");
        const req = write ? store.put(write, "latest") : store.get("latest");
        tx.oncomplete = () => resolve(req.result);
        tx.onerror = () => reject(tx.error);
      }),
  );
}

// The keyfile this tab's wallet was opened from or last saved.
let loaded = null;

// Run `fn` holding the wallet's lock, on the latest keyfile: when another
// tab has saved since, the wallet is opened again from what it saved first.
function locked(fn) {
  const body = async () => {
    const latest = await sharedKeyfile().catch(() => undefined);
    let seq = Number(localStorage.getItem(SEQ_KEY)) || 0;
    if (latest && latest.hex !== localStorage.getItem(KEYFILE_KEY)) {
      if (latest.seq > seq) {
        // Another tab saved since this one's localStorage last heard.
        localStorage.setItem(KEYFILE_KEY, latest.hex);
        localStorage.setItem(SEQ_KEY, String((seq = latest.seq)));
      } else {
        // Saved here by a call that did not get to share it: still the newest.
        seq = Math.max(seq, latest.seq) + 1;
        localStorage.setItem(SEQ_KEY, String(seq));
        const hex = localStorage.getItem(KEYFILE_KEY);
        if (hex !== null) await sharedKeyfile({ hex, seq }).catch(() => {});
      }
    }
    const before = localStorage.getItem(KEYFILE_KEY);
    if (wallet && before !== loaded) {
      const previous = wallet;
      load(await GlassWallet.open(network));
      previous.free();
      emitWalletEvent({ type: "wallet_reloaded" });
    }
    loaded = before;
    try {
      return await fn();
    } finally {
      const now = localStorage.getItem(KEYFILE_KEY);
      loaded = now;
      // A wallet cleared and not made again is not shared: it would leave
      // the other tabs nothing to open.
      if (now !== null && (now !== before || !latest)) {
        // Counted in localStorage first: should the share fail, the next
        // call finds this keyfile the newer one and shares it then.
        if (now !== before) localStorage.setItem(SEQ_KEY, String((seq += 1)));
        await sharedKeyfile({ hex: now, seq }).catch(() => {});
      }
    }
  };
  return navigator.locks ? navigator.locks.request("glass-wallet", body) : body();
}

// Another tab saved the wallet: show what it did.
addEventListener("storage", (event) => {
  if (event.key === KEYFILE_KEY && wallet) emitWalletEvent({ type: "wallet_changed" });
});

async function ensureReady() {
  if (!ready) {
    // In the webxdc sandbox the page has no origin to speak of: the wasm is
    // fetched by its relative path.
    ready = init({ module_or_path: BRIDGE ? wasmUrl : new URL(wasmUrl, location.origin) }).catch((err) => {
      ready = null;
      throw err;
    });
  }
  await ready;
}

// Run `fn` after every earlier wallet call has finished, holding the lock.
function serialized(fn) {
  const call = () => locked(fn);
  const run = queue.then(call, call);
  queue = run.catch(() => {});
  return run;
}

function requireWallet() {
  if (!wallet) {
    throw new Error("Wallet is locked");
  }
  return wallet;
}

// Whether this browser holds a wallet, known without the wasm.
function hasStoredWallet() {
  try {
    return localStorage.getItem(KEYFILE_KEY) !== null;
  } catch {
    return false;
  }
}

// The backup words of the stored wallet, read from its keyfile.
async function storedMnemonic() {
  await ensureReady();
  return GlassWallet.stored_mnemonic() || "";
}

function load(instance) {
  wallet = instance;
  if (BRIDGE) {
    drainPushes();
    settleProofs().catch(() => {});
  }
  wallet.set_clock(() => Math.floor(Date.now() / 1000));
  // Listeners fire inside a wallet call; defer so subscribers can call back
  // into the wallet.
  wallet.subscribe((event) => setTimeout(() => forwardEvent(event), 0));
}

function attach(instance) {
  load(instance);
  startBackground();
}

function forwardEvent(event) {
  if (event.type === "balance_update") {
    emitWalletEvent({
      type: "balance_update",
      available: Number(event.balance),
      owned: Number(event.balance),
      incoming: 0,
    });
  } else if (event.type === "coin_received") {
    emitWalletEvent({
      type: "transfer_claimed",
      transfer_id: String(event.transfer?.id ?? ""),
      balance_sats: Number(event.transfer?.amount ?? 0),
    });
  } else if (event.type === "payment_confirmed") {
    emitWalletEvent({ type: "payment_confirmed", transfer_id: String(event.transfer?.id ?? "") });
  } else if (event.type === "payment_delivered") {
    emitWalletEvent({ type: "payment_delivered", transfer_id: String(event.transfer?.id ?? "") });
  }
}

// The tabs shown cycle; a hidden one only when no tab has for a while
// (`CYCLED_KEY`, when one last did), so the others follow its saves through
// the keyfile and a hidden tab's slowed timers do not hold payments up.
// (A lock held for as long as a tab is open would do it too, but WebKit
// then never finishes reloading that tab.)
const CYCLED_KEY = "glass_cycled_at";

function startBackground() {
  stopBackground();
  const run = backgroundRun;
  // One cycle at a time, the next scheduled only once this one has finished:
  // a slow courier then delays the cycle instead of piling calls up in the
  // queue ahead of the user's own.
  const tick = async () => {
    const last = Number(localStorage.getItem(CYCLED_KEY)) || 0;
    if (!chasing && (document.visibilityState === "visible" || (!BRIDGE && Date.now() - last > 3 * BACKGROUND_MS))) {
      await cycle().catch(() => {});
      localStorage.setItem(CYCLED_KEY, String(Date.now()));
    }
    if (run === backgroundRun) backgroundTimer = setTimeout(tick, BACKGROUND_MS);
  };
  tick();
  emitWalletEvent({ type: "stream_connected" });
}

function stopBackground() {
  backgroundRun += 1;
  if (backgroundTimer) clearTimeout(backgroundTimer);
  backgroundTimer = null;
}

// One background cycle, in the spec's payment-flow order: ratchet on a
// publication that landed, move the ledger state up, hand confirmed payments'
// proofs to their couriers, and credit what this wallet's courier holds.
// Nothing moves while a publication awaits its ratchet. A failed delivery is
// not retried; the history shows it. A payment with no courier is the user's
// to hand on, from its history row (`shareProof`): a download from here
// would need no tap, which browsers block, and it would count as delivered
// whether or not the file was saved.
async function cycle() {
  const w = requireWallet();
  // A wallet installed between steps saves to the same storage: each step
  // checks `w` is still the wallet, so an old cycle stops instead of saving
  // over it.
  const step = (fn) =>
    serialized(() => {
      if (wallet !== w) throw new Error("Wallet was replaced");
      return fn();
    });
  // Coins a payment made whose publishing failed before it signed a sigil
  // (the vRPC or the publisher out of reach): publish them now, as that
  // payment meant to.
  if (!(await step(() => w.ratchet_pending())) && (await step(() => w.history())).some((t) => t.direction === "sent" && t.status === "pending")) {
    await step(() => w.publish()).catch(() => {});
  }
  if (await step(() => w.ratchet_pending())) {
    // A payment whose publisher never confirmed taking it (its answer was
    // lost): the same sigil is sent again, which a publisher that has it
    // answers with its receipt.
    if (!(await step(() => w.holds_receipt()))) await step(() => w.publish()).catch(() => {});
    await step(() => w.ratchet());
  }
  if (await step(() => w.ratchet_pending())) {
    // Tell the payees, once the publisher's receipt is in hand.
    await step(() => w.announce());
    return;
  }
  // Confirmed payments' proofs come from the saved wallet alone, so they are
  // delivered even when the ledger state cannot move up.
  await step(() => w.update_ledger_state()).catch(() => {});
  const history = await step(() => w.history());
  for (const t of history.filter((t) => t.direction === "sent" && t.status === "confirmed" && t.courier)) {
    try {
      await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
    } catch {
      if (wallet !== w) return;
      emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
    }
  }
  if (BRIDGE) {
    // A confirmed payment to a request that named no courier but a chat
    // address: its proof goes to the payee's wallet through the bridge,
    // sealed, then the payment is marked delivered.
    for (const t of history.filter((t) => t.direction === "sent" && t.status === "confirmed" && !t.courier)) {
      const request = paidRequests()[String(t.id)];
      const to = request ? safeRead(request) : null;
      if (!to?.chat) continue;
      try {
        const proof = await step(() => w.coin_proof(BigInt(t.id)));
        await relay(to.chat, to.reply, "proof", { proof, amount: Number(t.amount) }, to.key);
        await step(() => w.deliver(BigInt(t.id), "download"));
        emitWalletEvent({ type: "payment_delivered", transfer_id: String(t.id) });
      } catch {
        if (wallet !== w) return;
      }
    }
  }
  if (BRIDGE) await settleProofs();
  const couriers = couriersUsed();
  if (couriers.length) {
    const announced = await step(() => w.incoming().length);
    // One step, so no request is issued while another courier is set.
    await step(async () => {
      try {
        for (const courier of couriers) {
          w.set_courier(courier);
          await w.receive().catch(() => {});
        }
      } finally {
        w.set_courier(network.courier ?? undefined);
      }
    });
    if ((await step(() => w.incoming().length)) !== announced) emitWalletEvent({ type: "incoming_announced" });
  }
}

// Save a coin proof as a file the payer hands the payee, who receives it.
function downloadProof(id, proof) {
  const url = URL.createObjectURL(new Blob([proof], { type: "text/plain" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = `glass-coin-proof-${id}.txt`;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

const PROOF_PLACEHOLDER_SIZE = 200 * 1024;

// Share a transfer's coin proof as a file, or save it where files cannot be
// shared. A payment whose courier has the proof shares a ~200 KB placeholder
// (recursive proofs are stubs); one with no courier shares its real proof,
// `proof` (fetched ahead with `coinProof`), and counts as delivered once it
// is shared or saved. The file is made synchronously: share() must run within
// the tap, before any await, or Safari refuses it.
const PROOF_PLACEHOLDER_HEADER = "Shielded CSV coin proof for transfer ";

async function shareProof(id, proof = null) {
  const note = `${PROOF_PLACEHOLDER_HEADER}${id}\nPlaceholder: recursive proofs are stubs, so this file proves nothing.\n`;
  const content = proof ?? note.padEnd(PROOF_PLACEHOLDER_SIZE, ".");
  const file = new File([content], `glass-coin-proof-${id}.txt`, { type: "text/plain" });
  if (!navigator.canShare?.({ files: [file] })) {
    downloadProof(id, file);
  } else {
    try {
      await navigator.share({ files: [file] });
    } catch (e) {
      if (e.name === "AbortError") return;
      downloadProof(id, file);
    }
  }
  if (proof) await serialized(() => requireWallet().deliver(BigInt(id), "download"));
}

async function openStored() {
  await ensureReady();
  return serialized(async () => {
    attach(await GlassWallet.open(network));
    await issueAhead(wallet);
  });
}

async function createFresh() {
  // Clearing the keyfile would lose its balance: a stored wallet is replaced
  // only by a saved file (`restoreKeyfile`), or by a new one when this app
  // cannot read it.
  if (hasStoredWallet() && !storedUnreadable) throw new Error("This browser holds a wallet already");
  await ensureReady();
  return serialized(async () => {
    // Again under the lock, which may have brought another tab's wallet in.
    if (hasStoredWallet() && !storedUnreadable) throw new Error("This browser holds a wallet already");
    // Cleared inside the queue: an old wallet's step still in flight cannot
    // save its keyfile back after the clear.
    GlassWallet.clear_keyfile();
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    const created = await GlassWallet.create(network);
    attach(created.wallet);
    // Demo bootstrap: there is no bridge yet, so a new wallet starts funded.
    if (DEMO_STARTING_BALANCE > 0) await wallet.mint(BigInt(DEMO_STARTING_BALANCE));
    await issueAhead(wallet);
    return created;
  });
}

// Unlock: the stored wallet when its words match, else a fresh wallet from
// the given words. Only the keys derive from the words — an account's
// balance lives in its keyfile, so this restores an unused account.
async function initialize(mnemonic) {
  const stored = await storedMnemonic();
  const words = (mnemonic || stored).trim();
  if (!words) {
    throw new Error("mnemonic is required");
  }
  if (stored && words === stored) {
    await openStored();
    return { mnemonic: words };
  }
  throw new Error("Words alone can't restore a balance yet: use the wallet file");
}

// Restore a wallet from its saved file (`saveKeyfile`), replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background. The words alone cannot restore a balance; the file can.
async function restoreKeyfile(file) {
  crumb("reading the wallet file");
  return restoreKeyfileBytes(new Uint8Array(await file.arrayBuffer()));
}

// The keyfile's bytes become this app's wallet. Bytes, not a Blob: in
// Delta Chat Desktop's app window, wrapping the decrypted backup in a Blob
// to read it back killed the window's process (the breadcrumbs ended at
// "backup decrypted"; with the bytes passed on directly, the restore holds).
async function restoreKeyfileBytes(bytes) {
  crumb("loading the wallet");
  await ensureReady();
  return serialized(async () => {
    crumb("importing the keyfile");
    GlassWallet.import_keyfile(bytes);
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    crumb("opening the wallet");
    attach(await GlassWallet.open(network));
    crumb("issuing a request");
    await issueAhead(wallet);
    crumb("wallet open");
  });
}

// Where a restore got to, written to storage before each step: a host that
// kills the page mid-way (a renderer crash shows nothing) leaves the last
// step behind, and the next open says so. `done` once the wallet is drawn.
const STOP_KEY = "glass_last_stop";
function crumb(step) {
  try {
    localStorage.setItem(STOP_KEY, step);
  } catch {}
}
function lastStop() {
  try {
    const step = localStorage.getItem(STOP_KEY);
    localStorage.removeItem(STOP_KEY);
    return step && step !== "done" ? step : null;
  } catch {
    return null;
  }
}

// The wallet as a file to keep somewhere safe: the share sheet where the
// device has one (Files, a password manager, …), else a download. Anyone
// with the file can spend the wallet.
async function saveKeyfile() {
  const bytes = await serialized(() => requireWallet().export_keyfile());
  const file = new File([bytes], `shielded-csv-wallet-${new Date().toISOString().slice(0, 10)}.wallet`, {
    type: "application/octet-stream",
  });
  if (navigator.canShare?.({ files: [file] })) {
    try {
      return await navigator.share({ files: [file] });
    } catch (e) {
      if (e.name === "AbortError") return;
    }
  }
  const url = URL.createObjectURL(file);
  const link = document.createElement("a");
  link.href = url;
  link.download = file.name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// Why a wallet is not created here: this app message's stream shows one
// at work already, so it lives on another device of this profile (an
// app's storage is per device), or in storage this device lost.
const ELSEWHERE = "This wallet is on another device. Use it there, or restore it here from its backup and 12 words.";

function walletElsewhere() {
  return !!(BRIDGE && !hasStoredWallet() && bridge?.walletElsewhere?.());
}

function onWalletElsewhere(listener) {
  return (BRIDGE && bridge?.onElsewhere?.(listener)) || (() => {});
}

async function createWallet() {
  await ensureReady();
  if (walletElsewhere()) throw new Error(ELSEWHERE);
  try {
    const created = await createFresh();
    return { mnemonic: created.mnemonic };
  } catch (e) {
    // Another tab made this browser's wallet first: this one opens it.
    if (!hasStoredWallet() || storedUnreadable) throw e;
    await openStored();
    return { mnemonic: await storedMnemonic() };
  }
}

// A stored keyfile in a format this app cannot read (an older one): it holds
// nothing this app can spend, so a new wallet may replace it.
let storedUnreadable = false;

function storedIsUnreadable() {
  return storedUnreadable;
}

async function unlockStored() {
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
  try {
    await openStored();
  } catch (err) {
    if (/keyfile is not a valid wallet/.test(String(err?.message || err))) {
      storedUnreadable = true;
      throw new Error("This wallet was saved by an older version of the app and can't be opened");
    }
    throw err;
  }
  return { unlocked: true };
}

async function getBalance() {
  const available = await serialized(() => Number(requireWallet().balance()));
  return { available, owned: available, incoming: 0 };
}

async function getHistory(limit = 20) {
  const { history, receipt, incoming } = await serialized(() => {
    const w = requireWallet();
    return { history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming() };
  });
  // Announced by their payers once preconfirmed; not in the balance until
  // their proofs arrive.
  const announced = incoming.reverse().map((i) => ({
    id: `incoming-${i.coin}`,
    direction: "INCOMING",
    amount: Number(i.amount),
    status: "PRECONFIRMED",
    type: "TRANSFER",
    created: new Date(Number(i.timestamp) * 1000).toISOString(),
    memo: "Preconfirmed",
    recipient: null,
  }));
  const transfers = history.map((t) => {
    const incoming = t.direction === "received";
    // Bridge variant: whom a sent payment is for, by the request it paid,
    // and whether its proof has reached them; whom a received one is from,
    // by the address it landed on (`given`).
    const paid = BRIDGE && !incoming ? safeRead(paidRequests()[String(t.id)]) : null;
    const payer = BRIDGE && incoming ? (given()[t.counterparty] ?? null) : null;
    return {
      id: String(t.id),
      direction: incoming ? "INCOMING" : "OUTGOING",
      amount: Number(t.amount),
      status: ["confirmed", "delivered", "delivery_failed"].includes(t.status) ? "COMPLETED" : "PENDING",
      handed: incoming || ["delivered", "delivery_failed"].includes(t.status),
      payee: paid?.chat ? (chatContacts()[paid.chat]?.name ?? null) : null,
      payer,
      courier: t.courier ?? null,
      counterparty: t.counterparty,
      // The key the sigil finalising a sent payment exposes: public, on
      // chain, and how the explorer finds this wallet's own sigils.
      nullifier: t.nullifier ?? null,
      type: "TRANSFER",
      created: t.timestamp ? new Date(Number(t.timestamp) * 1000).toISOString() : null,
      memo: t.status === "delivery_failed"
        ? "Not delivered"
        : t.status === "confirmed" && !t.courier && !incoming
          ? "Share the proof"
          : t.status === "published" && receipt
            ? "Preconfirmed"
            : null,
      recipient: null,
    };
  });
  return { transfers: [...announced, ...transfers].slice(0, limit) };
}

// Payment requests issued ahead, for this network: a few are kept in this
// tab's storage, so the Request screen shows one at once, even before the wasm has
// loaded, and a new amount or message takes another at once even while the
// wallet's queue is busy. Their addresses are issued and saved in the keyfile
// like any other, so payments to them are received.
const AHEAD = 3;

function issued() {
  try {
    const { request, requests = [request], courier, chain } = JSON.parse(sessionStorage.getItem(NEXT_REQUEST_KEY));
    if (courier === network.courier && chain === network.chain) return requests.filter(Boolean);
  } catch {}
  return [];
}

function keepIssued(requests) {
  if (!requests.length) return sessionStorage.removeItem(NEXT_REQUEST_KEY);
  sessionStorage.setItem(NEXT_REQUEST_KEY, JSON.stringify({ requests, courier: network.courier, chain: network.chain }));
}

function issuedRequest() {
  return issued()[0] ?? null;
}

async function issueRequest(w) {
  // Under the courier set now, should it have changed while this waited.
  const request = stamped(w, withCourier(await w.new_request(undefined, undefined)));
  keepIssued([...issued(), request]);
}

// Bridge variant: every request this wallet issues names its owner's chat
// address (record 11) and the bridge that reaches them (record 9), so the
// payer's wallet can relay the proof, and is signed by the messaging key
// (records 13 and 15) after its terms are set, so a bridge cannot alter it.
// Elsewhere, the request as it is.
function stamped(w, request) {
  if (!BRIDGE) return request;
  try {
    let out = request;
    const me = bridge.me();
    const invite = bridge.bridgeInvite();
    if (me) out = withChat(out, me);
    if (invite) out = withReply(out, invite);
    return w ? w.sign_request(out) : out;
  } catch {
    return request;
  }
}

// `parseRequest` from the JS codec, with the signing key: null for what it
// cannot read.
function safeRead(request) {
  try {
    const read = readRequest(String(request || "").trim(), HRP);
    let key = null;
    try {
      key = GlassWallet.verify_request(network, request) ?? null;
    } catch {}
    return { ...read, key };
  } catch {
    return null;
  }
}

// Issue requests ahead until there are `AHEAD`, inside a wallet call (as the
// wallet opens, before the background cycle's calls queue up).
async function issueAhead(w) {
  for (let n = issued().length; n < AHEAD; n++) await issueRequest(w);
}

// Issue requests ahead, in the wallet's queue, until there are `AHEAD`.
function topUpIssued() {
  for (let n = issued().length; n < AHEAD; n++) {
    serialized(() => (issued().length < AHEAD ? issueRequest(requireWallet()) : undefined)).catch(() => {});
  }
}

// A request issued ahead, handed out once; another is issued behind it.
// `null` when none is stored yet: `createLightningInvoice` makes one then.
function takeIssuedRequest() {
  const [request = null, ...rest] = issued();
  keepIssued(rest);
  topUpIssued();
  return request;
}

// A payment request on a fresh diversified address, as an "invoice".
async function createLightningInvoice({ amount_sats = 0 } = {}) {
  const request = await serialized(() => {
    const w = requireWallet();
    return w.new_request(undefined, undefined).then((r) => stamped(w, withCourier(r)));
  });
  return {
    id: request,
    encoded_invoice: request,
    amount_sats,
  };
}

// The courier new requests name (`null`: none), the network's own, and
// every courier chosen in this browser.
function courier() {
  return { current: network.courier ?? null, standard: DEFAULT_COURIER, known: couriersUsed() };
}

// Whether `url` answers as a courier: it lists an empty mailbox.
async function checkCourier(url) {
  const res = await fetch(`${url.replace(/\/+$/, "")}/${"0".repeat(64)}`, { signal: AbortSignal.timeout(5000) });
  if (!res.ok || !Array.isArray((await res.json()).entries)) throw new Error("That address does not answer as a courier");
}

// `request` naming the current courier (or none), on the same address.
// Static, so it never waits behind the wallet's calls.
function withCourier(request) {
  return GlassWallet.with_courier(network, request, network.courier ?? undefined);
}

// Name `url` as the courier new requests name, or none (`null`), and
// remember it. The request issued ahead is rewritten to name it at once,
// on the same address; the wallet itself takes it up in its queue, behind
// whatever the background cycle is doing.
function setCourier(url) {
  const chosen = url ? url.replace(/\/+$/, "") : null;
  network.courier = chosen;
  localStorage.setItem(COURIER_KEY, JSON.stringify({ courier: chosen }));
  if (chosen) localStorage.setItem(COURIERS_KEY, JSON.stringify(couriersUsed()));
  try {
    const { request, requests = [request], chain } = JSON.parse(sessionStorage.getItem(NEXT_REQUEST_KEY));
    if (chain === network.chain) keepIssued(requests.filter(Boolean).map(withCourier));
  } catch {
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
  }
  serialized(() => requireWallet().set_courier(chosen ?? undefined)).catch(() => {});
}

// A payment request for `amount` (none: any amount), with an optional note the payer sees, on
// a fresh address of its own: a payment to that address answers it. The
// request issued ahead takes them at once when there is one.
function createRequest(amount, memo) {
  const ahead = takeIssuedRequest();
  // Signed again once its terms are set (the wallet, when open, is not
  // waited for: an unsigned request is still a request).
  if (ahead) return Promise.resolve(stamped(wallet, GlassWallet.with_terms(network, ahead, amount ? BigInt(amount) : undefined, memo || undefined)));
  return serialized(async () => {
    const w = requireWallet();
    return stamped(w, withCourier(await w.new_request(amount ? BigInt(amount) : undefined, memo || undefined)));
  });
}

// `{ address, courier, amount, memo }` of a request, or a bare address;
// throws for anything else.
// Tell the payees of the pending payment, once the publisher's receipt is
// in hand. The app calls it after a send has shown, since it waits in the
// wallet queue for the courier; the background cycle tries again.
function announce() {
  return serialized(() => requireWallet().announce()).catch(() => {});
}

// Outside the wallet queue: a pasted request is read at once, not after the
// background cycle's network calls.
async function parseRequest(request) {
  return GlassWallet.parse_request(network, String(request || "").trim());
}

async function payLightningInvoice({ invoice, amount_sats } = {}) {
  if (!invoice) {
    throw new Error("invoice is required");
  }
  const amount = Number(amount_sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) {
    throw new Error("amount_sats is required");
  }
  // Published at once; the background cycle ratchets and delivers the proof
  // — to the request's courier, else as a download — once it is on the ledger.
  const to = String(invoice).trim();
  const request = await parseRequest(to);
  const payment = await serialized(() =>
    requireWallet().pay([{ to, amount, download: !request.courier }], 0),
  );
  const id = String(payment.ids[0]);
  rememberPaid({ [id]: to });
  if (BRIDGE) chase(id);
  return { id, transfer_id: id, status: "PENDING" };
}

// A sent payment's proof reaches the payee's wallet only once the ledger
// holds the publication and a cycle has ratcheted on it and relayed the
// proof; the background cycle comes every 20 s, and only while the app is
// open. So a payment just made is chased: a cycle now and every few
// seconds, until it is handed over (or two minutes pass), so sliding and
// looking on for a moment is enough. A payment left behind is handed over
// by the first cycle of the next open.
function chase(id) {
  if (chasing) return chasing;
  chasing = (async () => {
    const until = Date.now() + 120000;
    while (Date.now() < until) {
      await cycle().catch(() => {});
      localStorage.setItem(CYCLED_KEY, String(Date.now()));
      const t = (await serialized(() => requireWallet().history()).catch(() => []))
        .find((t) => String(t.id) === id);
      if (!t || ["delivered", "delivery_failed"].includes(t.status)) return;
      await new Promise((resolve) => setTimeout(resolve, 3000));
    }
  })().finally(() => {
    chasing = null;
  });
  return chasing;
}

// Bridge variant: the request each sent payment paid, by payment id, so the
// cycle can relay its proof to the chat address the request named.
const PAID_REQUESTS_KEY = "glass_paid_requests";

function paidRequests() {
  try {
    return JSON.parse(localStorage.getItem(PAID_REQUESTS_KEY)) ?? {};
  } catch {
    return {};
  }
}

function rememberPaid(byId) {
  if (!BRIDGE) return;
  const all = { ...paidRequests(), ...byId };
  try {
    localStorage.setItem(PAID_REQUESTS_KEY, JSON.stringify(all));
  } catch {}
  // A request from the inbox, once paid, leaves it.
  const paid = new Set(Object.values(byId));
  const left = chatInbox().filter((e) => !paid.has(e.request));
  if (left.length !== chatInbox().length) keepInbox(left);
}

// How many payments the wallet has sent: more after a failed send than
// before it means the payment was made and only its publication is
// unconfirmed (a coin received meanwhile does not count).
async function transferCount() {
  return serialized(() => requireWallet().history().filter((t) => t.direction === "sent").length);
}

// Pay several requests on one sigil: `[{ to, amount }]`. Returns the
// payments' ids, in order.
async function payMany(recipients) {
  const items = await Promise.all(
    recipients.map(async ({ to, amount }) => {
      const request = await parseRequest(to);
      return { to: String(to).trim(), amount: Number(amount), download: !request.courier };
    }),
  );
  const payment = await serialized(() => requireWallet().pay(items, 0));
  const ids = payment.ids.map(String);
  rememberPaid(Object.fromEntries(ids.map((id, i) => [id, items[i]?.to])));
  return ids;
}

async function getSparkAddress() {
  return serialized(() => requireWallet().address());
}

function setTransferMeta() {}

function subscribeEvents(listener) {
  if (typeof listener !== "function") return () => {};
  eventSubscribers.add(listener);
  return () => {
    eventSubscribers.delete(listener);
  };
}

// Beyond the app's surface: the pieces a Glass Coins wallet has that
// Lightning does not.
function exportKeyfile() {
  return serialized(() => requireWallet().export_keyfile());
}

// A confirmed payment's coin proof, handed back for the user to pass on.
// A sent payment's coin proof as text, without marking it delivered.
function coinProof(paymentId) {
  return serialized(() => requireWallet().coin_proof(BigInt(paymentId)));
}

function receive(handoff) {
  return serialized(() => requireWallet().receive(String(handoff || "").trim()));
}

// Credit the coin a payer's proof file carries. A shared placeholder carries
// none: that coin arrives through the courier.
async function importProof(file) {
  const text = await file.text();
  if (text.startsWith(PROOF_PLACEHOLDER_HEADER)) return { placeholder: true };
  return receive(text);
}

function mint(amount) {
  return serialized(() => requireWallet().mint(BigInt(amount)));
}

// The chat wallet's surface. In the bot variant (web/xdc/client-wallet-xdc.js)
// the owner's bot is paired with other bots and keeps the requests they
// sent. In the bridge variant (`BRIDGE`) this wallet keeps them itself:
// contacts are cards forwarded to the bridge, requests and proofs arrive
// sealed through it. The browser wallet has none of this; the app shows it
// only in the mini-app.

// Contacts: `{ [addr]: { name, key, bridge } }`, from cards the owner
// forwarded to the bridge, which pushes `{ contact }`. The key is trusted
// on first use (the card came through the humans' own encrypted chat).
const CHAT_CONTACTS_KEY = "glass_chat_contacts";
// The inbox: `[{ id, from, name, amount, memo, request, trusted }]`,
// requests other wallets relayed or the owner forwarded, newest last.
const CHAT_INBOX_KEY = "glass_chat_inbox";
// Proofs relayed to this wallet that are not credited yet: `[{ id, from,
// name, proof, error, tries }]`. A proof can arrive before its coin's
// publication has landed, or while the node is out of reach, and the wallet
// then refuses it for now; it is kept and tried again at every background
// cycle and at open, so a payment is never lost for arriving early. The
// last refusal's words are kept for the owner to see.
const CHAT_PROOFS_KEY = "glass_chat_proofs";

function pendingProofs() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_PROOFS_KEY)) || [];
  } catch {
    return [];
  }
}

function keepProofs(list) {
  localStorage.setItem(CHAT_PROOFS_KEY, JSON.stringify(list));
  emitWalletEvent({ type: "proofs_changed" });
}

async function takeProof(proof, from, name) {
  const text = String(proof || "").trim();
  if (!text) return;
  const list = pendingProofs();
  if (list.some((p) => p.proof === text)) return;
  keepProofs([...list, { id: `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`, from, name, proof: text, error: "", tries: 0 }]);
  await settleProofs();
}

let settling = false;

// Credit what can be credited now. A proof the wallet already holds the coin
// of is done; any other refusal is kept with its words and tried again later.
async function settleProofs() {
  if (settling || !wallet) return;
  settling = true;
  try {
    for (const entry of pendingProofs()) {
      try {
        await receive(entry.proof);
        keepProofs(pendingProofs().filter((p) => p.id !== entry.id));
        // They paid by a spare or an answer; a new spare goes back to them.
        const payer = chatContacts()[entry.from];
        if (payer?.key) sendOwnCard(entry.from, payer).catch(() => {});
      } catch (e) {
        const error = String(e?.message || e);
        if (/already/i.test(error)) {
          keepProofs(pendingProofs().filter((p) => p.id !== entry.id));
          continue;
        }
        keepProofs(pendingProofs().map((p) => (p.id === entry.id ? { ...p, error, tries: p.tries + 1 } : p)));
      }
    }
  } finally {
    settling = false;
  }
}

// The last bridge push handled, by status-update serial: updates replay
// when the app opens, and a proof or an ask is acted on once.
const PUSH_SEEN_KEY = "glass_push_seen";

function chatContacts() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_CONTACTS_KEY)) ?? {};
  } catch {
    return {};
  }
}

function keepContacts(all) {
  try {
    localStorage.setItem(CHAT_CONTACTS_KEY, JSON.stringify(all));
  } catch {}
}

function chatInbox() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_INBOX_KEY)) ?? [];
  } catch {
    return [];
  }
}

function keepInbox(list) {
  try {
    localStorage.setItem(CHAT_INBOX_KEY, JSON.stringify(list.slice(-50)));
  } catch {}
}

// `[{ id, name }]`, the id being the contact's chat address.
function contacts() {
  if (!BRIDGE) return [];
  return Object.entries(chatContacts())
    .map(([addr, c]) => ({ id: addr, name: c.name || addr, key: c.key ?? null, bridge: c.bridge ?? null }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

// In the shape the UI's banners take: `from` is the sender's name.
function inbox() {
  if (!BRIDGE) return [];
  return chatInbox().map((e) => ({ id: e.id, from: e.name || e.from || "", amount: e.amount, memo: e.memo, request: e.request, untrusted: !e.trusted, created: e.created ?? null }));
}

function invite() {
  return "";
}

async function declineRequest(id) {
  if (BRIDGE) keepInbox(chatInbox().filter((e) => e.id !== String(id)));
  return null;
}

// The contact card the owner shares into a chat: this wallet's name,
// address and messaging key with its bridge's invite, as the bridge's
// `card` call would mint it. Minted here from what the bridge's first push
// told us, so Add contact needs no round trip through the bridge (seconds,
// on a phone, with nothing to show meanwhile); the bridge mints it only
// while no push has reached us.
//
// The card is a line to forward: name, address, and a signed any-amount
// request, which carries the rest (the bridge's invite as `reply`, the
// address as `chat`, the messaging key) so nothing is written twice. Above
// it, what to do with it, and the bridge's invite for a reader with no
// wallet yet. The same text parsed by the bridge's `parse_card`.
const CARD_PREFIX = "Shielded Wallet contact:";
const CARD_FILE = "shielded-wallet-card.png";

function cardLine(name, addr, pay) {
  return `${CARD_PREFIX} ${name} <${addr}> ${pay}`;
}

function cardNote(link) {
  return `Forward this message to your Shielded Wallet to add me as a contact. No wallet yet? Tap ${link}: a Shielded Wallet chat appears with the wallet in it, and me in its contacts.`;
}

async function contactCard() {
  if (!BRIDGE) throw new Error("Only the chat wallet has contact cards");
  const key = await serialized(() => requireWallet().message_pubkey());
  const addr = bridge.me();
  const invite = bridge.bridgeInvite();
  // With a spare request in it, so its reader can pay us while this app
  // is closed; the card is minted again after each share, so each reader
  // gets their own.
  // As a picture: the card line in a QR, the note as its caption. A
  // forwarded picture is read by the bridge; a text card still is too.
  let card;
  if (addr && invite) {
    const line = cardLine(bridge.myName() || addr, addr, await freshRequest());
    if (globalThis.fakeBridge) globalThis.fakeBridge.lastCard = line;
    // The note's link joins a wallet group made for this card, with us in
    // it as a contact; the bridge's own invite when it has none to give.
    const link = (await bridge.call("link", { card: line }).catch(() => null)) || invite;
    card = { text: cardNote(link), file: { name: CARD_FILE, base64: toBase64(await qrPng(line)) } };
  } else {
    card = { text: String(await bridge.call("card", { key })), file: null };
  }
  cardCache = { card, name: bridge.myName() };
  return card;
}

// The card as last minted, when it was minted under the current name: asked
// for as the wallet opens, so Add contact needs no round trip.
let cardCache = null;

function cachedContactCard() {
  if (!BRIDGE || !cardCache) return null;
  if (cardCache.name !== bridge.myName()) {
    contactCard().catch(() => {});
    return null;
  }
  return cardCache.card;
}

if (BRIDGE) {
  const prime = () => contactCard().catch(() => setTimeout(prime, 15000));
  ready_then(prime);
}

// Run `fn` once the wallet is open (polls, cheaply: the seam has no open hook).
function ready_then(fn) {
  const tick = () => (wallet ? fn() : setTimeout(tick, 1000));
  setTimeout(tick, 1000);
}

// Sealed relay: `{ kind, from_key, box }`, the box being AES-GCM-256 under
// HKDF-SHA256 of the secp256k1 shared secret between the two wallets'
// messaging keys (salt empty, info "shielded-wallet relay v1"), a 12-byte
// nonce first; base64. The bridge sees only the kind. A box that opens
// under `from_key` was made by whoever holds that key.
const RELAY_INFO = "shielded-wallet relay v1";

async function relayKey(peerKey) {
  const secret = await serialized(() => requireWallet().shared_secret(peerKey));
  const ikm = Uint8Array.from(secret.match(/../g).map((h) => parseInt(h, 16)));
  const base = await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(0), info: new TextEncoder().encode(RELAY_INFO) },
    base,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}

const toBase64 = (bytes) => {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
};
const fromBase64 = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));

async function seal(peerKey, kind, payload) {
  const key = await relayKey(peerKey);
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, key, new TextEncoder().encode(JSON.stringify(payload))));
  const box = new Uint8Array(12 + sealed.length);
  box.set(nonce);
  box.set(sealed, 12);
  return toBase64(box);
}

async function open(peerKey, kind, box) {
  const key = await relayKey(peerKey);
  const bytes = fromBase64(box);
  const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, key, bytes.slice(12));
  return JSON.parse(new TextDecoder().decode(plain));
}

// `payload` of `kind` to the wallet at `to` (its chat address), sealed to
// its messaging key `peerKey`, through `via` (the invite of the bridge that
// reaches it) when it is not on this bridge.
async function relay(to, via, kind, payload, peerKey) {
  if (!peerKey) throw new Error("No messaging key is known for that contact");
  const from_key = await serialized(() => requireWallet().message_pubkey());
  const box = await seal(peerKey, kind, payload);
  // `to_key` lets the bridge find them when their address has changed
  // since (a Delta Chat identity is its key; the address can move).
  await bridge.call("relay", { to, to_key: peerKey, via: via || undefined, payload: { kind, from_key, box } });
}

// A fresh request of this wallet, stamped and signed: for `amount` with
// `memo`, or for any amount (a spare a contact keeps to pay us by).
function freshRequest(amount, memo) {
  return serialized(async () => {
    const w = requireWallet();
    return stamped(w, withCourier(await w.new_request(amount ? BigInt(amount) : undefined, memo || undefined)));
  });
}

// Ask a contact for a payment: a fresh request for `amount` with `memo`,
// stamped and signed, sealed to them.
async function requestFrom(addr, amount, memo) {
  if (!BRIDGE) throw new Error("Only the chat wallet can ask a contact");
  const contact = chatContacts()[addr];
  if (!contact) throw new Error("That contact is not known");
  const request = await freshRequest(amount, memo);
  noteGiven(request, contact.name || addr);
  await relay(addr, contact.bridge, "request", { request }, contact.key);
  return request;
}

// A contact's spare: the any-amount request their card carried (and each
// card since), signed by their key. Paid once, then gone until their next
// card refills it; a contact whose wallet is closed is paid by it.
function takeSpare(addr, contact) {
  const spare = contact?.spare;
  if (!spare || safeRead(spare)?.key !== contact.key) return null;
  keepContacts({ ...chatContacts(), [addr]: { ...contact, spare: null } });
  return spare;
}

// Waiting for a contact's request after an ask: by address.
const asked = new Map();
const PAY_TO_WAIT_MS = 90000;
// An ask the contact has not answered in that time stays open this long:
// their request, when it comes, pays the asked amount by itself.
const ASK_OPEN_MS = 30 * 60 * 1000;
const CHAT_ASKS_KEY = "glass_chat_asks";

function openAsks() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_ASKS_KEY)) || {};
  } catch {
    return {};
  }
}

function keepAsks(asks) {
  localStorage.setItem(CHAT_ASKS_KEY, JSON.stringify(asks));
}

function openAsk(addr) {
  const ask = openAsks()[addr];
  return ask && Date.now() - ask.at < ASK_OPEN_MS ? ask : null;
}

// Pay a contact: by the spare request their card left with us, at once;
// without one, an ask goes to their wallet, which answers with a request
// when it runs. The request is paid when it arrives, in this call while
// the owner waits, or later by itself: an ask stays open, so a slow answer
// still pays, and a second slide for the same contact meanwhile is refused
// rather than paying twice.
async function payTo(addr, amount, memo) {
  if (!BRIDGE) throw new Error("Only the chat wallet can pay a contact");
  const contact = chatContacts()[addr];
  if (!contact) throw new Error("That contact is not known");
  const sum = Number(amount || 0);
  if (!Number.isSafeInteger(sum) || sum <= 0) throw new Error("amount_sats is required");
  const name = contact.name || addr;
  const spare = takeSpare(addr, contact);
  if (spare) return payLightningInvoice({ invoice: spare, amount_sats: sum });
  if (openAsk(addr)) throw new Error(`Still waiting on ${name}'s wallet: it is paid as soon as they answer, so no need to send again`);
  const arriving = new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      asked.delete(addr);
      reject(new Error(`${name}'s wallet has not answered yet. It is paid as soon as it does; no need to send again`));
    }, PAY_TO_WAIT_MS);
    asked.set(addr, (request) => {
      clearTimeout(timer);
      asked.delete(addr);
      resolve(request);
    });
  });
  keepAsks({ ...openAsks(), [addr]: { amount: sum, memo: memo || null, at: Date.now() } });
  await relay(addr, contact.bridge, "ask", { ask: true, amount: sum, memo: memo || null }, contact.key);
  const request = await arriving;
  keepAsks(Object.fromEntries(Object.entries(openAsks()).filter(([a]) => a !== addr)));
  return payLightningInvoice({ invoice: request, amount_sats: sum });
}

// A contact's request after the wait for it ended: paid by itself when
// an ask for them is still open and the request fits it.
async function payLate(addr, request) {
  const ask = openAsk(addr);
  if (!ask) return false;
  const read = safeRead(request);
  if (!read || (read.amount && Number(read.amount) !== ask.amount)) return false;
  keepAsks(Object.fromEntries(Object.entries(openAsks()).filter(([a]) => a !== addr)));
  try {
    await payLightningInvoice({ invoice: request, amount_sats: ask.amount });
    emitWalletEvent({ type: "paid_late", from: addr });
    return true;
  } catch {
    return false;
  }
}

// A request that reached this wallet, into the inbox: trusted when signed
// by the key on file for its sender (or, forwarded by the owner, by any
// contact's key); the UI offers to pay only those.
function takeIn(request, from, name, trustedKey) {
  const read = safeRead(request);
  if (!read) return;
  if (chatInbox().some((e) => e.request === request)) return;
  const byKey = read.key ? Object.entries(chatContacts()).find(([, c]) => c.key === read.key) : null;
  const trusted = !!read.key && (trustedKey ? read.key === trustedKey : !!byKey);
  const sender = from || byKey?.[0] || read.chat || "";
  const senderName = name || byKey?.[1]?.name || sender;
  keepInbox([...chatInbox(), { id: `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`, from: sender, name: senderName, amount: read.amount, memo: read.memo, request, trusted, created: new Date().toISOString() }]);
}

// Our own card to a contact, sealed: `{ name, addr, key, bridge }`, so a
// card forwarded one way pairs both wallets. Marked on the contact.
async function sendOwnCard(addr, contact) {
  try {
    const key = await serialized(() => requireWallet().message_pubkey());
    const request = await freshRequest();
    noteGiven(request, contact.name || addr);
    await relay(addr, contact.bridge, "card", { name: bridge.myName() || bridge.me(), addr: bridge.me(), key, bridge: bridge.bridgeInvite() || null, request }, contact.key);
    keepContacts({ ...chatContacts(), [addr]: { ...chatContacts()[addr], carded: true } });
  } catch {}
}

// Answer an ask: a fresh request for what they offer, sealed back to them.
async function answerAsk(addr, contact, { amount, memo }) {
  const request = await serialized(async () => {
    const w = requireWallet();
    return stamped(w, withCourier(await w.new_request(amount ? BigInt(amount) : undefined, memo || undefined)));
  });
  noteGiven(request, contact.name || addr);
  await relay(addr, contact.bridge, "request", { request }, contact.key);
}

// Whom each diversified address this wallet handed a contact went to: a
// payment that lands on it came from them, so its row says so without
// anyone naming anything. (An address in a card shared into a chat went to
// whoever forwarded it, unknown here: such a payment stays unnamed.)
const GIVEN_KEY = "glass_chat_given";

function given() {
  try {
    return JSON.parse(localStorage.getItem(GIVEN_KEY)) ?? {};
  } catch {
    return {};
  }
}

function noteGiven(request, name) {
  const address = safeRead(request)?.address;
  if (!address || !name) return;
  try {
    localStorage.setItem(GIVEN_KEY, JSON.stringify({ ...given(), [address]: name }));
  } catch {}
}

// What the bridge pushes: a contact card the owner forwarded, a request
// (forwarded, or relayed sealed by another wallet), a proof, an ask.
// Pushes that came before the wallet was open (the host replays every
// update as the app starts, before the stored wallet is loaded): kept, and
// handled once it is. A push counts as seen only once handled, so one that
// fails is tried again on the next open.
const queuedPushes = [];
function drainPushes() {
  const queued = queuedPushes.splice(0);
  for (const [push, serial] of queued) void handlePush(push, serial);
}

// Pushes are handled one after another, in order: a card and an ask
// replayed together must land the key before the ask is judged by it.
let pushChain = Promise.resolve();

function handlePush(push, serial) {
  pushChain = pushChain.then(() => onBridgePush(push, serial)).catch(() => {});
  return pushChain;
}

async function onBridgePush(push, serial) {
  const seen = Number(localStorage.getItem(PUSH_SEEN_KEY)) || 0;
  if (serial && serial <= seen) return;
  if (!wallet) {
    queuedPushes.push([push, serial]);
    return;
  }
  if (serial) localStorage.setItem(PUSH_SEEN_KEY, String(serial));
  try {
    if (push.contact?.addr) {
      // A card the owner forwarded: the contact, and our own card back to
      // them, sealed, once (`carded`), so one forwarded card pairs both.
      const { addr, name, key, bridge: via, request: pay } = push.contact;
      // One's own card, forwarded into one's own wallet chat: not a contact.
      if (key && key === (await serialized(() => requireWallet().message_pubkey()))) return;
      const known = chatContacts()[addr];
      const spare = typeof pay === "string" && key && safeRead(pay)?.key === key ? pay : known?.spare || null;
      const contact = { ...known, name: name || addr, key: key || null, bridge: via || null, spare };
      keepContacts({ ...chatContacts(), [addr]: contact });
      emitWalletEvent({ type: "contacts_changed" });
      // Our card back, every time: a forwarded card is a person asking to
      // pair, and the wallet behind it may be a fresh app on a key we know
      // (a new app after /wallet, restored from an older backup), with no
      // contacts of its own. A card is small, and a repeat only refreshes
      // their spare request for us.
      if (contact.key) await sendOwnCard(addr, contact);
      return;
    }
    if (typeof push.request === "string" && !push.kind) {
      takeIn(push.request, "", "", null);
      emitWalletEvent({ type: "inbox_changed" });
      return;
    }
    if (typeof push.proof === "string" && !push.kind) {
      await takeProof(push.proof, "", push.name || "");
      return;
    }
    if (typeof push.kind !== "string" || typeof push.box !== "string" || typeof push.from_key !== "string") return;
    const from = String(push.from || "");
    let contact = chatContacts()[from];
    // A known key under a new address: the contact moved (Delta Chat keeps
    // the key when an address changes); the entry follows them.
    if (!contact && from) {
      const moved = Object.entries(chatContacts()).find(([, c]) => c.key && c.key === push.from_key);
      if (moved) {
        const next = { ...chatContacts() };
        delete next[moved[0]];
        next[from] = moved[1];
        keepContacts(next);
        contact = moved[1];
        emitWalletEvent({ type: "contacts_changed" });
      }
    }
    const payload = await open(push.from_key, push.kind, push.box);
    // A signed request from someone not yet a contact: trusted on first use
    // under the key that signed it, as a card would be (their bridge is not
    // known until a card comes).
    if (push.kind === "request" && !contact && from && safeRead(payload.request)?.key === push.from_key) {
      contact = { name: push.name || from, key: push.from_key, bridge: null };
      keepContacts({ ...chatContacts(), [from]: contact });
      emitWalletEvent({ type: "contacts_changed" });
    }
    const trusted = !!contact?.key && contact.key === push.from_key;
    if (push.kind === "request" && typeof payload.request === "string") {
      const waiting = asked.get(from);
      if (trusted && waiting) return void waiting(payload.request);
      if (trusted && (await payLate(from, payload.request))) return;
      takeIn(payload.request, from, trusted ? contact.name : push.name || from, trusted ? contact.key : "untrusted");
      emitWalletEvent({ type: "inbox_changed" });
    } else if (push.kind === "card" && payload && typeof payload.key === "string") {
      // Their card, sealed, in answer to ours (or offered): the box opened
      // under `from_key`, so a card naming that key is theirs. Not answered:
      // it is the answer.
      if (payload.key !== push.from_key) return;
      if (payload.key === (await serialized(() => requireWallet().message_pubkey()))) return;
      const addr = String(payload.addr || from);
      if (!addr) return;
      const known = chatContacts()[addr];
      const spare = typeof payload.request === "string" && safeRead(payload.request)?.key === payload.key ? payload.request : known?.spare || null;
      keepContacts({
        ...chatContacts(),
        [addr]: { ...known, name: String(payload.name || push.name || addr), key: payload.key, bridge: payload.bridge || known?.bridge || null, carded: true, spare },
      });
      emitWalletEvent({ type: "contacts_changed" });
    } else if (push.kind === "proof" && typeof payload.proof === "string") {
      // The wallet checks the proof itself; its sender's identity is beside the point.
      await takeProof(payload.proof, from, (trusted && contact.name) || push.name || from);
    } else if (push.kind === "ask" && trusted) {
      await answerAsk(from, contact, payload || {}).catch(() => {});
    }
  } catch {}
}

if (BRIDGE) {
  bridge.onPush((push, serial) => void handlePush(push, serial));
  bridge.identify().catch(() => {});
}

// Backup (bridge variant): the keyfile, encrypted under the 12 words, as a
// file the host sends to Saved Messages (`sendToChat`: a phone drafts it
// there, a computer asks which chat); restored from that file and the
// words. The bridge never holds it. AES-GCM-256 under PBKDF2-SHA256
// (200 000 rounds) of the words, the file being salt (16) ‖ nonce (12) ‖
// ciphertext.
const BACKUP_NAME = "shielded-wallet-backup.enc";
const BACKUP_TEXT = "Shielded Wallet backup: it opens only with the wallet's 12 words. Restore it from the wallet's first screen.";
const BACKUP_ROUNDS = 200000;

async function backupKey(words, salt) {
  const base = await crypto.subtle.importKey("raw", new TextEncoder().encode(words.trim().toLowerCase().split(/\s+/).join(" ")), "PBKDF2", false, ["deriveKey"]);
  return crypto.subtle.deriveKey({ name: "PBKDF2", hash: "SHA-256", salt, iterations: BACKUP_ROUNDS }, base, { name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
}

// What a backup carries beside the keyfile: the app's own state, which the
// keyfile knows nothing of and a restore would otherwise lose. Contacts
// with their spare requests, which request each sent payment paid (how a
// proof finds its payee), payments received but not yet credited, open
// asks, the inbox, and the requests issued.
const BACKUP_KEYS = [CHAT_CONTACTS_KEY, PAID_REQUESTS_KEY, CHAT_PROOFS_KEY, CHAT_ASKS_KEY, CHAT_INBOX_KEY, GIVEN_KEY, "glass_requests"];

// The plaintext: a JSON envelope, `{ v: 2, keyfile (base64), local }`. A
// keyfile's bytes never start with `{`, so an older backup, the bare
// keyfile, is told apart on restore.
async function backupPlain() {
  const keyfile = await serialized(() => requireWallet().export_keyfile());
  const local = {};
  for (const key of BACKUP_KEYS) {
    const value = localStorage.getItem(key);
    if (value !== null) local[key] = value;
  }
  return new TextEncoder().encode(JSON.stringify({ v: 2, keyfile: toBase64(keyfile), local }));
}

// The last backup's place in this wallet's history (how many transfers
// it held), so Activity can say how far behind the backup is.
const BACKUP_MARK_KEY = "glass_backup_mark";

async function markBackup() {
  const transfers = (await serialized(() => requireWallet().history()).catch(() => [])).length;
  try {
    localStorage.setItem(BACKUP_MARK_KEY, JSON.stringify({ transfers, at: Date.now() }));
  } catch {}
  emitWalletEvent({ type: "backup_saved" });
}

// `{ never, behind }`: whether a backup was ever saved from this app, and
// how many transfers the wallet has made since the last one.
async function backupAge() {
  let mark = null;
  try {
    mark = JSON.parse(localStorage.getItem(BACKUP_MARK_KEY));
  } catch {}
  const transfers = (await serialized(() => requireWallet().history()).catch(() => [])).length;
  return { never: !mark, behind: mark ? Math.max(0, transfers - Number(mark.transfers || 0)) : transfers };
}

async function saveBackup() {
  if (!BRIDGE) throw new Error("Only the chat wallet backs up to a chat");
  const words = await storedMnemonic();
  if (!words) throw new Error("This wallet has no backup words");
  const bytes = await backupPlain();
  const salt = crypto.getRandomValues(new Uint8Array(16));
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, await backupKey(words, salt), bytes));
  const file = new Uint8Array(28 + sealed.length);
  file.set(salt);
  file.set(nonce, 16);
  file.set(sealed, 28);
  if (!globalThis.webxdc?.sendToChat) throw new Error("This Delta Chat cannot send files from an app");
  await globalThis.webxdc.sendToChat({ text: BACKUP_TEXT, file: { name: BACKUP_NAME, base64: toBase64(file) } });
  await markBackup();
}

// A fresh copy of the app into the wallet chat (a newer build, say), with
// this wallet's backup sent to Saved Messages first: the new app starts
// empty, and Restore there brings everything over. No word to the bridge.
// Not on any button at the moment (the modal lost it); `/wallet` in the
// chat posts an app too, without the backup.
async function freshApp() {
  await saveBackup();
  await bridge.call("refresh");
}

// The backup file, picked from Saved Messages through the host (an app
// reads no chat itself), opened with the words.
async function restoreBackup(words) {
  if (!BRIDGE) throw new Error("Only the chat wallet restores from a chat");
  if (!words?.trim()) throw new Error("The 12 words are needed");
  crumb("picking the file");
  const picked = await pickBackupFile();
  if (!picked) throw new Error("Pick the backup file: save it from your Saved Messages first, so the picker finds it");
  crumb("file picked");
  return restoreBackupFile(picked, words);
}

// The host's file picker (a page's own file input is not wired up on
// every host).
async function pickBackupFile() {
  if (!globalThis.webxdc?.importFiles) throw new Error("This Delta Chat cannot pick files for an app");
  const [picked] = await globalThis.webxdc.importFiles({ extensions: [".enc"], multiple: false });
  return picked ?? null;
}

// A backup file already picked (the first screen's From file), opened with
// the words; a plain wallet file, as the browser wallet saves, needs none.
async function restoreBackupFile(picked, words) {
  if (!/\.enc$/i.test(picked?.name || "")) return restoreKeyfile(picked);
  if (!words?.trim()) throw new Error("Enter the backup's 12 words, then pick the file");
  crumb("reading the backup file");
  const file = new Uint8Array(await picked.arrayBuffer());
  if (file.length < 29) throw new Error("That is not a backup file");
  let bytes;
  try {
    crumb("deriving the key from the words");
    const key = await backupKey(words, file.slice(0, 16));
    crumb("decrypting the backup");
    bytes = new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: file.slice(16, 28) }, key, file.slice(28)));
  } catch {
    throw new Error("The words do not open this backup");
  }
  crumb("backup decrypted");
  if (bytes[0] !== 0x7b) return restoreKeyfileBytes(bytes);
  let envelope;
  try {
    envelope = JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    throw new Error("That is not a backup file");
  }
  if (typeof envelope?.keyfile !== "string") throw new Error("That is not a backup file");
  // The app's state first, so the wallet opens among its contacts and
  // the cycle can hand over what the backup left undelivered.
  for (const key of BACKUP_KEYS) {
    const value = envelope.local?.[key];
    if (typeof value === "string") localStorage.setItem(key, value);
    else localStorage.removeItem(key);
  }
  return restoreKeyfileBytes(fromBase64(envelope.keyfile));
}

ensureReady().catch(() => {});

export {
  DEMO_STARTING_BALANCE,
  cachedContactCard,
  coinProof,
  contactCard,
  contacts,
  createLightningInvoice,
  createRequest,
  courier,
  declineRequest,
  inbox,
  pendingProofs as proofs,
  invite,
  requestFrom,
  restoreBackup,
  restoreBackupFile,
  saveBackup,
  backupAge,
  freshApp,
  crumb,
  lastStop,
  checkCourier,
  setCourier,
  withCourier,
  payMany,
  payTo,
  transferCount,
  createWallet,
  walletElsewhere,
  onWalletElsewhere,
  ensureReady,
  exportKeyfile,
  restoreKeyfile,
  saveKeyfile,
  getBalance,
  getHistory,
  getSparkAddress,
  hasStoredWallet,
  storedIsUnreadable,
  importProof,
  initialize,
  mint,
  parseRequest,
  announce,
  payLightningInvoice,
  receive,
  setTransferMeta,
  shareProof,
  storedMnemonic,
  subscribeEvents,
  takeIssuedRequest,
  unlockStored,
};
