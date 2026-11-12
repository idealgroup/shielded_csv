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
//   wallet itself, in localStorage; the account without the seed is backed
//   up, encrypted, at the network's courier, so the 12 words alone restore it.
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
import wasmUrl from "../pkg/glass_wallet_bg.wasm";
import { startingBalance } from "./demo.js";
import { milestone } from "./metrics.js";
import { createPublicationRetries } from "./publication-retry.js";

const network = JSON.parse(document.getElementById("network").textContent);
// The courier this wallet's requests name: the network's by default, one
// the user set, or none (`null`), when payers hand proofs over by file.
// Kept as `{ courier }`; every courier set is kept too, since a payment to
// a request issued earlier is delivered to the courier that request named.
const COURIER_KEY = "glass_courier";
const COURIERS_KEY = "glass_couriers";
const DEFAULT_COURIER = network.courier ?? null;
const DEMO_STARTING_BALANCE = startingBalance(network);
// The faucet new users get coins from, if this network has one.
const FAUCET = network.faucet ?? null;
// The account's encrypted backup stays at the network's courier whichever
// courier the user names: it is where the words alone find it.
network.backup = DEFAULT_COURIER;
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
const BACKGROUND_MS = 4000;
// Where the wasm wallet keeps its keyfile (`KEYFILE_KEY` in crates/wallet-wasm).
const KEYFILE_KEY = "glass_wallet_keyfile";
// Per tab (sessionStorage): two tabs taking from one shared list could hand
// out one address twice. The list an older version kept for all tabs goes.
const NEXT_REQUEST_KEY = "glass_next_request";
localStorage.removeItem(NEXT_REQUEST_KEY);
// Under validator sequencing a block takes seconds, not a Bitcoin block, so
// the wallet looks for its payments' blocks more often.
const BACKGROUND_MS_VALIDATOR_SEQUENCED = 1000;

let wallet = null;
let ready = null;
let queue = Promise.resolve();
let backgroundTimer = null;
let backgroundRun = 0;
const eventSubscribers = new Set();
// Whether the wallet here is the user's, and so backed up: the one made
// ahead on the login screen is not until Create takes it (`takeWallet`).
let backups = false;
// Why the last backup failed, until one succeeds; null when it did not.
let backupFailure = null;
const publicationRetries = createPublicationRetries({
  storage: localStorage, network,
  changed: () => emitWalletEvent({ type: "publication_changed" }),
});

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

// A wallet made here (on the login screen, ahead of Create) is unused until
// a tab takes it as the user's (`takeWallet`): only then is it backed up, and
// until then a restore may replace it, as it may no other wallet. The mark
// is kept beside the shared keyfile, so every tab reads it alike under the
// lock; where it cannot be read, no wallet is replaced.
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
    ready = init({ module_or_path: new URL(wasmUrl, location.origin) }).catch((err) => {
      ready = null;
      throw err;
    });
  }
  await ready;
}

// Run `fn` after every earlier wallet call has finished, holding the lock.
function serialized(fn) {
  const call = () => locked(async () => {
    try {
      return await fn();
    } catch (e) {
      // Classify the refusal while this same wallet still holds the lock.
      // Neither another tab nor a replacement wallet can inherit its pause.
      if (wallet && e?.publisherCode === "PersistenceRequired") {
        publicationRetries.record(wallet, e);
      }
      throw e;
    }
  });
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
  wallet.set_clock(() => Math.floor(Date.now() / 1000));
  // The wasm defers each event to a microtask, which can run while the call
  // that raised it still holds the wallet: subscribers call back only through
  // the queue.
  wallet.subscribe(forwardEvent);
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
    if (document.visibilityState === "visible" || Date.now() - last > 3 * BACKGROUND_MS) {
      await cycle().catch(() => {});
      // Whatever changed since the last cycle, this one's changes included.
      if (backups) await backUp();
      localStorage.setItem(CYCLED_KEY, String(Date.now()));
    }
    const every = network.sequencing === "validator" ? BACKGROUND_MS_VALIDATOR_SEQUENCED : BACKGROUND_MS;
    if (run === backgroundRun) backgroundTimer = setTimeout(tick, every);
  };
  tick();
  emitWalletEvent({ type: "stream_connected" });
}

