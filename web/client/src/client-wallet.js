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
//   wallet itself, in localStorage; in the web wallet the account without
//   the seed is backed up, encrypted, at the network's courier, so the 12
//   words alone restore it. The chat wallets keep their copies elsewhere
//   (the sync section below).
//
// Calls into the wasm wallet are serialised here: the wasm makes its async
// calls take turns, but a plain call made while one is in flight throws
// rather than waits. Across tabs, each call holds a Web Lock and starts from
// the keyfile the last call in any tab saved, so tabs share one wallet and
// none saves over another's payment.
//
// Importing this module starts loading the wasm, so it compiles while the
// page renders.

import init, { GlassWallet } from "../pkg/glass_wallet.js";
import { qrPng } from "./qr-png.js";
import wasmUrl from "../pkg/glass_wallet_bg.wasm";
import { CHAT_STARTING_BALANCE, startingBalance } from "./demo.js";
import { milestone } from "./metrics.js";
import { parseRequest as readRequest, withChat, withReply } from "../../xdc/bech32m.mjs";
import { claimId, displacedBy, latestState, openSync, pushDigest, sealSync, syncKey, winnerOf } from "./wallet-sync.js";
import * as courierBox from "./courier-inbox.js";

const network = JSON.parse(document.getElementById("network").textContent);
// The bridge variant of the mini-app (`BRIDGE`, a build-time define; see
// docs/chat-wallet.md, "Bridge variant"): this same wallet inside a webxdc
// app, its node calls proxied and its messages relayed by a stateless bridge
// bot through `web/xdc-bridge/bridge-transport.js`, loaded before this
// module and found at `globalThis.glassBridge`.
const bridge = BRIDGE ? globalThis.glassBridge : null;
// The Telegram build (docs/telegram-wallet.md): the bridge variant's app,
// with web/telegram/host.js as its host and transport. Undefined in the
// other builds.
const TG = typeof TELEGRAM !== "undefined" && TELEGRAM;
const HRP = { main: "scsv", test: "tscsv", local: "rscsv" }[network.chain] ?? "rscsv";
// The courier this wallet's requests name: the network's by default, one
// the user set, or none (`null`), when payers hand proofs over by file.
// Kept as `{ courier }`; every courier set is kept too, since a payment to
// a request issued earlier is delivered to the courier that request named.
const COURIER_KEY = "glass_courier";
const COURIERS_KEY = "glass_couriers";
const DEFAULT_COURIER = network.courier ?? null;
// The chat wallets, their browser build (`--chat`) included, keep the
// chat demo's starting coins.
const CHAT_BUILD = BRIDGE || (typeof CHAT !== "undefined" && CHAT);
const DEMO_STARTING_BALANCE = CHAT_BUILD ? CHAT_STARTING_BALANCE : startingBalance(network);
// The faucet new users get coins from, if this network has one.
const FAUCET = network.faucet ?? null;
// The web wallet's encrypted account backup stays at the network's courier
// whichever courier the user names: it is where the words alone find it.
// The chat wallets keep their copies in the chat or Telegram's cloud
// instead (the sync section below), so there the wasm backs up nothing.
network.backup = BRIDGE ? null : DEFAULT_COURIER;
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
// Telegram's Mini App calls the node itself, so it cycles oftener.
const BACKGROUND_MS = TG ? 8000 : BRIDGE ? 20000 : 4000;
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
// Whether the wallet here is the user's, and so backed up at the courier
// (web wallet): the one made ahead on the login screen is not until Create
// takes it (`takeWallet`).
let backups = false;
// Why the last backup failed, until one succeeds; null when it did not.
let backupFailure = null;

// One wallet on several devices (bridge variant; the sync section below):
// which part this device plays. `none` until the stream has been read,
// `claiming` while it waits for the device it takes over from to hand
// its last state, `active` while it holds the wallet, `handing` while it
// writes its last state for a device taking over, `follower` after.
// Outside a chat there is one device and it always works.
let syncMode = BRIDGE ? "none" : "active";
// The bridge's pushes heard this session, in order, with their serials.
const incoming = [];

function canWork() {
  return !BRIDGE || syncMode === "active";
}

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

// A record kept there: the keyfile (`"latest"`) or the mark of an unused
// wallet (`UNUSED`); `write` puts it, or with `null` deletes it.
function sharedRecord(key, write) {
  return shared.then(
    (db) =>
      new Promise((resolve, reject) => {
        const tx = db.transaction("keyfile", write === undefined ? "readonly" : "readwrite");
        const store = tx.objectStore("keyfile");
        const req = write === undefined ? store.get(key) : write === null ? store.delete(key) : store.put(write, key);
        tx.oncomplete = () => resolve(req.result);
        tx.onerror = () => reject(tx.error);
      }),
  );
}

// The keyfile this tab's wallet was opened from or last saved.
let loaded = null;

// A wallet made here (on the web wallet's login screen, ahead of Create) is
// unused until a tab takes it as the user's (`takeWallet`): only then is it
// backed up, and until then a restore may replace it, as it may no other
// wallet. The mark is kept beside the shared keyfile, so every tab reads it
// alike under the lock; where it cannot be read, no wallet is replaced.
const UNUSED = "unused";

function storedUnused() {
  return sharedRecord(UNUSED).then(Boolean, () => false);
}

// Run `fn` holding the wallet's lock, on the latest keyfile: when another
// tab has saved since, the wallet is opened again from what it saved first.
function locked(fn) {
  const body = async () => {
    const latest = await sharedRecord("latest").catch(() => undefined);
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
        if (hex !== null) await sharedRecord("latest", { hex, seq }).catch(() => {});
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
        await sharedRecord("latest", { hex: now, seq }).catch(() => {});
      }
      // The chat's copy follows (bridge variant, on the device holding it).
      if (BRIDGE && now !== before) noteChange();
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
    // (The tests hand the wasm over as bytes.)
    ready = init({ module_or_path: BRIDGE || typeof wasmUrl !== "string" ? wasmUrl : new URL(wasmUrl, location.origin) }).catch((err) => {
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
  // Only the device holding the wallet handles what comes in; another one
  // shows the wallet as the holder last left it in the chat.
  if (canWork()) {
    drainPushes();
    settleProofs().catch(() => {});
  }
  wallet.set_clock(() => Math.floor(Date.now() / 1000));
  // The wasm defers each event to a microtask, which can run while the call
  // that raised it still holds the wallet: subscribers call back only through
  // the queue.
  wallet.subscribe(forwardEvent);
}

function attach(instance) {
  load(instance);
  // Telegram: the words go to the device's secure storage.
  if (TG) bridge.walletStored?.(GlassWallet.stored_mnemonic() || "")?.catch?.(() => {});
  if (canWork()) startBackground();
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
    milestone("first_coin_received");
    emitWalletEvent({
      type: "transfer_claimed",
      transfer_id: String(event.transfer?.id ?? ""),
      balance_sats: Number(event.transfer?.amount ?? 0),
    });
  } else if (event.type === "payment_confirmed") {
    milestone("first_payment_sent");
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
      await pollCourier().catch(() => {});
      await cycle().catch(() => {});
      // Whatever changed since the last cycle, this one's changes included.
      if (backups) await backUp();
      localStorage.setItem(CYCLED_KEY, String(Date.now()));
    }
    if (run === backgroundRun) backgroundTimer = setTimeout(tick, BACKGROUND_MS);
  };
  tick();
  emitWalletEvent({ type: "stream_connected" });
}

// Back the wallet up at the courier (web wallet); why it failed is kept
// (`backupError`) until an upload succeeds.
async function backUp() {
  const failure = await serialized(() => requireWallet().back_up()).then(
    () => null,
    (e) => String(e?.message || e),
  );
  if (failure !== backupFailure) {
    backupFailure = failure;
    emitWalletEvent({ type: "backup_changed" });
  }
}

// Why the wallet is not backed up at the courier, or null.
function backupError() {
  return backupFailure;
}