// Back the wallet up; why it failed is kept (`backupError`) until an upload
// succeeds.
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

// Why the wallet is not backed up, or null.
function backupError() {
  return backupFailure;
}

// Create, a gift link or a page opening the stored wallet takes it as the
// user's: it is backed up, and no restore replaces it. Whether it was still
// unused: another tab may have taken this browser's wallet first, or restored
// another over it, and then that is the wallet open here.
async function takeWallet() {
  backups = true;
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
// Ledger/account changes wait for ratcheting, but confirmed deliveries keep
// running even when publication or ratcheting fails. A failed delivery is
// retried on every cycle until it lands; the history shows "Not delivered"
// meanwhile. A payment with no courier is the user's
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
    if (!(await step(() => w.holds_receipt())) && !(await step(() => publicationRetries.failure(w)))) await step(() => w.publish()).catch(() => {});
    await step(() => w.ratchet()).catch(async (e) => {
      // A settled in-memory account whose save failed is not safe to deliver
      // from. Only an unchanged pending account can continue maintenance.
      if (!(await step(() => w.ratchet_pending()))) throw e;
    });
  }
  if (await step(() => w.ratchet_pending())) {
    // Tell the payees, once the publisher's receipt is in hand.
    await step(() => w.announce()).catch(() => {});
  }
  // These service calls still enforce the pending-publication guard. A refused
  // ledger update or receive must not prevent delivering older settled coins.
  // Confirmed payments' proofs come from the saved wallet alone, so they are
  // delivered even when the ledger state cannot move up.
  await step(() => w.update_ledger_state()).catch(() => {});
  const history = await step(() => w.history());
  for (const t of history.filter((t) => t.direction === "sent" && ["confirmed", "delivery_failed"].includes(t.status) && t.courier)) {
    try {
      await step(() => w.deliver(BigInt(t.id), { courier: t.courier }));
    } catch {
      if (wallet !== w) return;
      emitWalletEvent({ type: "delivery_failed", transfer_id: String(t.id) });
    }
  }
  const couriers = couriersUsed();
  if (couriers.length) {
    // Payments announced and requests sent to this wallet, the newest
    // request too, since the wallet keeps only so many.
    const mail = () => step(() => `${w.incoming().length} ${w.requests().at(-1)?.request}`);
    const before = await mail();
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
    if ((await mail()) !== before) emitWalletEvent({ type: "mail_arrived" });
  }
}