// Create, an invite or a page opening the stored wallet takes it as the
// user's: it is backed up, and no restore replaces it. Whether it was still
// unused: another tab may have taken this browser's wallet first, or restored
// another over it, and then that is the wallet open here.
async function takeWallet() {
  backups = !BRIDGE;
  return serialized(async () => {
    const unused = await storedUnused();
    if (unused) await sharedRecord(UNUSED, null);
    return unused;
  });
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
  if (!canWork()) return;
  const w = requireWallet();
  // A wallet installed between steps saves to the same storage: each step
  // checks `w` is still the wallet, so an old cycle stops instead of saving
  // over it. A device that hands the wallet over stops the same way.
  const step = (fn) =>
    serialized(() => {
      if (wallet !== w) throw new Error("Wallet was replaced");
      if (!canWork()) throw new Error("The wallet is held on another device");
      return fn();
    });
  // Recover the request-to-transfer links before publishing or delivering
  // anything left behind by an interrupted pay call.
  if (BRIDGE) await step(() => recoverPaymentRoutes(w));
  // Courier contacts whose spare paid this wallet get a new one.
  await refillSpares(await step(() => w.history())).catch(() => {});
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
    // Bridge variant: the payees told, sealed through the relay, as soon as
    // the publisher's receipt is in hand; before the ratchet, which a block
    // landing at once would otherwise get to first.
    if (BRIDGE && (await step(() => w.holds_receipt()))) await announceByRelay(w, step);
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
  // Bridge variant: a payment to a request naming a chat address goes to
  // that wallet through the relay (a Telegram request names the courier
  // too, for payers with no relay: the relay is the one that notifies).
  const byRelay = (t) => BRIDGE && !!safeRead(paidRequests()[String(t.id)])?.chat;
  for (const t of history.filter((t) => t.direction === "sent" && t.status === "confirmed" && t.courier && !byRelay(t))) {
    try {
      await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
    } catch {
      if (wallet !== w) return;
      emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
    }
  }
  if (BRIDGE) {
    // A confirmed payment to a request that named a chat address: its proof
    // goes to the payee's wallet through the bridge, sealed, then the
    // payment is marked delivered.
    for (const t of history.filter((t) => t.direction === "sent" && t.status === "confirmed" && (!t.courier || byRelay(t)))) {
      const request = paidRequests()[String(t.id)];
      const to = request ? safeRead(request) : null;
      if (!to?.chat) continue;
      try {
        const proof = await step(() => w.coin_proof(BigInt(t.id)));
        await relay(to.chat, to.reply, "proof", { proof, amount: Number(t.amount), ref: paymentRef(t) }, to.key);
        // To the courier the request names as well, if any: a payee who
        // has not added this wallet drops a relayed proof (it cannot tell
        // whose it is), and collects the courier's. Credited once.
        if (t.courier) await step(() => w.deliver(BigInt(t.id), { courier: t.courier })).catch(() => step(() => w.deliver(BigInt(t.id), "download")));
        else await step(() => w.deliver(BigInt(t.id), "download"));
        emitWalletEvent({ type: "payment_delivered", transfer_id: String(t.id) });
      } catch {
        if (wallet !== w) return;
      }
    }
  }
  if (BRIDGE) await settleProofs();
  const couriers = couriersUsed();
  if (couriers.length) {
    // Payments announced and requests sent to this wallet, the newest
    // request too, since the wallet keeps only so many.
    const mail = () => step(() => `${w.incoming().length} ${w.requests().at(-1)?.request}`);
    const before = await mail();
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
    if ((await mail()) !== before) emitWalletEvent({ type: "mail_arrived" });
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

// `ahead`: made on the web wallet's login screen before the user chooses
// (`createWallet`). `mint`: whether it gets the starting coins.
async function createFresh(ahead, mint) {
  // Clearing the keyfile would lose its balance: a stored wallet is replaced
  // only by a saved file (`restoreKeyfile`), or by a new one when this app
  // cannot read it.
  if (hasStoredWallet() && !storedUnreadable) throw new Error("This browser holds a wallet already");
  await ensureReady();
  const created = await serialized(async () => {
    // Again under the lock, which may have brought another tab's wallet in,
    // and read afresh: that wallet may have replaced an unreadable one since
    // this tab looked.
    if (hasStoredWallet() && storedReadable()) throw new Error("This browser holds a wallet already");
    // Marked unused first. One made ahead is made only where the mark is
    // kept: elsewhere a restore could never replace it, and a reload would
    // take it as the user's, so there Create makes the wallet instead.
    await sharedRecord(UNUSED, true).catch((e) => {
      if (ahead) throw e;
    });
    // Cleared inside the queue: an old wallet's step still in flight cannot
    // save its keyfile back after the clear.
    GlassWallet.clear_keyfile();
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    const created = await GlassWallet.create(network);
    attach(created.wallet);
    // Demo bootstrap: a new wallet starts funded where the network has no
    // faucet to get coins from.
    if (mint && DEMO_STARTING_BALANCE > 0) await wallet.mint(BigInt(DEMO_STARTING_BALANCE));
    await issueAhead(wallet);
    return created;
  });
  // The chat's first copy, and this device holds the wallet.
  await holdFresh();
  return created;
}

// Unlock: the stored wallet when its words match, else the wallet the words
// backed up at the courier (`restored`; web wallet). A chat wallet's words
// open the copy in the chat instead (`unlockSynced`), or a backup file.
async function initialize(mnemonic) {
  const stored = await storedMnemonic();
  const words = (mnemonic || stored).trim();
  if (!words) {
    throw new Error("mnemonic is required");
  }
  const restored = !(stored && words === stored);
  if (restored && BRIDGE) throw new Error("Words alone can't restore a balance here: use the wallet's copy in the chat, or its backup file");
  if (restored) await restoreWords(words);
  else await openStored();
  await takeWallet();
  return { mnemonic: words, restored };
}

// A wallet stored here that is not the unused one made here may hold coins
// and pending payments: a restore refuses to replace it (as the wasm does).
function refusal(e) {
  return /holds a wallet already/.test(e.message) ? new Error("This browser holds a wallet already: reload to open it") : e;
}

// Restore the wallet `words` backed up at the courier, replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background — once the backup is found.
async function restoreWords(words) {
  await ensureReady();
  return serialized(async () => {
    const replace = await storedUnused();
    await GlassWallet.restore(network, words, replace).catch((e) => {
      throw /no backup/.test(e.message) ? new Error("No backup found for these words") : refusal(e);
    });
    if (replace) await sharedRecord(UNUSED, null);
    milestone("backup_restored");
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    attach(await GlassWallet.open(network));
    await issueAhead(wallet);
  });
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
  await serialized(async () => {
    // The web wallet replaces only the unused wallet made ahead; a chat
    // wallet's Restore, behind a hold, replaces whatever the chat held.
    const replace = BRIDGE || (await storedUnused());
    crumb("importing the keyfile");
    try {
      GlassWallet.import_keyfile(bytes, replace);
    } catch (e) {
      throw refusal(e);
    }
    if (replace) await sharedRecord(UNUSED, null).catch(() => {});
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    crumb("opening the wallet");
    attach(await GlassWallet.open(network));
    crumb("issuing a request");
    await issueAhead(wallet);
  });
  backups = !BRIDGE;
  // A restored wallet replaces whatever the chat held: this device takes it
  // over at once with what it restored.
  crumb("taking the wallet over");
  await holdFresh();
  crumb("wallet open");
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
  return !!(BRIDGE && !hasStoredWallet() && !bridge?.walletSynced?.() && bridge?.walletElsewhere?.());
}

function onWalletElsewhere(listener) {
  return (BRIDGE && bridge?.onElsewhere?.(listener)) || (() => {});
}

// A new wallet, unused until Create or an invite takes it (`takeWallet`):
// on the web wallet's login screen it is made before the user chooses
// (`ahead`). `mint`: whether it gets the starting coins.
async function createWallet({ ahead = false, mint = true } = {}) {
  await ensureReady();
  // What the stream says about this chat's wallet is known once the host
  // has replayed it: a wallet made before then could be a second one.
  if (BRIDGE) await bridge.replayed?.();
  if (walletSynced()) throw new Error(SYNCED);
  if (walletElsewhere()) throw new Error(ELSEWHERE);
  try {
    const created = await createFresh(ahead, mint);
    return { mnemonic: created.mnemonic };
  } catch (e) {
    // Another tab made this browser's wallet first: this one opens it.
    if (!hasStoredWallet() || storedUnreadable) throw e;
    await openStored();
    if (BRIDGE) void takeHold();
    return { mnemonic: await storedMnemonic() };
  }
}

// A stored keyfile in a format this app cannot read (an older one): it holds
// nothing this app can spend, so a new wallet may replace it.
let storedUnreadable = false;

// Whether the stored keyfile parses now.
function storedReadable() {
  try {
    GlassWallet.stored_mnemonic();
    return true;
  } catch {
    return false;
  }
}

function storedIsUnreadable() {
  return storedUnreadable;
}

async function unlockStored() {
  backups = !BRIDGE;
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
  // The chat's newest copy first, if another device moved the wallet on
  // since this one last held it.
  if (BRIDGE) await syncBeforeOpen();
  try {
    await openStored();
    await takeWallet();
  } catch (err) {
    if (/keyfile is not a valid wallet/.test(String(err?.message || err))) {
      storedUnreadable = true;
      throw new Error("This wallet was saved by an older version of the app and can't be opened");
    }
    throw err;
  }
  // Opening the app on this device makes it the one that works: it claims
  // the wallet in the chat, in the background.
  if (BRIDGE) void takeHold();
  return { unlocked: true };
}

async function getBalance() {
  const available = await serialized(() => Number(requireWallet().balance()));
  return { available, owned: available, incoming: 0 };
}

async function getHistory(limit = 20) {
  const { history, receipt, incoming, requests } = await serialized(() => {
    const w = requireWallet();
    return { history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), requests: w.requests() };
  });
  // Announced by their payers once preconfirmed; not in the balance until
  // their proofs arrive.
  const announced = incoming.reverse().map((i) => ({
    id: `incoming-${i.coin}`,
    direction: "INCOMING",
    amount: Number(i.amount),
    counterparty: i.address,
    status: "PRECONFIRMED",
    type: "TRANSFER",
    created: new Date(Number(i.timestamp) * 1000).toISOString(),
    memo: BRIDGE ? "Preconfirmed" : "Not yet in balance",
    recipient: null,
  }));
  // Bridge variant: heads-ups contacts' wallets relayed, likewise.
  const relayed = BRIDGE
    ? incomingByRelay()
        .slice()
        .reverse()
        .map((e) => ({
          id: `incoming-${e.ref}`,
          direction: "INCOMING",
          amount: e.amount,
          status: "PRECONFIRMED",
          type: "TRANSFER",
          created: new Date(e.at).toISOString(),
          memo: "Preconfirmed",
          payer: e.name || null,
          recipient: null,
        }))
    : [];
  const paidToMap = readJson(PAID_TO_KEY, {});
  const transfers = history.map((t) => {
    const incoming = t.direction === "received";
    // Bridge variant: whom a sent payment is for, by the request it paid,
    // and whether its proof has reached them; whom a received one is from,
    // by the address it landed on (`given`).
    const paid = BRIDGE && !incoming ? safeRead(paidRequests()[String(t.id)]) : null;
    const payer = incoming ? (given()[t.counterparty] ?? null) : null;
    const paidTo = incoming ? null : chatContacts()[paidToMap[String(t.id)]]?.name ?? null;
    return {
      id: String(t.id),
      direction: incoming ? "INCOMING" : "OUTGOING",
      amount: Number(t.amount),
      status: ["confirmed", "delivered", "delivery_failed"].includes(t.status) ? "COMPLETED" : "PENDING",
      handed: incoming || ["delivered", "delivery_failed"].includes(t.status),
      payee: (paid?.chat ? (contactAt(paid.chat)?.name ?? null) : null) ?? paidTo,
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
  // Requests sent to this wallet through its couriers, found in its
  // mailboxes this session (the web wallet's contacts; the chat wallets
  // keep theirs in `inbox`).
  const requested = requests.map((r) => ({
    request: r.request,
    address: r.address,
    signer: r.signer ?? null,
    amount: r.amount ? Number(r.amount) : null,
    memo: r.memo ?? "",
    created: new Date(Number(r.timestamp) * 1000).toISOString(),
    paid: r.paid,
  }));
  return { transfers: [...relayed, ...announced, ...transfers].slice(0, limit), requested };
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
    // The address requests name: the Telegram host gives one the request
    // format accepts (docs/telegram-wallet.md), the chat app its own.
    const me = bridge.chatAddress?.() || bridge.me();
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
  // A device only showing the wallet issues nothing: the caller makes a
  // request instead, which takes the wallet over first.
  if (!canWork()) return null;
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
  // The requests issued ahead are rewritten to name it, on the same
  // addresses, once the wasm has loaded (the menu is live before), which
  // the returned promise waits for; the wallet itself takes it up in its
  // queue, behind whatever the background cycle is doing.
  return ensureReady().then(() => {
    try {
      const { request, requests = [request], chain } = JSON.parse(sessionStorage.getItem(NEXT_REQUEST_KEY));
      if (chain === network.chain) keepIssued(requests.filter(Boolean).map(withCourier));
    } catch {
      sessionStorage.removeItem(NEXT_REQUEST_KEY);
    }
    serialized(() => requireWallet().set_courier(chosen ?? undefined)).catch(() => {});
  });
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

// `{ address, courier, amount, memo, key, reply, chat }` of a request, or a
// bare address; throws for anything else. Outside the wallet queue: a pasted
// request is read at once, not after the background cycle's network calls,
// and needs only the wasm, not an open wallet.
async function parseRequest(request) {
  await ensureReady();
  return GlassWallet.parse_request(network, String(request || "").trim());
}

// The request the faucet pays (web wallet), its welcome and Get coins alike:
// on one address of this wallet's, kept in this browser, so that all the
// faucet pays shows under one contact (main.jsx names it). A fresh one when
// the kept one is not this wallet's (another has replaced it). It names this
// network's own courier, which the faucet pays through, whichever courier
// is chosen: the wallet always pulls from it.
const FAUCET_REQUEST_KEY = "glass_faucet_request";
// The call under way: two at once would each take an address.
let faucetRequesting = null;

function faucetRequest() {
  faucetRequesting ??= keptFaucetRequest().finally(() => (faucetRequesting = null));
  return faucetRequesting;
}

async function keptFaucetRequest() {
  let request = localStorage.getItem(FAUCET_REQUEST_KEY);
  // A kept request for another network does not parse.
  const address = request && (await parseRequest(request).catch(() => null))?.address;
  if (!address || !(await serialized(() => requireWallet().addresses())).includes(address)) {
    request = takeIssuedRequest() ?? (await createLightningInvoice()).encoded_invoice;
    localStorage.setItem(FAUCET_REQUEST_KEY, request);
  }
  return GlassWallet.with_courier(network, request, DEFAULT_COURIER ?? undefined);
}

// `request` as a contact card hands it out (web wallet): naming the courier
// requests name now or, with none, this network's, so requests sent to it
// arrive, and carrying the key the requests this wallet sends are signed by.
// Every courier chosen stays pulled from, so one an older card named still is.
function contactRequest(request) {
  return serialized(() => requireWallet().contact_card(request, network.courier ?? DEFAULT_COURIER ?? undefined));
}

// Ask a contact to pay `request` (web wallet), signed by the key on this
// wallet's contact card: posted to the courier the contact's request `to`
// names, in its address's mailbox.
function sendRequest(to, request) {
  return serialized(() => requireWallet().send_request(to, request));
}

// Pay one request (the web wallet's call): published at once; the
// background cycle ratchets and delivers the proof once it is on the
// ledger. Returns the payment's id.
async function pay(request, sats) {
  if (!request) throw new Error("a payment request is required");
  const amount = Number(sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
  const { id } = await payLightningInvoice({ invoice: request, amount_sats: amount });
  return id;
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
  const payment = await payWithRoutes([{ to, amount, download: !request.courier }]);
  const id = String(payment.ids[0]);
  if (BRIDGE) chase(id);
  else leaveInbox([to]);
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

// Bridge variant: a payment's heads-up. Once the publisher has given its
// receipt (its promise to publish the payment), the payer's wallet tells
// each payee, sealed through the relay, `{ amount, ref }`; the payee's
// wallet shows it as incoming until the proof, carrying the same `ref`,
// arrives. `ref` is the sigil's nullifier, public once published.
const ANNOUNCED_KEY = "glass_chat_announced";
const INCOMING_KEY = "glass_chat_incoming";
// A heads-up whose proof never came stops showing after this long.
const INCOMING_MS = 60 * 60 * 1000;

function paymentRef(t) {
  return String(t.nullifier ?? t.id);
}

async function announceByRelay(w, step) {
  let done;
  try {
    done = new Set(JSON.parse(localStorage.getItem(ANNOUNCED_KEY) || "[]"));
  } catch {
    done = new Set();
  }
  const history = await step(() => w.history());
  for (const t of history.filter((t) => t.direction === "sent" && t.status === "published" && !done.has(String(t.id)))) {
    const to = safeRead(paidRequests()[String(t.id)]);
    if (!to?.chat || !to.key) continue;
    try {
      await relay(to.chat, to.reply, "pending", { amount: Number(t.amount), ref: paymentRef(t) }, to.key);
      done.add(String(t.id));
    } catch {}
  }
  localStorage.setItem(ANNOUNCED_KEY, JSON.stringify([...done].slice(-200)));
}

function incomingByRelay() {
  try {
    const list = JSON.parse(localStorage.getItem(INCOMING_KEY));
    return Array.isArray(list) ? list.filter((e) => Date.now() - e.at < INCOMING_MS) : [];
  } catch {
    return [];
  }
}

function keepIncomingByRelay(list) {
  localStorage.setItem(INCOMING_KEY, JSON.stringify(list));
}

// A contact by the chat address a request names: the Telegram host's
// request address (`<id>@telegram.invalid`) is the contact `tg:<id>`.
function contactAt(chat) {
  const all = chatContacts();
  return all[chat] ?? all[String(chat).replace(/^(\d+)@telegram\.invalid$/, "tg:$1")] ?? null;
}

// Bridge variant: the request each sent payment paid, by payment id, so the
// cycle can relay its proof to the chat address the request named.
const PAID_REQUESTS_KEY = "glass_paid_requests";
const PAYMENT_ROUTES_KEY = "glass_payment_routes";

// A write-ahead record for one pay call, under the wallet's serialization
// lock. The service saves all its new transfers before publishing, but a
// failed publication returns no ids. Keep the requests first, then link
// them to the appended transfers even when pay throws or the app closes.
// Recovery only repairs delivery metadata; it never creates a payment.
function recoverPaymentRoutes(w) {
  const raw = localStorage.getItem(PAYMENT_ROUTES_KEY);
  if (raw === null) return;
  const intent = JSON.parse(raw);
  // WASM exposes newest first; compare the append-only chronological log.
  const history = w.history().slice().reverse();
  const mismatch = () => new Error("Saved payment delivery information does not match this wallet; restore its matching wallet backup before sending again");
  if (intent?.v !== 1 || intent.wallet !== w.message_pubkey() ||
      !Number.isSafeInteger(intent.before) || intent.before < 0 || intent.before > history.length ||
      !Array.isArray(intent.requests) || !intent.requests.length ||
      (history[intent.before - 1]?.coin ?? null) !== intent.previous) throw mismatch();
  const sent = history.slice(intent.before).filter((t) => t.direction === "sent");
  if (sent.length) {
    // pay appends recipients in order and persists the whole batch. Check
    // both destination and amount; never guess a route for another coin.
    if (sent.length !== intent.requests.length || sent.some((t, i) => {
      const request = intent.requests[i];
      return typeof request?.to !== "string" || t.counterparty !== request.address || Number(t.amount) !== request.amount;
    })) throw mismatch();
    rememberPaid(Object.fromEntries(sent.map((t, i) => [String(t.id), intent.requests[i].to])));
  }
  // No appended sends means the interruption was before payment creation.
  // Remove only after the route map is saved, so a storage failure retries.
  localStorage.removeItem(PAYMENT_ROUTES_KEY);
}

function payWithRoutes(items) {
  return serialized(async () => {
    const w = requireWallet();
    if (!BRIDGE) return w.pay(items, 0);
    recoverPaymentRoutes(w);
    if (!items.length) return w.pay(items, 0);
    const requests = await Promise.all(items.map(async ({ to, amount }) => ({
      to, amount, address: (await parseRequest(to)).address,
    })));
    const history = w.history().slice().reverse();
    // Failure to save is fatal BEFORE pay: never spend without a durable
    // route. A later failure retains this record for the next cycle/open.
    localStorage.setItem(PAYMENT_ROUTES_KEY, JSON.stringify({
      v: 1, wallet: w.message_pubkey(), before: history.length,
      previous: history.at(-1)?.coin ?? null, requests,
    }));
    try {
      return await w.pay(items, 0);
    } finally {
      recoverPaymentRoutes(w);
    }
  });
}

function paidRequests() {
  try {
    return JSON.parse(localStorage.getItem(PAID_REQUESTS_KEY)) ?? {};
  } catch {
    return {};
  }
}

// A request from the inbox, once paid, leaves it (the bridge variant's
// `rememberPaid` does this for it).
function leaveInbox(requests) {
  const paid = new Set(requests);
  const left = chatInbox().filter((e) => !paid.has(e.request));
  if (left.length !== chatInbox().length) {
    keepInbox(left);
    emitWalletEvent({ type: "inbox_changed" });
  }
}

function rememberPaid(byId) {
  if (!BRIDGE) return;
  const all = { ...paidRequests(), ...byId };
  localStorage.setItem(PAID_REQUESTS_KEY, JSON.stringify(all));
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
  const payment = await payWithRoutes(items);
  const ids = payment.ids.map(String);
  if (!BRIDGE) leaveInbox(items.map((i) => i.to));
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
// sealed through it. The browser wallet keeps the same lists for its
// contacts through the courier ("Contacts through the courier" below), which
// the Telegram wallet has as well.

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
  if (settling || !wallet || !canWork()) return;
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

// The last bridge push durably staged, by status-update serial: updates
// replay on open, while the staged queue holds work still to be handled.
const PUSH_SEEN_KEY = "glass_push_seen";

function chatContacts() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_CONTACTS_KEY)) ?? {};
  } catch {
    return {};
  }
}

function keepContacts(all) {
  localStorage.setItem(CHAT_CONTACTS_KEY, JSON.stringify(all));
}

function chatInbox() {
  try {
    return JSON.parse(localStorage.getItem(CHAT_INBOX_KEY)) ?? [];
  } catch {
    return [];
  }
}

function keepInbox(list) {
  localStorage.setItem(CHAT_INBOX_KEY, JSON.stringify(list.slice(-50)));
}

// `[{ id, name }]`, the id being the contact's chat address.
// `route`: "courier" for a contact reached through the courier, "chat"
// otherwise; `waiting` while a courier contact has not answered (their
// wallet has not opened since this one opened their link).
function contacts() {
  return Object.entries(chatContacts())
    .map(([addr, c]) => ({
      id: addr,
      name: c.name || addr,
      key: c.key ?? null,
      bridge: c.bridge ?? null,
      gone: !!c.gone,
      renewed: c.renewed ?? null,
      route: isCourierContact(addr) ? "courier" : "chat",
      waiting: isCourierContact(addr) && !!c.key && !c.inbox,
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

// In the shape the UI's banners take: `from` is the sender's name.
function inbox() {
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

// Per wallet and contact key: the courier inbox tries every courier
// contact's key on every message.
const relayKeys = new WeakMap();

function relayKey(peerKey) {
  const w = requireWallet();
  if (!relayKeys.has(w)) relayKeys.set(w, new Map());
  const keys = relayKeys.get(w);
  if (!keys.has(peerKey)) {
    const derived = deriveRelayKey(peerKey);
    keys.set(peerKey, derived);
    derived.catch(() => keys.delete(peerKey));
  }
  return keys.get(peerKey);
}

async function deriveRelayKey(peerKey) {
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
  if (isCourierContact(to)) return courierRelay(to, kind, payload, peerKey);
  const from_key = await serialized(() => requireWallet().message_pubkey());
  const box = await seal(peerKey, kind, payload);
  // `to_key` lets the bridge find them when their address has changed
  // since (a Delta Chat identity is its key; the address can move).
  await bridge.call("relay", { to, to_key: peerKey, via: via || undefined, payload: { kind, from_key, box } });
}

// A fresh request of this wallet, stamped and signed: for `amount` with
// `memo`, or for any amount (a spare a contact keeps to pay us by).
// Signed in every build: a contact's wallet takes a request only under the
// key it knows them by. (The browser wallet's own requests, shown to anyone,
// stay unsigned: a key on them would link them all.)
function freshRequest(amount, memo) {
  return serialized(async () => {
    const w = requireWallet();
    const request = stamped(w, withCourier(await w.new_request(amount ? BigInt(amount) : undefined, memo || undefined)));
    return BRIDGE ? request : w.sign_request(request);
  });
}

// Ask a contact for a payment: a fresh request for `amount` with `memo`,
// stamped and signed, sealed to them.
async function requestFrom(addr, amount, memo) {
  const contact = chatContacts()[addr];
  if (!contact) throw new Error("That contact is not known");
  if (contact.gone) throw new Error(`${contact.name || addr} deleted their wallet`);
  if (isCourierContact(addr) && !contact.inbox) throw new Error(`${contact.name || addr}'s wallet has not answered yet: once they open it, try again`);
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
  const contact = chatContacts()[addr];
  if (!contact) throw new Error("That contact is not known");
  const sum = Number(amount || 0);
  if (!Number.isSafeInteger(sum) || sum <= 0) throw new Error("amount_sats is required");
  const name = contact.name || addr;
  if (contact.gone) throw new Error(`${name} deleted their wallet: they can add you again from their new one`);
  if (isCourierContact(addr) && !contact.inbox) throw new Error(`${name}'s wallet has not answered yet: once they open it, try again`);
  // A fresh card can refill the spare while an earlier ask still awaits
  // its answer. Preserve it: that outstanding intent will pay the answer.
  if (openAsk(addr)) throw new Error(`Still waiting on ${name}'s wallet: it is paid as soon as they answer, so no need to send again`);
  const spare = takeSpare(addr, contact);
  if (spare) return notePaidTo(addr, await payLightningInvoice({ invoice: spare, amount_sats: sum }));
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
  return notePaidTo(addr, await payLightningInvoice({ invoice: request, amount_sats: sum }));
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
  // A replay after a crash may arrive after its payment was saved. Do not
  // offer that same signed request to the payer for a second payment.
  if (BRIDGE && Object.values(paidRequests()).includes(request)) return;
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
    if (isCourierContact(addr)) {
      await relay(addr, null, "card", await courierCard(contact.name || addr, addr), contact.key);
      keepContacts({ ...chatContacts(), [addr]: { ...chatContacts()[addr], carded: true } });
      return;
    }
    const key = await serialized(() => requireWallet().message_pubkey());
    const request = await freshRequest();
    noteGiven(request, contact.name || addr);
    await relay(addr, contact.bridge, "card", { name: bridge.myName() || bridge.me(), addr: bridge.me(), key, bridge: bridge.bridgeInvite() || null, request }, contact.key);
    keepContacts({ ...chatContacts(), [addr]: { ...chatContacts()[addr], carded: true } });
  } catch {}
}

// Answer an ask: a fresh request for what they offer, sealed back to them.
async function answerAsk(addr, contact, { amount, memo }) {
  const request = await freshRequest(amount, memo);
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

// And to which contact (`GIVEN_TO_KEY`, address → contact address), for a
// courier contact: a payment landing there used up the spare they hold, so
// a new one goes back to them (`refillSpares`).
const GIVEN_TO_KEY = "glass_chat_given_to";

function givenTo() {
  try {
    return JSON.parse(localStorage.getItem(GIVEN_TO_KEY)) ?? {};
  } catch {
    return {};
  }
}

function noteGiven(request, name, addr = null) {
  const address = safeRead(request)?.address;
  if (!address || !name) return;
  try {
    localStorage.setItem(GIVEN_KEY, JSON.stringify({ ...given(), [address]: name }));
    if (addr) localStorage.setItem(GIVEN_TO_KEY, JSON.stringify(Object.fromEntries(Object.entries({ ...givenTo(), [address]: addr }).slice(-500))));
  } catch {}
}

// What the bridge pushes: a contact card the owner forwarded, a request
// (forwarded, or relayed sealed by another wallet), a proof, an ask.
// Stage every update durably before advancing the replay cursor. A crash
// between the two writes is safe: replay deduplicates by serial.
const PUSH_PENDING_KEY = "glass_chat_pending_pushes";

function pendingPushes() {
  const raw = localStorage.getItem(PUSH_PENDING_KEY);
  const pending = raw === null ? [] : JSON.parse(raw);
  if (!Array.isArray(pending)) throw new Error("Saved incoming messages are unreadable");
  return pending;
}

function stagePush(push, serial) {
  const seen = Number(localStorage.getItem(PUSH_SEEN_KEY)) || 0;
  if (serial && serial <= seen) return;
  const pending = pendingPushes();
  if (!serial || !pending.some((item) => item.serial === serial)) {
    localStorage.setItem(PUSH_PENDING_KEY, JSON.stringify([...pending, { push, serial }]));
  }
  if (serial) localStorage.setItem(PUSH_SEEN_KEY, String(serial));
}

function drainPushes() {
  void handlePush();
}

// Pushes are handled one after another, in order: a card and an ask
// replayed together must land the key before the ask is judged by it.
let pushChain = Promise.resolve();

function handlePush(push, serial = 0) {
  pushChain = pushChain.then(async () => {
    if (push) stagePush(push, serial);
    if (!wallet || !canWork()) return;
    for (;;) {
      const pending = pendingPushes();
      if (!pending.length) return;
      await onBridgePush(pending[0].push);
      // Named in the chat's copy, so another device taking over skips it.
      noteHandled(pending[0].push);
      // Removal acknowledges handling; a failed write leaves the message
      // in the queue to be retried after reopening.
      localStorage.setItem(PUSH_PENDING_KEY, JSON.stringify(pending.slice(1)));
    }
  }).catch(() => {});
  return pushChain;
}

async function onBridgePush(push) {
  if (TG) {
    if (push.picked) return void (await takePicked(push.picked));
    if (push.kind === "hello") return void (await answerHello(push));
    if (push.kind === "hello_card") return void (await takeHelloCard(push));
    if (push.kind === "hello_done") return void (await takeHelloDone(push));
  }
  if (push.contact?.addr) {
    // A card the owner forwarded: the contact, and our own card back to
    // them, sealed, once (`carded`), so one forwarded card pairs both.
    const { addr, name, key, bridge: via, request: pay } = push.contact;
    // One's own card, forwarded into one's own wallet chat: not a contact.
    if (key && key === (await serialized(() => requireWallet().message_pubkey()))) return;
    const known = chatContacts()[addr];
    const spare = typeof pay === "string" && key && safeRead(pay)?.key === key ? pay : known?.spare || null;
    const contact = { ...known, name: (known?.named && known.name) || name || addr, key: key || null, bridge: via || null, spare };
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
  if (typeof push.kind !== "string" || typeof push.box !== "string" ||
      typeof push.from_key !== "string" || !/^[0-9a-f]{64}$/i.test(push.from_key)) return;
  const from = String(push.from || "");
  let contact = chatContacts()[from];
  // A known key under a new address: the contact moved (Delta Chat keeps
  // the key when an address changes); the entry follows them. A key that is
  // only claimed (`unproven`, see pairFromUnopenedCard) moves nothing.
  if (!contact && from) {
    const moved = Object.entries(chatContacts()).find(([, c]) => c.key && !c.unproven && c.key === push.from_key);
    if (moved) {
      const next = { ...chatContacts() };
      delete next[moved[0]];
      next[from] = moved[1];
      keepContacts(next);
      contact = moved[1];
      emitWalletEvent({ type: "contacts_changed" });
    }
  }
  // Invalid ciphertext is discarded so it cannot block later messages; a
  // card that does not open still pairs (pairFromUnopenedCard).
  let payload;
  try {
    payload = await open(push.from_key, push.kind, push.box);
  } catch (e) {
    if (!["OperationError", "InvalidCharacterError", "SyntaxError", "DataError"].includes(e?.name)) throw e;
    if (push.kind === "card") await pairFromUnopenedCard(from, push);
    return;
  }
  if (!payload || typeof payload !== "object") return;
  // A box that opens under `from_key` was sealed by whoever holds it: a
  // claimed key is proven now.
  if (contact?.unproven && contact.key === push.from_key) {
    contact = { ...contact, unproven: false };
    keepContacts({ ...chatContacts(), [from]: contact });
  }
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
    // A courier contact's card names their inbox; the first one, after
    // opening their link, completes the pairing.
    const inbox = isCourierContact(addr) ? (inboxOf(payload.inbox) ?? known?.inbox ?? null) : undefined;
    keepContacts({
      ...chatContacts(),
      [addr]: { ...known, name: known?.named ? known.name : String(payload.name || known?.name || push.name || addr).slice(0, 64), key: payload.key, bridge: payload.bridge || known?.bridge || null, carded: true, spare, unproven: false, ...(inbox !== undefined ? { inbox } : {}) },
    });
    emitWalletEvent({ type: "contacts_changed" });
    if (isCourierContact(addr) && !known?.inbox && inbox) emitWalletEvent({ type: "contact_added", addr, name: chatContacts()[addr].name });
    // A known contact on a new key: a new wallet of theirs, which has no
    // card of ours (or one locked to their old key). Ours goes back once;
    // their next card names the key we hold, so this does not repeat.
    if (!TG && !isCourierContact(addr) && known?.key && known.key !== payload.key) await sendOwnCard(addr, chatContacts()[addr]);
  } else if (push.kind === "pending" && trusted && Number.isSafeInteger(payload.amount) && payload.amount > 0 && typeof payload.ref === "string") {
    // A contact's payment the publisher has promised to publish: shown as
    // incoming until its proof comes, never in the balance.
    if (!incomingByRelay().some((e) => e.ref === payload.ref && e.from === from)) {
      keepIncomingByRelay([...incomingByRelay(), { ref: payload.ref, from, name: contact.name || push.name || from, amount: payload.amount, at: Date.now() }]);
      emitWalletEvent({ type: "incoming_announced" });
    }
  } else if (push.kind === "proof" && typeof payload.proof === "string") {
    if (typeof payload.ref === "string") keepIncomingByRelay(incomingByRelay().filter((e) => !(e.ref === payload.ref && e.from === from)));
    // The wallet checks the proof itself; its sender's identity is beside the point.
    await takeProof(payload.proof, from, (trusted && contact.name) || push.name || from);
  } else if (push.kind === "ask" && trusted) {
    // Sending the reply is the point of this update. Keep it staged if
    // relay fails so the next drain can try again.
    await answerAsk(from, contact, payload);
  } else if (push.kind === "gone" && trusted) {
    // The contact deleted their wallet (sealed under its key, so from it):
    // they stay a contact by name, with nothing left to pay them by. Their
    // announced payments will not come, and their requests would pay a
    // wallet no one holds. Pairing again gives them a new key.
    keepContacts({ ...chatContacts(), [from]: { ...contact, key: null, spare: null, carded: false, gone: Date.now() } });
    keepIncomingByRelay(incomingByRelay().filter((e) => e.from !== from));
    keepInbox(chatInbox().filter((e) => e.from !== from));
    emitWalletEvent({ type: "contacts_changed" });
    emitWalletEvent({ type: "inbox_changed" });
    emitWalletEvent({ type: "contact_gone", addr: from, name: contact.name || push.name || from });
  }
}

// A card that does not open here: sealed to a key this wallet does not
// hold, as when its sender tapped a link from an earlier wallet of this
// owner's. The sender's address (Delta Chat's, from the bridge) and key
// travel in clear beside the box, so they become a contact anyway, and our
// card goes back under that key; their wallet sees our key changed and
// answers with its own card, which opens here and brings their spare
// request. Until a box of theirs opens, the key is only claimed
// (`unproven`): it trusts nothing at another address.
async function pairFromUnopenedCard(from, push) {
  if (TG || !from || isCourierContact(from)) return;
  if (push.from_key === (await serialized(() => requireWallet().message_pubkey()))) return;
  const known = chatContacts()[from];
  const sameKey = known?.key === push.from_key;
  const contact = {
    ...known,
    name: (known?.named && known.name) || String(push.name || known?.name || from).slice(0, 64),
    key: push.from_key,
    bridge: known?.bridge || null,
    spare: sameKey ? (known?.spare ?? null) : null,
    unproven: sameKey ? !!known?.unproven : true,
    gone: null,
  };
  keepContacts({ ...chatContacts(), [from]: contact });
  emitWalletEvent({ type: "contacts_changed" });
  await sendOwnCard(from, contact);
}

// Telegram: two wallets pair through the relay bot without showing it a
// wallet key (docs/telegram-wallet.md, "Adding a contact"). The chooser's
// app sends a one-time P-256 key (`hello`); the other answers with its own
// and its card sealed under the ECDH secret of the two (`hello_card`); the
// chooser keeps the contact and sends its card the same way (`hello_done`).
// A card is `{ key, request }`: the wallet's messaging key and a standing
// request to pay it by; the name is the one Telegram gives the sender.
const HELLO_KEY = "glass_tg_hello";
const P256 = { name: "ECDH", namedCurve: "P-256" };

function hellos() {
  try {
    return JSON.parse(localStorage.getItem(HELLO_KEY)) ?? {};
  } catch {
    return {};
  }
}

function keepHellos(all) {
  localStorage.setItem(HELLO_KEY, JSON.stringify(all));
}

async function oneTimeKey() {
  const pair = await crypto.subtle.generateKey(P256, true, ["deriveBits"]);
  return {
    pub: toBase64(new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey))),
    priv: await crypto.subtle.exportKey("jwk", pair.privateKey),
  };
}

async function helloKey(priv, theirs) {
  const mine = await crypto.subtle.importKey("jwk", priv, P256, false, ["deriveBits"]);
  const pub = await crypto.subtle.importKey("raw", fromBase64(theirs), P256, false, []);
  const secret = await crypto.subtle.deriveBits({ name: "ECDH", public: pub }, mine, 256);
  const base = await crypto.subtle.importKey("raw", secret, "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(0), info: new TextEncoder().encode("shielded-wallet hello v1") },
    base,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}

async function sealWith(key, value) {
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const sealed = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce }, key, new TextEncoder().encode(JSON.stringify(value))));
  const box = new Uint8Array(12 + sealed.length);
  box.set(nonce);
  box.set(sealed, 12);
  return toBase64(box);
}

async function openWith(key, box) {
  const bytes = fromBase64(box);
  return JSON.parse(new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, key, bytes.slice(12))));
}

// This wallet's card for `name`, its standing request noted as given.
async function myCard(name) {
  const key = await serialized(() => requireWallet().message_pubkey());
  const request = await freshRequest();
  noteGiven(request, name);
  return { key, request };
}

// Their card, if it is one: a key, and a request signed by it.
function cardOf(card) {
  if (!card || typeof card.key !== "string" || !/^[0-9a-f]{64}$/i.test(card.key)) return null;
  const spare = typeof card.request === "string" && safeRead(card.request)?.key === card.key ? card.request : null;
  return { key: card.key, spare };
}

// A contact paired again under another key has a new wallet (deleted and
// made again, or another one on the account): its old standing request and
// the requests it sent from the old wallet go, as they would pay a wallet
// the contact no longer holds.
function keepPaired(addr, name, card) {
  const known = chatContacts()[addr];
  const renewed = !!known && (known.key ? known.key !== card.key : !!known.gone);
  const shown = (known?.named && known.name) || name || known?.name || addr;
  const spare = card.spare ?? (renewed ? null : (known?.spare ?? null));
  const entry = { ...known, name: shown, key: card.key, bridge: null, carded: true, spare, renewed: renewed ? Date.now() : (known?.renewed ?? null) };
  delete entry.gone;
  keepContacts({ ...chatContacts(), [addr]: entry });
  if (renewed) {
    keepInbox(chatInbox().filter((e) => e.from !== addr || safeRead(e.request)?.key === card.key));
    emitWalletEvent({ type: "inbox_changed" });
  }
  emitWalletEvent({ type: "contacts_changed" });
  if (renewed) emitWalletEvent({ type: "contact_renewed", addr, name: shown });
}

// The chooser's side: someone picked in Telegram's contact picker.
// Someone picked: when the bot already sent the hello under the key this
// wallet gave with the pick, that pairing is kept, to finish when they
// answer; otherwise (an invite, a bot that lost the key) the hello goes now.
async function takePicked(picked) {
  const addr = String(picked.id || "");
  const name = String(picked.name || "");
  const pending = hellos().pick;
  if (/^tg:\d+$/.test(addr) && addr !== bridge.me() && typeof picked.eph === "string" && pending?.pub === picked.eph) {
    const { pick: _used, ...rest } = hellos();
    keepHellos({ ...rest, [addr]: { priv: pending.priv, name, at: Date.now() } });
    emitWalletEvent({ type: "contact_pairing", addr, name });
    return;
  }
  await startHello(addr, name);
}

// A pick (or an invite) is asked for, so the pairing runs even for someone
// already a contact: their wallet may have changed without this one hearing
// (deleted before deletion told contacts, or the word lost), and pairing
// again takes their current key. Only a pairing started a moment ago is
// not started again.
async function startHello(addr, name) {
  if (!/^tg:\d+$/.test(addr) || addr === bridge.me()) return;
  if (Date.now() - (hellos()[addr]?.at ?? 0) < 60000) return;
  const mine = await oneTimeKey();
  keepHellos({ ...hellos(), [addr]: { priv: mine.priv, name, at: Date.now() } });
  await bridge.call("relay", { to: addr, payload: { kind: "hello", eph: mine.pub } });
  emitWalletEvent({ type: "contact_pairing", addr, name });
}

// The other side: answered with a one-time key and this wallet's card.
async function answerHello(push) {
  const from = String(push.from || "");
  if (!/^tg:\d+$/.test(from) || typeof push.eph !== "string") return;
  const mine = await oneTimeKey();
  const key = await helloKey(mine.priv, push.eph);
  const box = await sealWith(key, await myCard(push.name || from));
  keepHellos({ ...hellos(), [from]: { priv: mine.priv, theirs: push.eph, name: push.name || "", at: Date.now() } });
  await bridge.call("relay", { to: from, payload: { kind: "hello_card", eph: mine.pub, box } });
}

// The chooser's side again: their card in, this wallet's card out.
async function takeHelloCard(push) {
  const from = String(push.from || "");
  const state = hellos()[from];
  if (!state || typeof push.eph !== "string" || typeof push.box !== "string") return;
  const key = await helloKey(state.priv, push.eph);
  const card = cardOf(await openWith(key, push.box).catch(() => null));
  if (!card) return;
  keepPaired(from, push.name || state.name, card);
  const box = await sealWith(key, await myCard(push.name || state.name || from));
  await bridge.call("relay", { to: from, payload: { kind: "hello_done", box } });
  const left = hellos();
  delete left[from];
  keepHellos(left);
}

// The other side again: the chooser's card.
async function takeHelloDone(push) {
  const from = String(push.from || "");
  const state = hellos()[from];
  if (!state?.theirs || typeof push.box !== "string") return;
  const key = await helloKey(state.priv, state.theirs);
  const card = cardOf(await openWith(key, push.box).catch(() => null));
  if (!card) return;
  keepPaired(from, push.name || state.name, card);
  const left = hellos();
  delete left[from];
  keepHellos(left);
}

// Contacts through the courier (docs/wallet-contacts.md): any two wallets
// with a courier, the browser's and Telegram's alike, outside the relay bot.
// A contact link carries a secret and this wallet's messaging key; whoever
// opens it posts their card, sealed to that key, into the link's mailbox,
// and this wallet answers with its own card into their inbox. From then on
// each writes into the other's inbox (courier-inbox.js): one mailbox an
// hour, named from a secret in the card. The messages are those the relay
// carries (card, request, ask, gone), sealed the same way, their kind
// inside; proofs and heads-ups go by the courier the paid request names,
// as for any payment. A courier contact is `c:<their messaging key>`:
// `{ name, key, inbox: { courier, secret }, spare }`, `inbox` null until
// their card has come.
const INBOX_KEY = "glass_inbox";
// `{ cursor, seen: { [mailbox]: { until, ids } } }`: the first hour not yet
// read through, and the entries handled per mailbox, kept while the
// mailbox can still change (`until`, an hour).
const INBOX_SEEN_KEY = "glass_inbox_seen";
// Links this wallet made: `[{ secret, courier, at }]`, read while they live.
const LINKS_KEY = "glass_contact_links";
// The name a card gives, outside Telegram (where it is the account's).
const MY_NAME_KEY = "glass_my_name";
// A payment to a courier contact, by payment id: whom it paid.
const PAID_TO_KEY = "glass_chat_paid_to";
// Received payments a new spare already went back for.
const REFILLED_KEY = "glass_chat_refilled";
// The hours a reader goes back for at most: the courier's lifetime.
const INBOX_BACK_HOURS = 7 * 24;

function isCourierContact(addr) {
  return /^c:[0-9a-f]{64}$/.test(String(addr || ""));
}

function readJson(key, fallback) {
  try {
    return JSON.parse(localStorage.getItem(key)) ?? fallback;
  } catch {
    return fallback;
  }
}

// `{ courier, secret }`, if it is one.
function inboxOf(value) {
  if (!value || typeof value.secret !== "string" || !/^[A-Za-z0-9_-]{43}$/.test(value.secret)) return null;
  try {
    const url = new URL(String(value.courier));
    if (url.protocol !== "https:" && url.protocol !== "http:") return null;
    return { courier: url.href.replace(/\/+$/, ""), secret: value.secret };
  } catch {
    return null;
  }
}

function courierOf() {
  return network.courier || DEFAULT_COURIER || null;
}

// This wallet's inbox, made the first time a card needs it.
function myInbox() {
  const known = inboxOf(readJson(INBOX_KEY, null));
  if (known) return known;
  const courier = courierOf();
  if (!courier) throw new Error("This wallet has no courier to keep an inbox at");
  const made = { courier, secret: courierBox.newSecret() };
  localStorage.setItem(INBOX_KEY, JSON.stringify(made));
  return made;
}

function myName() {
  return (TG && bridge.myName?.()) || String(readJson(MY_NAME_KEY, "") || "").slice(0, 64);
}

function setMyName(name) {
  const clean = String(name || "").trim().slice(0, 64);
  localStorage.setItem(MY_NAME_KEY, JSON.stringify(clean));
  return clean;
}

// This wallet's card for a courier contact: its name, messaging key, inbox,
// and a spare request signed by the key, noted as given to `addr`.
async function courierCard(forName, addr) {
  const key = await serialized(() => requireWallet().message_pubkey());
  const request = await freshRequest();
  noteGiven(request, forName, addr);
  return { name: myName(), key, inbox: myInbox(), request };
}

// Into their inbox, this hour's mailbox. Not before their card named it.
async function courierRelay(to, kind, payload, peerKey) {
  const contact = chatContacts()[to];
  const inbox = inboxOf(contact?.inbox);
  if (!inbox) throw new Error(`${contact?.name || "Their"} wallet has not answered yet: once they open it, try again`);
  const box = await seal(peerKey, kind, { ...payload, k: kind });
  const mailbox = await courierBox.inboxMailbox(inbox.secret, courierBox.hourOf(Date.now()));
  await courierBox.post(inbox.courier, mailbox, courierBox.inboxMessage(box));
}

function activeLinks() {
  const list = readJson(LINKS_KEY, []);
  return (Array.isArray(list) ? list : []).filter((l) => l && typeof l.secret === "string" && Date.now() - l.at < courierBox.LINK_MS && inboxOf(l));
}

// A contact link, open to whoever has it for a week: the page this wallet
// runs on (the browser wallet's for the Telegram one, `network.wallet`),
// this wallet's key and the name the card gives.
async function makeContactLink(name) {
  if (name !== undefined && !TG) setMyName(name);
  const base = TG ? network.wallet : `${globalThis.location.origin}${globalThis.location.pathname}`;
  if (!base) throw new Error("This build names no wallet page for contact links");
  const key = await serialized(() => requireWallet().message_pubkey());
  const { courier } = myInbox();
  const secret = courierBox.newSecret();
  localStorage.setItem(LINKS_KEY, JSON.stringify([...activeLinks(), { secret, courier, at: Date.now() }]));
  pollCourier().catch(() => {});
  // Telegram: the bot, so the link offers to open in its Mini App too.
  const bot = TG ? (/t\.me\/([A-Za-z0-9_]+)/.exec(String(network.bot || ""))?.[1] ?? null) : null;
  return courierBox.contactLink(base, { secret, key, name: myName(), courier, bot });
}

// Someone's contact link, opened here: they become a contact at once (by
// the key and name the link gives), waiting for their card; this wallet's
// card goes into the link's mailbox for them. `{ addr, name }`.
async function acceptContactLink(text) {
  const link = courierBox.readContactLink(text);
  if (!link) throw new Error("Not a contact link");
  const mine = await serialized(() => requireWallet().message_pubkey());
  if (link.key === mine) throw new Error("That is your own contact link: send it to someone");
  const courier = link.courier || courierOf();
  if (!courier) throw new Error("This wallet has no courier to reach them through");
  const addr = `c:${link.key}`;
  const known = chatContacts()[addr];
  const name = known?.name || link.name || "New contact";
  if (known?.inbox && known.key === link.key) return { addr, name, known: true };
  keepContacts({ ...chatContacts(), [addr]: { ...known, name, key: link.key, inbox: null, spare: null, carded: true, gone: null } });
  emitWalletEvent({ type: "contacts_changed" });
  const card = await courierCard(name, addr);
  const box = await seal(link.key, "card", { ...card, k: "card" });
  const body = await courierBox.sealIntro(link.secret, { v: 1, from_key: mine, box });
  await courierBox.post(courier, await courierBox.linkMailbox(link.secret), body);
  pollCourier().catch(() => {});
  return { addr, name, known: false };
}

function inboxSeen() {
  const state = readJson(INBOX_SEEN_KEY, {});
  return { cursor: Number.isSafeInteger(state.cursor) ? state.cursor : null, seen: state.seen && typeof state.seen === "object" ? state.seen : {} };
}

function keepSeen(state) {
  const now = courierBox.hourOf(Date.now());
  const seen = Object.fromEntries(Object.entries(state.seen).filter(([, v]) => v && v.until >= now));
  localStorage.setItem(INBOX_SEEN_KEY, JSON.stringify({ cursor: state.cursor, seen }));
}

// Each entry of `mailbox` not handled yet, to `take` (bytes), oldest first;
// noted handled once `take` is through. `until`: the hour after which the
// mailbox changes no more.
async function readMailbox(courier, mailbox, until, take) {
  const entries = await courierBox.list(courier, mailbox);
  for (const entry of entries) {
    const state = inboxSeen();
    const done = state.seen[mailbox]?.ids ?? [];
    if (done.includes(entry.id)) continue;
    const bytes = await courierBox.fetchEntry(courier, mailbox, entry.id);
    await take(bytes).catch(() => {});
    const after = inboxSeen();
    const ids = after.seen[mailbox]?.ids ?? [];
    keepSeen({ ...after, seen: { ...after.seen, [mailbox]: { until, ids: [...ids, entry.id] } } });
  }
}

// An inbox message: the box opened under each courier contact's key in turn;
// the one it opens under sent it. Staged and handled as a relayed push.
async function takeInboxMessage(bytes) {
  const box = courierBox.readInboxMessage(bytes);
  if (!box) return;
  for (const [addr, contact] of Object.entries(chatContacts())) {
    if (!isCourierContact(addr) || !contact?.key) continue;
    let payload;
    try {
      payload = await open(contact.key, "", box);
    } catch {
      continue;
    }
    if (typeof payload?.k !== "string") return;
    await handlePush({ kind: payload.k, box, from_key: contact.key, from: addr, name: contact.name || "" });
    return;
  }
}

// A card someone posted after opening one of this wallet's links: they
// become a contact, and this wallet's card goes into their inbox.
async function takeIntro(bytes, link) {
  const intro = await courierBox.openIntro(link.secret, bytes);
  const fromKey = String(intro?.from_key || "");
  if (intro?.v !== 1 || !/^[0-9a-f]{64}$/.test(fromKey) || typeof intro.box !== "string") return;
  if (fromKey === (await serialized(() => requireWallet().message_pubkey()))) return;
  const card = await open(fromKey, "card", intro.box);
  if (card?.key !== fromKey) return;
  const inbox = inboxOf(card.inbox);
  if (!inbox) return;
  const addr = `c:${fromKey}`;
  const known = chatContacts()[addr];
  const spare = typeof card.request === "string" && safeRead(card.request)?.key === fromKey ? card.request : null;
  const name = known?.named ? known.name : String(card.name || known?.name || "New contact").slice(0, 64);
  keepContacts({ ...chatContacts(), [addr]: { ...known, name, key: fromKey, inbox, spare: spare ?? known?.spare ?? null, carded: true, gone: null } });
  emitWalletEvent({ type: "contacts_changed" });
  if (!known?.inbox) emitWalletEvent({ type: "contact_added", addr, name });
  await relay(addr, null, "card", await courierCard(name, addr), fromKey);
}

// Read this wallet's inbox (the hours since it was last read through, and
// the last one again, for a sender's clock a little behind) and the
// mailboxes of its live links. Once at a time.
let courierReading = null;

function pollCourier() {
  if (courierReading) return courierReading;
  courierReading = (async () => {
    if (!wallet || !canWork() || deleting) return;
    drainPushes();
    const inbox = inboxOf(readJson(INBOX_KEY, null));
    const now = courierBox.hourOf(Date.now());
    if (inbox) {
      const { cursor } = inboxSeen();
      const from = Math.max(cursor ?? now - 1, now - INBOX_BACK_HOURS);
      // A long absence is caught up a day at a time, a cycle each.
      const to = Math.min(now, from + 24);
      for (let hour = from; hour <= to; hour++) {
        const mailbox = await courierBox.inboxMailbox(inbox.secret, hour);
        await readMailbox(inbox.courier, mailbox, hour + 2, takeInboxMessage);
      }
      keepSeen({ ...inboxSeen(), cursor: to === now ? now - 1 : to + 1 });
    }
    for (const link of activeLinks()) {
      const mailbox = await courierBox.linkMailbox(link.secret);
      await readMailbox(link.courier, mailbox, courierBox.hourOf(link.at + courierBox.LINK_MS) + 1, (bytes) => takeIntro(bytes, link));
    }
  })().finally(() => {
    courierReading = null;
  });
  return courierReading;
}

// Remove a contact, here only: they are not told. What came from them and
// waits goes too (their requests in the inbox, payments they announced, an
// ask still open for them, a pairing under way); the history keeps their
// name on past payments. What they send afterwards finds no key to open
// under and is dropped; they can be added again, by a new pairing or link.
function removeContact(addr) {
  const all = chatContacts();
  if (!all[addr]) return;
  const { [addr]: _gone, ...rest } = all;
  keepContacts(rest);
  keepInbox(chatInbox().filter((e) => e.from !== addr));
  keepIncomingByRelay(incomingByRelay().filter((e) => e.from !== addr));
  keepAsks(Object.fromEntries(Object.entries(openAsks()).filter(([a]) => a !== addr)));
  const pairing = hellos();
  if (pairing[addr]) {
    delete pairing[addr];
    keepHellos(pairing);
  }
  emitWalletEvent({ type: "contacts_changed" });
  emitWalletEvent({ type: "inbox_changed" });
}

// Telegram: the link into Telegram's share sheet, with a line.
async function shareContactLink(link) {
  if (!TG) throw new Error("Only the Telegram wallet shares through Telegram");
  await bridge.call("share", { link, text: "Add me as a contact in Shielded Wallet (test coins only): open this in your wallet." });
}

function readContactLink(text) {
  return courierBox.readContactLink(text);
}

// The Telegram wallet's own link for a contact link that names its bot, or
// null: whoever uses the Telegram wallet opens it there.
function telegramLinkFor(text) {
  return courierBox.telegramLink(courierBox.readContactLink(text));
}

// Telegram: the contact link the Mini App was opened with (a t.me
// `startapp` link), or null.
function startContactLink() {
  return TG ? courierBox.linkFromStart(bridge.startParam?.()) : null;
}

// A contact's name as this wallet shows it: kept over the name their cards
// and Telegram give from then on.
function renameContact(addr, name) {
  const clean = String(name || "").trim().slice(0, 64);
  const all = chatContacts();
  if (!all[addr]) throw new Error("That contact is not known");
  if (!clean) throw new Error("Give them a name");
  keepContacts({ ...all, [addr]: { ...all[addr], name: clean, named: true } });
  emitWalletEvent({ type: "contacts_changed" });
}

function notePaidTo(addr, payment) {
  const id = String(payment?.id ?? "");
  if (id) localStorage.setItem(PAID_TO_KEY, JSON.stringify(Object.fromEntries(Object.entries({ ...readJson(PAID_TO_KEY, {}), [id]: addr }).slice(-500))));
  return payment;
}

// A payment from a courier contact landed on the spare they held: a new
// spare goes back to them, in a card, so they can pay again without asking.
async function refillSpares(history) {
  const to = givenTo();
  const done = new Set(readJson(REFILLED_KEY, []));
  for (const t of history.filter((t) => t.direction === "received" && !done.has(String(t.id)))) {
    const addr = to[t.counterparty];
    done.add(String(t.id));
    localStorage.setItem(REFILLED_KEY, JSON.stringify([...done].slice(-500)));
    const contact = addr && chatContacts()[addr];
    if (contact?.key && contact.inbox && !contact.gone) await sendOwnCard(addr, contact);
  }
}

// Delete (Telegram): the wallet goes from this Telegram account, here and in
// Telegram's cloud. No more copies or pushes; what is in flight finishes;
// each contact gets a sealed `gone`; the host clears Telegram's storages and
// the bot's mailbox, leaving a `gone` marker for other devices; then the
// keyfile, its copy for other tabs, and the app's own storage go, and the
// page starts again at Create. Its coins go with it: the words alone do not
// hold a balance.
//
// A wallet that stepped aside (`displaced`) goes from this device only: the
// cloud and the mailbox are the account's wallet's. Its contacts are told
// unless it was deleted on another device, which told them already.
let deleting = false;

async function deleteWallet() {
  if (!TG) throw new Error("Only the Telegram wallet deletes itself from the app");
  const local = syncMode === "displaced";
  const tell = !(local && displaced === "deleted");
  deleting = true;
  stopBackground();
  if (syncTimer) clearTimeout(syncTimer);
  syncTimer = null;
  setSyncMode("none");
  await queue;
  await publishing;
  // Each contact is told, sealed under this wallet's key, so their wallet
  // stops paying this one; a contact the bot cannot reach is passed over.
  if (tell) {
    for (const [addr, c] of Object.entries(chatContacts())) {
      if (c?.key && (/^tg:\d+$/.test(addr) || (isCourierContact(addr) && c.inbox))) await relay(addr, null, "gone", {}, c.key).catch(() => {});
    }
  }
  let gone = null;
  if (!local) {
    const key = await currentSyncKey()?.catch(() => null);
    if (key) gone = await sealSync(key, { t: "gone", v: 1, dev: syncDevice(), at: Date.now() }).catch(() => null);
  }
  await bridge.forgetWallet({ local, gone });
  await ensureReady();
  await serialized(async () => {
    GlassWallet.clear_keyfile();
  });
  await shared
    .then(
      (db) =>
        new Promise((resolve, reject) => {
          const tx = db.transaction("keyfile", "readwrite");
          tx.objectStore("keyfile").delete("latest");
          tx.oncomplete = resolve;
          tx.onerror = () => reject(tx.error);
        }),
    )
    .catch(() => {});
  const keys = [];
  for (let i = 0; i < localStorage.length; i++) keys.push(localStorage.key(i));
  for (const key of keys) if (key?.startsWith("glass_")) localStorage.removeItem(key);
  sessionStorage.removeItem(NEXT_REQUEST_KEY);
  wallet?.free?.();
  wallet = null;
  globalThis.location?.reload?.();
}

// Invite (Telegram): an open link from the bot, good for a week, shared
// through Telegram's share sheet into any chat. Whoever starts the bot with
// it gets this wallet as a contact (the bot puts `{ picked }` in their
// mailbox, and the two wallets pair as through the picker).
async function inviteFriends() {
  if (!TG) throw new Error("Only the Telegram wallet makes invite links");
  return bridge.call("invite");
}

// Scan (Telegram): Telegram's own QR scanner; the text it read, or "" when
// closed without one.
async function scanCode() {
  if (!TG) throw new Error("Only the Telegram wallet scans with Telegram");
  return String((await bridge.call("scan")) || "");
}

// Add contact (Telegram): the bot shows Telegram's contact picker in its
// chat; the app closes so the picker is in view. The person picked comes
// back through the mailbox as `{ picked }`.
// The hello's one-time key is made first and its public half given to the
// bot, which sends the hello at the pick: the wallet need not be opened
// again. The private half waits here (`pick`) for the pick to name whom.
async function pickContact() {
  if (!TG) throw new Error("Only the Telegram wallet picks contacts from Telegram");
  const mine = await oneTimeKey();
  keepHellos({ ...hellos(), pick: { priv: mine.priv, pub: mine.pub, at: Date.now() } });
  await bridge.call("pick", { eph: mine.pub });
  globalThis.Telegram?.WebApp?.close?.();
}

// Every push is kept for this session; the device holding the wallet
// handles each as it comes, and one taking it over goes through them all.
if (BRIDGE) {
  bridge.onPush((push, serial) => {
    incoming.push({ push, serial });
    // Staged, too, before this device knows its part (the wallet still
    // locked): a copy taken in later starts the staging over.
    if (canWork() || syncMode === "none") void handlePush(push, serial);
  });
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

// What a backup carries beside the keyfile: contacts and spare requests,
// sent payment routes (including an interrupted send), staged incoming
// pushes and proofs, open asks, the inbox, and requests issued.
const BACKUP_KEYS = [CHAT_CONTACTS_KEY, PAID_REQUESTS_KEY, PAYMENT_ROUTES_KEY, PUSH_PENDING_KEY, CHAT_PROOFS_KEY, CHAT_ASKS_KEY, CHAT_INBOX_KEY, GIVEN_KEY, "glass_requests",
  INBOX_KEY, INBOX_SEEN_KEY, LINKS_KEY, MY_NAME_KEY, PAID_TO_KEY, REFILLED_KEY, GIVEN_TO_KEY];

// The plaintext: a JSON envelope, `{ v: 2, keyfile (base64), local }`. A
// keyfile's bytes never start with `{`, so an older backup, the bare
// keyfile, is told apart on restore.
async function backupPlain() {
  // Keep the keyfile and its delivery records at the same point in the
  // payment queue: another pay must not run between these two snapshots.
  return serialized(async () => {
    const keyfile = await requireWallet().export_keyfile();
    const local = {};
    for (const key of BACKUP_KEYS) {
      const value = localStorage.getItem(key);
      if (value === null) continue;
      // The restored app has a different webxdc update stream. Preserve
      // staged messages, but not their old stream's serial numbers.
      local[key] = key === PUSH_PENDING_KEY
        ? JSON.stringify(JSON.parse(value).map(({ push }) => ({ push, serial: 0 })))
        : value;
    }
    return new TextEncoder().encode(JSON.stringify({ v: 2, keyfile: toBase64(keyfile), local }));
  });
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

// One wallet on several devices (bridge variant). The device holding the
// wallet keeps a sealed copy of it in the app's own update stream, which
// Delta Chat syncs to every device of the profile (and to the bridge, which
// cannot open it): the keyfile and the app's state beside it, after every
// change. Another device opens the wallet with the 12 words from that copy.
// One device works at a time: opening the app claims the wallet, and the
// device that held it, if it is open, writes its last state for the new
// one and steps back to showing the wallet. Formats in wallet-sync.js.
const SYNC_DEVICE_KEY = "glass_sync_device";
// The seq of the copy this device's wallet is (written or taken in).
const SYNC_SEQ_KEY = "glass_sync_seq";
// The bridge pushes handled by whichever device held the wallet, newest last.
const SYNC_HANDLED_KEY = "glass_sync_handled";
const SYNC_HANDLED_MAX = 400;
// Where the last copy taken in left the pushes, until this device next
// works: `{ count, pending }`, the pushes its writer had heard and which of
// them it had not handled yet. Pushes are counted in stream order, the
// bridge's own sending order, the same on every device.
const SYNC_BASE_KEY = "glass_sync_base";
// How long a device taking the wallet over waits for the last holder's
// final state before working from the copy it has.
const HANDOVER_MS = 4000;
const SYNC_POLL_MS = 2000;
// What a copy carries beside the keyfile: what a backup carries, less the
// staged pushes (the stream holds those, and the handled list says which
// are done), plus that list.
const SYNC_KEYS = BACKUP_KEYS.filter((key) => key !== PUSH_PENDING_KEY).concat(SYNC_HANDLED_KEY);
const SYNCED = "This chat's wallet is on your other device. Enter its 12 words to open it here too.";

let syncKeyP = null;
// The stream's sync updates, in order: `{ serial, payload, entry }`, the
// entry undefined until opened and null when it does not open.
const syncLog = [];
const syncByBox = new Map();
let syncChain = Promise.resolve();
// This device's claim while it holds or takes the wallet, and whether it
// has written a copy under it.
let myClaim = null;
let wroteUnderClaim = false;
// The state last written or taken in, so an unchanged wallet is not written.
let lastSent = null;
let publishing = Promise.resolve();
let syncTimer = null;
let handoverArrived = null;
let takingOver = null;

// Telegram: why this device's wallet stepped aside (`displaced` mode), as
// `displacedBy` in wallet-sync.js says: "deleted" or "other".
let displaced = null;

function setSyncMode(mode) {
  if (syncMode === mode) return;
  syncMode = mode;
  emitWalletEvent({ type: "sync_mode", mode });
}

function walletSyncMode() {
  return syncMode;
}

function syncDevice() {
  let id = localStorage.getItem(SYNC_DEVICE_KEY);
  if (!id) {
    id = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");
    localStorage.setItem(SYNC_DEVICE_KEY, id);
  }
  return id;
}

const mySeq = () => Number(localStorage.getItem(SYNC_SEQ_KEY)) || 0;

// Whether this chat's wallet lives in the stream and not on this device:
// the first screen asks for the 12 words instead of offering Create.
function walletSynced() {
  return !!(BRIDGE && !hasStoredWallet() && bridge?.walletSynced?.());
}

function onWalletSynced(listener) {
  return (BRIDGE && bridge?.onSynced?.(listener)) || (() => {});
}

// The key, from the words of the wallet stored here.
function currentSyncKey() {
  if (syncKeyP) return syncKeyP;
  if (!hasStoredWallet()) return null;
  syncKeyP = (async () => {
    await ensureReady();
    const words = GlassWallet.stored_mnemonic();
    if (!words) throw new Error("This wallet has no backup words");
    return syncKey(words);
  })();
  syncKeyP.catch(() => {
    syncKeyP = null;
  });
  return syncKeyP;
}

function addToLog(payload, entry, serial) {
  if (typeof payload?.box !== "string") return null;
  const known = syncByBox.get(payload.box);
  if (known) {
    if (!known.serial) known.serial = serial;
    return null;
  }
  const item = { serial, payload, entry };
  syncLog.push(item);
  syncByBox.set(payload.box, item);
  return item;
}

async function syncEntries(key) {
  for (const item of syncLog) {
    if (item.entry === undefined) item.entry = await openSync(key, item.payload).catch(() => null);
  }
  return syncLog.map((item) => item.entry).filter(Boolean);
}

const hexToBytes = (hex) => Uint8Array.from(hex.match(/../g) ?? [], (h) => parseInt(h, 16));

// The wallet and the app's state as they stand here, as one string.
function currentState() {
  const keyfile = localStorage.getItem(KEYFILE_KEY);
  if (keyfile === null) return null;
  const local = {};
  for (const key of SYNC_KEYS) {
    const value = localStorage.getItem(key);
    if (value !== null) local[key] = value;
  }
  return JSON.stringify({ keyfile, local });
}

const stateOf = (snap) => JSON.stringify({ keyfile: snap.keyfile, local: snap.local ?? {} });

function handledPushes() {
  try {
    const list = JSON.parse(localStorage.getItem(SYNC_HANDLED_KEY));
    return Array.isArray(list) ? list : [];
  } catch {
    return [];
  }
}

function noteHandled(push) {
  if (!BRIDGE) return;
  const digest = pushDigest(push);
  const list = handledPushes();
  if (list.includes(digest)) return;
  list.push(digest);
  localStorage.setItem(SYNC_HANDLED_KEY, JSON.stringify(list.slice(-SYNC_HANDLED_MAX)));
}

// The pushes this device has heard, and those of them not handled yet
// (staged, or not even staged), as a copy records them.
function pushPlace() {
  const seen = Number(localStorage.getItem(PUSH_SEEN_KEY)) || 0;
  const open = new Set(pendingPushes().map((item) => pushDigest(item.push)));
  for (const { push, serial } of incoming) if (!serial || serial > seen) open.add(pushDigest(push));
  return { pushes: incoming.length, pending: [...open] };
}

// Stage the pushes this device has to handle now it works: those after
// where the last copy taken in left off, or after its own replay cursor,
// less those any holder handled.
function feedPushes() {
  let base = null;
  try {
    base = JSON.parse(localStorage.getItem(SYNC_BASE_KEY));
  } catch {}
  const handled = new Set(handledPushes());
  const staged = pendingPushes().filter((item) => !handled.has(pushDigest(item.push)));
  const have = new Set(staged.map((item) => pushDigest(item.push)));
  const seen = Number(localStorage.getItem(PUSH_SEEN_KEY)) || 0;
  const pending = new Set(base?.pending ?? []);
  incoming.forEach(({ push, serial }, i) => {
    const digest = pushDigest(push);
    if (handled.has(digest) || have.has(digest)) return;
    // A mailbox (Telegram) holds only what nobody has handled: the handled
    // list alone says what to skip.
    if (!bridge?.mailbox && (base ? i < base.count && !pending.has(digest) : serial && serial <= seen)) return;
    staged.push({ push, serial });
    have.add(digest);
  });
  localStorage.setItem(PUSH_PENDING_KEY, JSON.stringify(staged));
  const last = Math.max(seen, ...incoming.map((item) => item.serial || 0));
  localStorage.setItem(PUSH_SEEN_KEY, String(last));
  localStorage.removeItem(SYNC_BASE_KEY);
  drainPushes();
}

// Write the wallet's copy into the stream: when it changed since the last
// one, or always as the last state handed to a device taking over.
function publishSnapshot(extra = {}) {
  publishing = publishing.then(async () => {
    if (deleting || syncMode === "displaced") return;
    const state = currentState();
    if (state === null || (!extra.handover && state === lastSent)) return;
    const key = await currentSyncKey();
    if (!key) return;
    const entries = await syncEntries(key);
    const seq = Math.max(mySeq(), ...entries.filter((e) => e.t === "snap").map((e) => Number(e.seq) || 0)) + 1;
    const { keyfile, local } = JSON.parse(state);
    const entry = { t: "snap", v: 1, dev: syncDevice(), claim: myClaim, seq, at: Date.now(), keyfile, local, ...pushPlace(), ...extra };
    const payload = await sealSync(key, entry);
    const max = Number(globalThis.webxdc?.sendUpdateMaxSize) || 100 * 1024;
    if (JSON.stringify({ payload: { sync: payload } }).length > max) {
      // Said once per state, not tried again until the wallet changes.
      lastSent = state;
      emitWalletEvent({ type: "sync_too_large" });
      return;
    }
    bridge.sendSync(payload, "snap");
    addToLog(payload, entry, 0);
    lastSent = state;
    localStorage.setItem(SYNC_SEQ_KEY, String(seq));
    if (myClaim && entry.claim === myClaim) wroteUnderClaim = true;
  }).catch(() => {});
  return publishing;
}

// A change on the device holding the wallet: its copy follows shortly,
// one at a time as the host asks (`sendUpdateInterval`).
function noteChange() {
  if (syncMode !== "active" || syncTimer) return;
  if (currentState() === lastSent) return;
  const interval = Math.max(Number(globalThis.webxdc?.sendUpdateInterval) || 0, 1500);
  syncTimer = setTimeout(() => {
    syncTimer = null;
    if (syncMode === "active") publishSnapshot();
  }, interval);
}

async function postClaim() {
  const key = await currentSyncKey();
  const entries = await syncEntries(key);
  const top = winnerOf(entries);
  // After any `gone` marker too: a wallet restored from deleted words holds
  // it again.
  const gone = entries.filter((e) => e.t === "gone").map((e) => (Number(e.at) || 0) + 1);
  const entry = { t: "claim", v: 1, dev: syncDevice(), at: Math.max(Date.now(), (top?.at ?? 0) + 1, ...gone) };
  const payload = await sealSync(key, entry);
  bridge.sendSync(payload, "claim");
  addToLog(payload, entry, 0);
  myClaim = claimId(entry);
  wroteUnderClaim = false;
}

// Take a copy in as this device's wallet: the app's state, then the
// keyfile, then the wallet opened again from it if one is open. What this
// device had staged is dropped: the copy says which pushes are still to do.
async function adopt(snap) {
  await ensureReady();
  await serialized(async () => {
    for (const key of SYNC_KEYS) {
      const value = snap.local?.[key];
      if (typeof value === "string") localStorage.setItem(key, value);
      else localStorage.removeItem(key);
    }
    // The pushes start again from where the copy left them.
    localStorage.setItem(PUSH_PENDING_KEY, "[]");
    if (Number.isSafeInteger(snap.pushes)) {
      localStorage.setItem(SYNC_BASE_KEY, JSON.stringify({ count: snap.pushes, pending: Array.isArray(snap.pending) ? snap.pending : [] }));
    }
    // The chat's newer copy of this same wallet replaces the one stored.
    GlassWallet.import_keyfile(hexToBytes(snap.keyfile), true);
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    if (wallet) {
      const previous = wallet;
      load(await GlassWallet.open(network));
      previous.free?.();
    }
  });
  localStorage.setItem(SYNC_SEQ_KEY, String(snap.seq));
  lastSent = stateOf(snap);
  emitWalletEvent({ type: "wallet_reloaded" });
}

// Before the stored wallet opens: the chat's newest copy, when another
// device moved the wallet on since this one held it.
async function syncBeforeOpen() {
  try {
    await bridge.replayed?.();
    const key = await currentSyncKey();
    if (!key) return;
    const latest = latestState(await syncEntries(key));
    if (!latest) return;
    if (latest.seq > mySeq()) await adopt(latest);
    else if (latest.dev === syncDevice()) lastSent = stateOf(latest);
  } catch {}
}

// This device works now: it handles the pushes nobody handled, runs its
// cycle and keeps the chat's copy current. Unless a newer claim came in
// meanwhile, which another device holds.
async function becomeActive() {
  const top = winnerOf(syncLog.map((item) => item.entry).filter(Boolean));
  if (myClaim && top && claimId(top) !== myClaim) {
    myClaim = null;
    setSyncMode("follower");
    return;
  }
  setSyncMode("active");
  feedPushes();
  if (wallet) {
    // Requests issued ahead were cleared with a copy taken in.
    if (!issued().length) await serialized(() => issueAhead(wallet)).catch(() => {});
    settleProofs().catch(() => {});
    startBackground();
  }
  if (currentState() !== lastSent) noteChange();
}

function waitHandover() {
  return new Promise((resolve) => {
    const done = () => {
      handoverArrived = null;
      resolve();
    };
    handoverArrived = done;
    setTimeout(done, HANDOVER_MS);
  });
}

// After the app opens its stored or unlocked wallet: this device takes it.
// When it held the wallet last, at once; else it claims it and waits a
// moment for the last holder to hand over its final state.
async function takeHold() {
  try {
    await bridge.replayed?.();
    const key = await currentSyncKey();
    const entries = await syncEntries(key);
    // Telegram: the account may have moved on to another wallet, or deleted
    // this one on another device, while this device was closed.
    const why = displacement();
    if (why) return await displace(why);
    const top = winnerOf(entries);
    if (top && top.dev === syncDevice()) {
      myClaim = claimId(top);
      wroteUnderClaim = entries.some((e) => e.t === "snap" && e.claim === myClaim);
      return await becomeActive();
    }
    await postClaim();
    if (!top) return await becomeActive();
    setSyncMode("claiming");
    await waitHandover();
    if (syncMode === "claiming") await becomeActive();
  } catch {
    // The chat's copy is out of reach: the wallet still works here.
    if (syncMode === "none" || syncMode === "claiming") await becomeActive().catch(() => {});
  }
}

// A wallet made or restored here: it holds the wallet with what it has,
// and the chat's copy starts from it.
async function holdFresh() {
  if (!BRIDGE) return;
  try {
    await bridge.replayed?.();
    await postClaim();
    lastSent = null;
    await publishSnapshot();
  } catch {}
  await becomeActive();
}

// The device showing the wallet takes it over (Use here, or any action
// that changes it).
function takeOver() {
  if (syncMode !== "follower") return Promise.resolve();
  takingOver ??= (async () => {
    await postClaim();
    setSyncMode("claiming");
    await waitHandover();
    if (syncMode === "claiming") await becomeActive();
  })().finally(() => {
    takingOver = null;
  });
  return takingOver;
}

// A newer claim from another device: finish what is in flight, write the
// last state for it, then follow.
async function handOver(to) {
  const wasActive = syncMode === "active";
  setSyncMode("handing");
  stopBackground();
  if (syncTimer) clearTimeout(syncTimer);
  syncTimer = null;
  await queue;
  await publishing;
  if (wasActive) await publishSnapshot({ handover: to });
  myClaim = null;
  setSyncMode("follower");
  const latest = latestState(syncLog.map((item) => item.entry).filter(Boolean));
  if (latest && latest.seq > mySeq() && latest.dev !== syncDevice()) await adopt(latest);
}

async function reactTo(entry) {
  if (syncMode === "none") return;
  const entries = syncLog.map((item) => item.entry).filter(Boolean);
  if (entry.t === "claim") {
    const top = winnerOf(entries);
    if (claimId(top) !== myClaim && top?.dev !== syncDevice() && (syncMode === "active" || syncMode === "claiming")) {
      await handOver(claimId(top));
    }
    return;
  }
  if (entry.t !== "snap" || entry.dev === syncDevice()) return;
  if (syncMode === "follower") {
    if (latestState(entries) === entry && entry.seq > mySeq()) await adopt(entry);
  } else if (myClaim && entry.handover === myClaim && !wroteUnderClaim && entry.seq > mySeq()) {
    // The last holder's final state, for this device's claim.
    await adopt(entry);
    handoverArrived?.();
  }
}

function onSyncUpdate(payload, serial) {
  const item = addToLog(payload, undefined, serial);
  if (!item) return;
  syncChain = syncChain
    .then(async () => {
      const key = await currentSyncKey();
      if (!key) return;
      if (item.entry === undefined) item.entry = await openSync(key, payload).catch(() => null);
      if (TG && syncMode !== "none" && syncMode !== "displaced") {
        await syncEntries(key);
        const why = displacement();
        if (why) return await displace(why);
      }
      if (item.entry) await reactTo(item.entry);
    })
    .catch(() => {});
}

// Telegram: one Telegram account has one wallet at a time. A device whose
// wallet is no longer the account's (`displacedBy`) steps aside: no cycle,
// no copies, and the bot's mailbox left to the account's wallet, which
// would otherwise lose messages this one cannot open. It shows its wallet,
// and offers to remove it from this device, or (when another wallet holds
// the account) to take the account back.
function displacement() {
  if (!TG) return null;
  return displacedBy(syncLog.map((item) => ({ entry: item.entry, kind: item.payload?.k })));
}

async function displace(why) {
  displaced = why;
  if (syncMode === "displaced") return;
  setSyncMode("displaced");
  bridge.standAside?.(true);
  myClaim = null;
  stopBackground();
  if (syncTimer) clearTimeout(syncTimer);
  syncTimer = null;
  await queue;
  emitWalletEvent({ type: "wallet_displaced", why });
}

function walletDisplaced() {
  return syncMode === "displaced" ? displaced : null;
}

// Use this wallet here (Telegram, another wallet holding the account): it
// claims the account again, and the other wallet's devices step aside.
async function useWalletHere() {
  if (syncMode !== "displaced" || displaced !== "other") return;
  displaced = null;
  bridge.standAside?.(false);
  await postClaim();
  // The cloud's copies are the other wallet's: this one writes its own.
  lastSent = null;
  await becomeActive();
}

// A device with no wallet of its own opens the chat's with the 12 words:
// the newest copy becomes its wallet, and it takes the wallet over.
async function unlockSynced(words) {
  if (!BRIDGE) throw new Error("Only the chat wallet opens from a chat");
  await ensureReady();
  await bridge.replayed?.();
  if (hasStoredWallet()) throw new Error("This app holds a wallet already");
  const key = await syncKey(words);
  const entries = [];
  for (const item of syncLog) {
    const entry = await openSync(key, item.payload).catch(() => null);
    if (entry) entries.push((item.entry = entry));
  }
  const latest = latestState(entries);
  if (!latest) throw new Error("These words do not open this chat's wallet");
  syncKeyP = Promise.resolve(key);
  await adopt(latest);
  await openStored();
  void takeHold();
  return { mnemonic: GlassWallet.stored_mnemonic() || "" };
}

// Wallet calls that change the wallet wait until this device holds it,
// and a device that only shows it takes it over first.
async function activeGate() {
  if (!BRIDGE || syncMode === "active" || !wallet) return;
  if (syncMode === "displaced") {
    throw new Error(displaced === "deleted" ? "This wallet was deleted on another device" : "Your Telegram account uses another wallet now");
  }
  if (syncMode === "follower") void takeOver();
  const end = Date.now() + 20000;
  while (syncMode !== "active") {
    if (Date.now() > end) throw new Error("The wallet is busy on your other device: try again in a moment");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

const gated =
  (fn) =>
  async (...args) => {
    await activeGate();
    return fn(...args);
  };

if (BRIDGE) {
  bridge.onSync(onSyncUpdate);
  setInterval(noteChange, SYNC_POLL_MS);
  // Closing or hiding the app: its copy goes now, not after the interval.
  const flush = () => {
    if (syncMode === "active" && currentState() !== lastSent) publishSnapshot();
  };
  document.addEventListener?.("visibilitychange", () => {
    if (document.visibilityState === "hidden") flush();
  });
  globalThis.addEventListener?.("pagehide", flush);
}

const gatedPayTo = gated(payTo);
const gatedPayMany = gated(payMany);
const gatedPayLightningInvoice = gated(payLightningInvoice);
const gatedCreateRequest = gated(createRequest);
const gatedCreateLightningInvoice = gated(createLightningInvoice);
const gatedRequestFrom = gated(requestFrom);
const gatedContactCard = gated(contactCard);
const gatedMint = gated(mint);
const gatedImportProof = gated(importProof);
const gatedReceive = gated(receive);
const gatedDeclineRequest = gated(declineRequest);
const gatedShareProof = gated(shareProof);
const gatedMakeContactLink = gated(makeContactLink);
const gatedRemoveContact = gated(removeContact);
const gatedRenameContact = gated(renameContact);
const gatedAcceptContactLink = gated(acceptContactLink);

export {
  DEMO_STARTING_BALANCE,
  FAUCET,
  backupError,
  faucetRequest,
  contactRequest,
  sendRequest,
  pay,
  takeWallet,
  cachedContactCard,
  coinProof,
  gatedContactCard as contactCard,
  contacts,
  gatedCreateLightningInvoice as createLightningInvoice,
  gatedCreateRequest as createRequest,
  courier,
  gatedDeclineRequest as declineRequest,
  inbox,
  pendingProofs as proofs,
  invite,
  gatedRequestFrom as requestFrom,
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
  gatedPayMany as payMany,
  gatedPayTo as payTo,
  transferCount,
  createWallet,
  walletElsewhere,
  onWalletElsewhere,
  walletSynced,
  onWalletSynced,
  unlockSynced,
  walletSyncMode,
  walletDisplaced,
  useWalletHere,
  takeOver,
  pickContact,
  scanCode,
  inviteFriends,
  gatedMakeContactLink as makeContactLink,
  gatedAcceptContactLink as acceptContactLink,
  myName,
  setMyName,
  readContactLink,
  shareContactLink,
  gatedRemoveContact as removeContact,
  gatedRenameContact as renameContact,
  telegramLinkFor,
  startContactLink,
  deleteWallet,
  ensureReady,
  exportKeyfile,
  restoreKeyfile,
  saveKeyfile,
  getBalance,
  getHistory,
  getSparkAddress,
  hasStoredWallet,
  storedIsUnreadable,
  gatedImportProof as importProof,
  initialize,
  gatedMint as mint,
  parseRequest,
  announce,
  gatedPayLightningInvoice as payLightningInvoice,
  gatedReceive as receive,
  setTransferMeta,
  gatedShareProof as shareProof,
  storedMnemonic,
  subscribeEvents,
  takeIssuedRequest,
  unlockStored,
};