// Explicit operator-recovery retry. Keep a permanent pause on another refusal
// or a transport failure; clear it only after submission succeeds.
function retryPublication() {
  return serialized(async () => {
    const w = requireWallet();
    if (!w.ratchet_pending()) return;
    const published = await w.publish();
    publicationRetries.clear(w);
    return published;
  });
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

// `ahead`: made on the login screen before the user chooses (`createWallet`).
async function createFresh(ahead, mint) {
  // Clearing the keyfile would lose its balance: a stored wallet is replaced
  // only by a saved file (`restoreKeyfile`), or by a new one when this app
  // cannot read it.
  if (hasStoredWallet() && !storedUnreadable) throw new Error("This browser holds a wallet already");
  await ensureReady();
  return serialized(async () => {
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
    // Demo bootstrap: there is no bridge yet, so a new wallet starts funded.
    if (mint && DEMO_STARTING_BALANCE > 0) await wallet.mint(BigInt(DEMO_STARTING_BALANCE));
    await issueAhead(wallet);
    return created;
  });
}

// Unlock: the stored wallet when its words match, else the wallet the words
// backed up at the courier (`restored`).
async function initialize(mnemonic) {
  const stored = await storedMnemonic();
  const words = (mnemonic || stored).trim();
  if (!words) {
    throw new Error("mnemonic is required");
  }
  const restored = !(stored && words === stored);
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
// background.
async function restoreKeyfile(file) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  await ensureReady();
  await serialized(async () => {
    const replace = await storedUnused();
    try {
      GlassWallet.import_keyfile(bytes, replace);
    } catch (e) {
      throw refusal(e);
    }
    if (replace) await sharedRecord(UNUSED, null);
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    attach(await GlassWallet.open(network));
    await issueAhead(wallet);
  });
  backups = true;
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

// A new wallet, unused until Create or a gift link takes it (`takeWallet`): on
// the login screen it is made before the user chooses (`ahead`). `mint`:
// whether it gets the starting coins.
async function createWallet({ ahead = false, mint = true } = {}) {
  await ensureReady();
  try {
    const created = await createFresh(ahead, mint);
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
  backups = true;
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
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
  return { unlocked: true };
}

async function getBalance() {
  const available = await serialized(() => Number(requireWallet().balance()));
  return { available, owned: available, incoming: 0 };
}

// A time a courier lists may be anything; one that is no Unix time would make
// toISOString throw and freeze the Activity refresh.
function isoTime(seconds) {
  const date = new Date(Number(seconds) * 1000);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
}

async function getHistory(limit = 20) {
  const { history, receipt, incoming, requests, publicationFailure } = await serialized(() => {
    const w = requireWallet();
    return { history: w.history(), receipt: w.holds_receipt(), incoming: w.incoming(), requests: w.requests(), publicationFailure: publicationRetries.failure(w) };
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
    created: isoTime(i.timestamp) ?? new Date().toISOString(),
    memo: "Not yet in balance",
  }));
  const transfers = history.map((t) => {
    const incoming = t.direction === "received";
    return {
      id: String(t.id),
      direction: incoming ? "INCOMING" : "OUTGOING",
      amount: Number(t.amount),
      status: ["confirmed", "delivered", "delivery_failed"].includes(t.status) ? "COMPLETED" : "PENDING",
      courier: t.courier ?? null,
      counterparty: t.counterparty,
      // The key the sigil finalising a sent payment exposes: public, on
      // chain, and how the explorer finds this wallet's own sigils.
      nullifier: t.nullifier ?? null,
      type: "TRANSFER",
      created: t.timestamp ? isoTime(t.timestamp) : null,
      memo: t.status === "delivery_failed"
        ? "Not delivered, retrying"
        : t.status === "confirmed" && !t.courier && !incoming
          ? "Share the proof"
          : t.status === "l2_confirmed"
            ? "L2 confirmed"
            : t.status === "published" && receipt
              ? "Preconfirmed"
              : null,
    };
  });
  // Requests sent to this wallet, found in its mailboxes this session.
  const requested = requests.map((r) => ({
    request: r.request,
    address: r.address,
    signer: r.signer ?? null,
    amount: r.amount ? Number(r.amount) : null,
    memo: r.memo ?? "",
    created: isoTime(r.timestamp) ?? new Date().toISOString(),
    paid: r.paid,
  }));
  return { transfers: [...announced, ...transfers].slice(0, limit), requested, publicationFailure };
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

async function issueRequest(w) {
  // Under the courier set now, should it have changed while this waited.
  const request = withCourier(await w.new_request(undefined, undefined));
  keepIssued([...issued(), request]);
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
  const request = await serialized(() => requireWallet().new_request(undefined, undefined));
  return {
    id: request,
    encoded_invoice: request,
    amount_sats,
  };
}

// The request the faucet pays, its welcome and Get coins alike: on one
// address of this wallet's, kept in this browser, so that all the faucet
// pays shows under one contact (main.jsx names it). A fresh one when the
// kept one is not this wallet's (another has replaced it). It names this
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
// remember it at once. The requests issued ahead are rewritten to name it,
// on the same addresses, once the wasm has loaded (the menu is live before),
// which the returned promise waits for; the wallet itself takes it up in its
// queue, behind whatever the background cycle is doing.
function setCourier(url) {
  const chosen = url ? url.replace(/\/+$/, "") : null;
  network.courier = chosen;
  localStorage.setItem(COURIER_KEY, JSON.stringify({ courier: chosen }));
  if (chosen) localStorage.setItem(COURIERS_KEY, JSON.stringify(couriersUsed()));
  return ensureReady().then(() => {
    try {
      const { request, requests = [request], chain } = JSON.parse(sessionStorage.getItem(NEXT_REQUEST_KEY));
      if (chain === network.chain) keepIssued(requests.filter(Boolean).map(withCourier));
    } catch {}
    serialized(() => requireWallet().set_courier(chosen ?? undefined)).catch(() => {});
  });
}

// A payment request for `amount` (none: any amount), with an optional note the payer sees, on
// a fresh address of its own: a payment to that address answers it. The
// request issued ahead takes them at once when there is one.
function createRequest(amount, memo) {
  const ahead = takeIssuedRequest();
  if (ahead) return Promise.resolve(GlassWallet.with_terms(network, ahead, amount ? BigInt(amount) : undefined, memo || undefined));
  return serialized(async () =>
    withCourier(await requireWallet().new_request(amount ? BigInt(amount) : undefined, memo || undefined)),
  );
}

// `request` as a contact card hands it out: naming the courier requests name
// now or, with none, this network's, so requests sent to it arrive, and
// carrying the key the requests this wallet sends are signed by. Every
// courier chosen stays pulled from, so one an older card named still is.
function contactRequest(request) {
  return serialized(() => requireWallet().contact_card(request, network.courier ?? DEFAULT_COURIER ?? undefined));
}

// Ask a contact to pay `request`, signed by the key on this wallet's
// contact card: posted to the courier the contact's request `to` names, in
// its address's mailbox.
function sendRequest(to, request) {
  return serialized(() => requireWallet().send_request(to, request));
}

// Tell the payees of the pending payment, once the publisher's receipt is
// in hand. The app calls it after a send has shown, since it waits in the
// wallet queue for the courier; the background cycle tries again.
function announce() {
  return serialized(() => requireWallet().announce()).catch(() => {});
}

// `{ address, courier, amount, memo }` of a request, or a bare address;
// throws for anything else. Outside the wallet queue: a pasted request is
// read at once, not after the background cycle's network calls, and needs
// only the wasm, not an open wallet.
async function parseRequest(request) {
  await ensureReady();
  return GlassWallet.parse_request(network, String(request || "").trim());
}

// Pay one request. Published at once; the background cycle ratchets and
// delivers the proof — to the request's courier, else as a download — once it
// is on the ledger. Returns the payment's id.
async function pay(request, sats) {
  if (!request) throw new Error("a payment request is required");
  const amount = Number(sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
  const to = String(request).trim();
  const parsed = await parseRequest(to);
  const payment = await serialized(() =>
    requireWallet().pay([{ to, amount, download: !parsed.courier }], 0),
  );
  return String(payment.ids[0]);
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
  return payment.ids.map(String);
}

function subscribeEvents(listener) {
  if (typeof listener !== "function") return () => {};
  eventSubscribers.add(listener);
  return () => {
    eventSubscribers.delete(listener);
  };
}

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

// Gifts: a throwaway account the giver pays and whose secret travels in a
// link (docs/wallet.md#gifts). Both sides use the network's own courier, the
// one a link's reader has too, not the one this browser chose.
const PENDING_GIFT_KEY = "glass_pending_gift"; // Earlier versions kept one secret here.
const PENDING_GIFT_PREFIX = "glass_pending_gift_";
const GIFT_SECRET = /^[0-9a-f]{32}$/i;
// How long a gift is waited for: the giver's payment has to land first.
const GIFT_WAIT_MS = 15 * 60 * 1000;
const GIFT_RETRY_MS = 5000;

function isGiftSecret(value) {
  return GIFT_SECRET.test(String(value || ""));
}

// Pay `sats` to a new gift account; returns its secret. Published at once, the
// background cycle delivers the proof. A payment made but not confirmed
// published still counts: the secret is the link to hand out. `onSecret`
// hears the secret before anything is paid, so the caller can keep it.
async function giveGift(sats, onSecret) {
  const amount = Number(sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("an amount is required");
  if (!DEFAULT_COURIER) throw new Error("This network has no courier to send a gift through");
  await ensureReady();
  const secret = GlassWallet.gift_secret();
  onSecret(secret);
  return serialized(async () => {
    // Keep the baseline, payment and failure check in one wallet turn.
    // Another tab's unrelated payment must not look like this gift's send.
    const w = requireWallet();
    const sent = () => w.history().filter((t) => t.direction === "sent").length;
    const before = sent();
    try {
      await w.give(secret, DEFAULT_COURIER, BigInt(amount), 0);
    } catch (e) {
      // The link remains saved, but the permanent refusal must reach the
      // serialized turn so it records the pause and the UI shows the reason.
      if (e?.publisherCode === "PersistenceRequired") throw e;
      let after;
      try {
        after = sent();
      } catch {
        // The outcome is unknown. Surface the original error; the giver's
        // saved entry remains available rather than claiming success.
        throw e;
      }
      if (after <= before) throw e;
    }
    return secret;
  });
}

// Each gift has its own recovery entry. Different gifts never overwrite or
// remove one another, even across tabs; the per-address sweep lock below
// protects the gift account's signed state.
function pendingGifts() {
  try {
    const secrets = [];
    const legacy = localStorage.getItem(PENDING_GIFT_KEY);
    if (isGiftSecret(legacy)) secrets.push(legacy);
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (!key?.startsWith(PENDING_GIFT_PREFIX)) continue;
      const secret = localStorage.getItem(key);
      if (isGiftSecret(secret)) secrets.push(secret);
    }
    return [...new Set(secrets)];
  } catch {
    return [];
  }
}

function rememberGift(secret) {
  localStorage.setItem(`${PENDING_GIFT_PREFIX}${GlassWallet.gift_address(secret)}`, secret);
}

function forgetGift(secret) {
  localStorage.removeItem(`${PENDING_GIFT_PREFIX}${GlassWallet.gift_address(secret)}`);
  if (localStorage.getItem(PENDING_GIFT_KEY) === secret) localStorage.removeItem(PENDING_GIFT_KEY);
}

// Where a gift stands, read from the ledger and the courier alone (no
// account is made, nothing is stored): `{ status, amount }`, `status`
// "claimed", "ready" (its coin proof is at the courier, for `amount`) or
// "not_ready".
async function giftStatus(secret) {
  await ensureReady();
  return GlassWallet.gift_status({ ...network, courier: DEFAULT_COURIER }, secret);
}

const claiming = new Map();

// Sweep the gift `secret` into the open wallet and credit it. `onProgress`
// hears "waiting" (the gift has not arrived) and "sweeping". Retries until
// the gift arrives or is waited for long enough. One claim per secret.
// Resolves `{ alreadyReceived: true }` for a gift swept before, which needs
// no retry.
function claimGift(secret, onProgress = () => {}) {
  if (!claiming.has(secret)) {
    claiming.set(
      secret,
      sweepGift(secret, onProgress).finally(() => claiming.delete(secret)),
    );
  }
  return claiming.get(secret);
}

async function sweepGift(secret, onProgress) {
  await ensureReady();
  if (!DEFAULT_COURIER) throw new Error("This network has no courier to receive a gift through");
  rememberGift(secret);
  const issued = takeIssuedRequest() ?? (await createLightningInvoice()).encoded_invoice;
  const request = GlassWallet.with_courier(network, issued, DEFAULT_COURIER);
  // Tabs sweep one at a time: the account signs its state once, and a second
  // tab then finds the first one's keyfile.
  const lockName = `glass-gift-${GlassWallet.gift_address(secret)}`;
  let delivered = false;
  let alreadyReceived = false;
  const sweep = () => {
    const body = async () => {
      // Read under the gift lock: another tab may have started its sweep
      // while this one waited. Its saved keyfile must survive until credit.
      const resuming = localStorage.getItem(`glass_gift_${GlassWallet.gift_address(secret)}`) !== null;
      if (!resuming && (await giftStatus(secret).catch(() => null))?.status === "claimed") {
        alreadyReceived = true;
        return true;
      }
      const result = await GlassWallet.sweep_gift({ ...network, courier: DEFAULT_COURIER }, secret, request, 120_000);
      if (!result.delivered) return false;
      delivered = true;
      if (!result.coin) throw new Error("The gift's delivered payment has no coin identifier");
      onProgress("receiving");
      const credited = await serialized(async () => {
        const w = requireWallet();
        const received = () => w.history().some((t) => t.direction === "received" && t.coin === result.coin);
        // A background pull or another tab may have credited it already.
        if (received()) return true;
        try {
          w.set_courier(DEFAULT_COURIER);
          await w.receive();
        } finally {
          w.set_courier(network.courier ?? undefined);
        }
        return received();
      });
      if (!credited) throw new Error("Gift delivered; waiting for your wallet to verify it");
      // Retain the gift keyfile until credit is verified, including across
      // reloads after delivery. The next retry must identify the same coin.
      GlassWallet.clear_gift(secret);
      return true;
    };
    return navigator.locks ? navigator.locks.request(lockName, body) : body();
  };
  const deadline = Date.now() + GIFT_WAIT_MS;
  for (;;) {
    try {
      onProgress("sweeping");
      if (await sweep()) break;
      if (Date.now() > deadline) throw new Error("This gift is still landing. Open the link again to finish receiving it.");
    } catch (e) {
      // Operator action cannot be recovered by polling. Keep the gift's
      // saved account and recovery entry for a later explicit claim.
      if (e?.publisherCode === "PersistenceRequired") throw e;
      if (e?.giftCode === "AlreadySwept") {
        try {
          forgetGift(secret);
        } catch {}
        return { alreadyReceived: true };
      }
      if (Date.now() > deadline) {
        const empty = e?.giftCode === "NothingToSweep";
        if (empty) forgetGift(secret);
        throw new Error(empty ? "This gift has not arrived, or its 7 days at the courier are up" : e?.message || String(e));
      }
      onProgress(delivered ? "receiving" : "waiting");
    }
    await new Promise((resolve) => setTimeout(resolve, GIFT_RETRY_MS));
  }
  try {
    forgetGift(secret);
  } catch {}
  return { alreadyReceived };
}

ensureReady().catch(() => {});

export {
  DEMO_STARTING_BALANCE,
  FAUCET,
  backupError,
  coinProof,
  createLightningInvoice,
  createRequest,
  courier,
  checkCourier,
  setCourier,
  withCourier,
  payMany,
  transferCount,
  createWallet,
  faucetRequest,
  giftStatus,
  giveGift,
  isGiftSecret,
  pendingGifts,
  restoreKeyfile,
  retryPublication,
  saveKeyfile,
  getBalance,
  getHistory,
  hasStoredWallet,
  storedIsUnreadable,
  importProof,
  initialize,
  parseRequest,
  announce,
  claimGift,
  contactRequest,
  sendRequest,
  pay,
  shareProof,
  takeWallet,
  storedMnemonic,
  subscribeEvents,
  takeIssuedRequest,
  unlockStored,
};
