// The browser wallet over the Glass Coins wasm package (client/pkg, built
// from the glass-wallet-wasm crate). The surface
// is the one the app already speaks — a Lightning-shaped API — mapped onto
// Glass Coins:
//
// - an "invoice" is a payment request (`tscsv1…`, see docs/protocol.md) on a
//   fresh address, naming this wallet's courier from network.json (which
//   index.html carries inline);
// - paying it publishes a coin and hands it over pending the sigil, through
//   the request's courier or a download. The recipient completes its proof
//   once the sigil lands; the sender's background cycle retries failed
//   handoffs and separately ratchets its account on the publication;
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
import { isFaucetProvider } from "./faucet-providers.js";
import { milestone } from "./metrics.js";
import { createPublicationRetries } from "./publication-retry.js";
import { createWalletDriver } from "./wallet-driver.js";
import { createWithdrawals } from "./withdraw.js";
import { createGiftClaims, isGiftSecret } from "./gift-claims.js";
import { createWalletMetadata } from "./wallet-metadata.js";
import { removalGuard } from "./previous-network.js";

const network = JSON.parse(document.getElementById("network").textContent);
// Browser-only UI metadata belongs to the public wallet identity and pinned
// network. Keyfiles and signed payment state remain in their existing stores.
const metadata = createWalletMetadata({
  storage: localStorage,
  scope: [network.chain, network.publisher_key, network.validator, network.sequencing],
  transact: (change) => serialized(change),
});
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
const { serialized, requireWallet, cycle, retryPublication, pay, payMany, giveGift, getHistory } = createWalletDriver({
  locked, getWallet: () => wallet, publicationRetries, network, couriersUsed,
  emitWalletEvent, parseRequest, ensureReady, defaultCourier: DEFAULT_COURIER,
  giftSecret: () => GlassWallet.gift_secret(),
  walletIdentity: () => metadata.identity,
});
const { pendingGifts, giftAddress, givenHere, locateGiven, giftStatus, claimGift } = createGiftClaims({
  storage: localStorage, network, defaultCourier: DEFAULT_COURIER,
  walletDriver: { serialized, requireWallet }, ensureReady, glassWallet: GlassWallet,
  takeRequest: takeIssuedRequest, createInvoice: createLightningInvoice,
  withGiftLock: (name, body) => navigator.locks ? navigator.locks.request(name, body) : body(),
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

// Whether this browser has no IndexedDB at all. No tab shares a copy then,
// and this tab's localStorage holds the only one. A store that is there and
// does not open, or does not read, says no such thing: another tab may have
// saved a newer keyfile in it, even another wallet's.
const sharedMissing = (() => {
  try {
    return typeof indexedDB === "undefined" || indexedDB === null;
  } catch {
    return true;
  }
})();

// The store, opened once and kept. An open that fails is tried again by the
// next use, and so is one whose connection the browser has since closed.
let sharedOpen = null;
function sharedStore() {
  if (sharedMissing) return Promise.reject(new Error("This browser has no IndexedDB"));
  if (!sharedOpen) {
    const opening = new Promise((resolve, reject) => {
      const open = indexedDB.open("glass-wallet", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("keyfile");
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    }).then((db) => {
      const closed = () => {
        if (sharedOpen === opening) sharedOpen = null;
      };
      db.onclose = closed;
      db.onversionchange = () => {
        db.close();
        closed();
      };
      return db;
    });
    opening.catch(() => {
      if (sharedOpen === opening) sharedOpen = null;
    });
    sharedOpen = opening;
  }
  return sharedOpen;
}

// A record kept there: the keyfile (`"latest"`) or the mark of an unused
// wallet (`UNUSED`); `write` puts it, or with `null` deletes it.
function sharedRecord(key, write) {
  return sharedStore().then(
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

// Whether `latest`, the keyfile shared between tabs, is newer than `stored`,
// this tab's localStorage copy at count `seq`: another tab saved it since
// this tab's localStorage last heard.
function sharedIsNewer(latest, stored, seq) {
  return Boolean(latest) && latest.hex !== stored && latest.seq > seq;
}

// The keyfile shared between tabs, as every wallet call and every check of
// the stored wallet starts by reading it; `undefined` when none is shared,
// as in a browser without IndexedDB. A store that does not open or read is
// tried a few times, and then this throws: the copy there may be newer than
// this tab's, and nothing may be done or shown on the strength of this
// tab's until it is read.
const SHARED_READS = 3;
async function readShared() {
  if (sharedMissing) return undefined;
  for (let attempt = 1; ; attempt++) {
    try {
      return await sharedRecord("latest");
    } catch {
      if (attempt >= SHARED_READS) {
        throw Object.assign(new Error("Could not read the saved wallet. Try again."), { code: "WalletUnreconciled" });
      }
    }
  }
}

// The keyfile the wallet's lock would open now: the newer of this tab's
// localStorage copy and the one shared between tabs, as `locked` settles
// them, without taking the lock or writing either. `null` when none is
// stored. Throws when the shared copy cannot be read: it may be the newer.
async function newestKeyfile() {
  const latest = await readShared();
  const stored = localStorage.getItem(KEYFILE_KEY);
  const seq = Number(localStorage.getItem(SEQ_KEY)) || 0;
  return sharedIsNewer(latest, stored, seq) ? latest.hex : stored;
}

// Run `fn` holding the wallet's lock, on the latest keyfile: when another
// tab has saved since, the wallet is opened again from what it saved first.
//
// `fn` does not run at all while the shared copy cannot be read
// (`readShared` throws). This tab's copy may then be older than the one
// there, or a wallet another tab has replaced: a call run on it could sign
// and publish from state another tab has moved on from, hand out an address
// of a wallet no longer here, and save a keyfile the newer one then
// replaces, losing what the call had to keep to finish a payment.
function locked(fn) {
  const body = async () => {
    const latest = await readShared();
    let seq = Number(localStorage.getItem(SEQ_KEY)) || 0;
    if (latest && latest.hex !== localStorage.getItem(KEYFILE_KEY)) {
      if (sharedIsNewer(latest, localStorage.getItem(KEYFILE_KEY), seq)) {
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
      load(await previous.reopen());
      previous.free();
      emitWalletEvent({ type: "wallet_reloaded" });
    }
    loaded = before;
    // Metadata activation may have failed while this keyfile still opened.
    // Retry under the wallet lock, including after another tab changed only
    // the metadata generation or storage recovered without a keyfile change.
    if (wallet) metadata.activate(wallet.identity());
    try {
      return await fn();
    } finally {
      const now = localStorage.getItem(KEYFILE_KEY);
      loaded = now;
      // A wallet cleared and not made again is not shared: it would leave
      // the other tabs nothing to open.
      if (now !== null && (now !== before || (!latest && !sharedMissing))) {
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
  metadata.activate(instance.identity());
  wallet = instance;
  wallet.set_clock(() => Math.floor(Date.now() / 1000));
  // The wasm defers each event to a microtask, which can run while the call
  // that raised it still holds the wallet: subscribers call back only through
  // the queue.
  wallet.subscribe(forwardEvent);
}

// Cleanup runs against the same latest keyfile as wallet calls. A retry in
// an older tab must reconcile a replacement before retiring UI metadata.
async function cleanupMetadata() {
  return serialized(() => {
    metadata.activate(requireWallet().identity());
    return metadata.cleanup();
  });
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
  // cannot read it. One of another network is not replaced here either: the
  // user removes it first (`discardPreviousNetworkWallet`).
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
      GlassWallet.import_keyfile(network, bytes, replace);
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
  return shareKeyfile(bytes, `shielded-csv-wallet-${new Date().toISOString().slice(0, 10)}.wallet`);
}

// The stored wallet of another network (`storedIsOtherNetwork`) as a file,
// without opening it: the same bytes `saveKeyfile` gives for an open wallet,
// named as the previous network's. Read and checked synchronously, so the
// share sheet opens within the tap (the wasm is in: the failed open loaded
// it). Another tab may have replaced it since: a wallet of this network is
// not saved under that name. Storage is read once: another tab can write
// between two reads, so the text read here is what is checked, what the
// file's bytes are decoded from, and the revision recorded as saved.
async function savePreviousNetworkKeyfile() {
  const revision = localStorage.getItem(KEYFILE_KEY);
  const bytes = storedOtherNetwork && revision !== null ? GlassWallet.previous_network_keyfile(network, revision) : null;
  if (!bytes) throw new Error("This browser's wallet has changed: reload to open it");
  // It counts as saved only once the file is handed over: a share sheet the
  // user closes saves nothing, and leaves whatever was saved before as the
  // last file they have.
  const handed = await shareKeyfile(bytes, `shielded-csv-wallet-previous-network-${new Date().toISOString().slice(0, 10)}.wallet`);
  if (handed) previousRemoval.saved(revision);
}

// Whether the file was handed over: shared, or its download started. Not
// when the user closed the share sheet.
async function shareKeyfile(bytes, name) {
  const file = new File([bytes], name, { type: "application/octet-stream" });
  if (navigator.canShare?.({ files: [file] })) {
    try {
      await navigator.share({ files: [file] });
      return true;
    } catch (e) {
      if (e.name === "AbortError") return false;
    }
  }
  const url = URL.createObjectURL(file);
  const link = document.createElement("a");
  link.href = url;
  link.download = file.name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  return true;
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

// A stored wallet made on another network: the one this app ran before a
// restart. It reads, but does not open here, and its coins cannot be spent
// on this network. Unlike an unreadable one it is a whole wallet the user
// may want to keep, so nothing replaces it by itself: Create, a gift link
// and a restore refuse as for any wallet stored here, and only the user's
// explicit choice (`discardPreviousNetworkWallet`) removes it.
let storedOtherNetwork = false;
// The revision of it the user saved or agreed to remove (previous-network.js).
const previousRemoval = removalGuard();

function storedIsOtherNetwork() {
  return storedOtherNetwork;
}

async function unlockStored() {
  backups = true;
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
  try {
    await openStored();
    await takeWallet();
  } catch (err) {
    // The shared copy could not be read, and nothing was opened: this tab's
    // copy, which may not be the latest, is not judged either.
    if (err?.code === "WalletUnreconciled") throw err;
    if (/keyfile is not a valid wallet/.test(String(err?.message || err))) {
      storedUnreadable = true;
      throw new Error("This wallet was saved by an older version of the app and can't be opened");
    }
    // Asked of the keyfile itself, not read from the message.
    let otherNetwork = false;
    try {
      otherNetwork = GlassWallet.stored_on_other_network(network);
    } catch {}
    if (otherNetwork) {
      storedOtherNetwork = true;
      throw new Error("This wallet is from before the network was restarted. Its coins can't be used on this network.");
    }
    throw err;
  }
  return { unlocked: true };
}

// Remove the stored wallet of another network from this browser, on the
// user's explicit choice, so it starts as one that never held a wallet: the
// login's Create, words and saved file then work as on a first visit. The
// keyfile is gone from here unless the user saved it
// (`savePreviousNetworkKeyfile`) or has its words. Checked again under the
// lock, which may have brought in another tab's wallet: one of this network
// is never removed, and neither is a newer revision of the previous one than
// the user saved or was warned about (`askToDiscardPreviousNetworkWallet`),
// which a tab still running that network's build can have saved since. The
// newest revision may be the copy shared between tabs alone, when this
// tab's storage has not heard of it and the lock could not read the shared
// copy to bring it in. So that copy is read again here, and has to be read:
// if it cannot be, or it is not the keyfile stored here, nothing is removed.
// The user asks to remove the previous network's wallet: before the warning
// is shown, the stored keyfile must be the one they saved, if they saved one.
function askToDiscardPreviousNetworkWallet() {
  previousRemoval.ask(localStorage.getItem(KEYFILE_KEY));
}

async function discardPreviousNetworkWallet() {
  await ensureReady();
  await serialized(async () => {
    // Read once, as in `savePreviousNetworkKeyfile`: the text checked is
    // the text compared with what the user saved.
    const stored = localStorage.getItem(KEYFILE_KEY);
    if (stored === null || !GlassWallet.previous_network_keyfile(network, stored)) {
      storedOtherNetwork = false;
      throw new Error("This browser holds a wallet already: reload to open it");
    }
    const latest = await sharedRecord("latest").catch(() => {
      throw new Error("Could not check for a newer copy of this wallet. Nothing was removed.");
    });
    if (latest && latest.hex !== stored) previousRemoval.changed();
    previousRemoval.check(stored);
    // The copy shared between tabs goes first, so no tab's next call brings
    // the old keyfile back; if it cannot be deleted, the keyfile stays too.
    if (latest) await sharedRecord("latest", null);
    await sharedRecord(UNUSED, null).catch(() => {});
    GlassWallet.clear_keyfile();
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
  });
  storedOtherNetwork = false;
}

// The address the gift `secret` names here, when this network shows the gift
// was made on it (`locateGiven`): the wallet open here paid it, or its claim
// is attested here. Else null.
async function giftMadeHere(secret) {
  await ensureReady();
  return locateGiven(secret, (address) =>
    serialized(() => requireWallet().history().some((t) => t.direction === "sent" && t.counterparty === address)),
  );
}

async function getBalance() {
  const available = await serialized(() => Number(requireWallet().balance()));
  return { available, owned: available, incoming: 0 };
}

// Payment requests issued ahead, for this network: a few are kept in this
// tab's storage, so the Request screen shows one without waiting on the
// wallet's queue, and a new amount or message takes another even while that
// queue is busy. Their addresses are issued and saved in the keyfile like any
// other, so payments to them are received.
//
// They are kept with the identity of the wallet that issued them, and one is
// handed out only once the wallet stored here is verified to be that wallet,
// on this network (`storedOwner`). Another tab can replace the wallet (a
// restore, or the removal of a previous network's wallet) under one this tab
// has open, and before this tab's localStorage shows it; and a deployment can
// restart as another network under a stored wallet, which then never opens.
// An address of a replaced wallet, or of another network's, is one the
// wallet here can never spend from. Requests kept under another owner, or
// under none, are dropped.
const AHEAD = 3;

// The last keyfile verified, and the owner it gave.
let verified = { keyfile: null, owner: null };

// The wallet whose requests may be handed out: the identity of the wallet
// stored here, read from its keyfile and checked to be of this network. The
// keyfile is the one the wallet's lock would open (`newestKeyfile`), so a
// replacement another tab has shared counts before this tab's localStorage
// shows it. `null` when no wallet is stored, or the one stored is of
// another network or cannot be read; `undefined` when it cannot be told (the
// wasm did not load, or the shared copy could not be read), and nothing is
// to be handed out or dropped.
async function storedOwner() {
  return (await storedWallet()).owner;
}

// `storedOwner`'s owner, with the addresses the keyfile it was read from has
// issued (`addresses`, a Set; null without an owner). The identity alone
// does not tell an earlier keyfile of the same wallet, restored from an
// older file, from the one that issued a request: an address issued since
// that file was saved is not in it, and is not looked up until the wallet
// issues it again.
async function storedWallet() {
  try {
    await ensureReady();
    const stored = await newestKeyfile();
    if (stored === null) return { owner: null, addresses: null };
    if (verified.keyfile !== stored) {
      verified = { keyfile: stored, owner: GlassWallet.keyfile_owner(network, stored) ?? null };
    }
    const { owner } = verified;
    // Read at each check from the same keyfile text the owner was read
    // from, so the two come from one reading.
    const addresses = owner ? new Set(GlassWallet.keyfile_addresses(network, stored) ?? []) : null;
    return { owner, addresses };
  } catch {
    return { owner: undefined, addresses: null };
  }
}

// The requests kept, with what they were kept under; `null` when none are.
function keptRequests() {
  try {
    const { request, requests = [request], courier, chain, owner } = JSON.parse(sessionStorage.getItem(NEXT_REQUEST_KEY));
    return { requests: requests.filter(Boolean), courier, chain, owner };
  } catch {
    return null;
  }
}

// The requests kept that the wallet `owner` issued, for the courier set now.
// `owner` is the wallet verified to be here: the one open, inside a wallet
// call, or `storedOwner`'s. Requests kept under another owner, under none or
// for another chain are never to be handed out, and are dropped.
function issued(owner) {
  const kept = keptRequests();
  if (!kept) return [];
  if (typeof kept.owner !== "string" || kept.owner !== owner || kept.chain !== network.chain) {
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    return [];
  }
  return kept.courier === network.courier ? kept.requests : [];
}

// Keep `requests` as issued by the wallet `owner`.
function keepIssued(requests, owner) {
  if (!requests.length || typeof owner !== "string" || !owner) return sessionStorage.removeItem(NEXT_REQUEST_KEY);
  sessionStorage.setItem(NEXT_REQUEST_KEY, JSON.stringify({ requests, courier: network.courier, chain: network.chain, owner }));
}

// Inside a wallet call: `w` is the wallet the lock opened, of this network.
async function issueRequest(w) {
  // Under the courier set now, should it have changed while this waited.
  const request = withCourier(await w.new_request(undefined, undefined));
  const owner = w.identity();
  keepIssued([...issued(owner), request], owner);
}

// Issue requests ahead until there are `AHEAD`, inside a wallet call (as the
// wallet opens, before the background cycle's calls queue up).
async function issueAhead(w) {
  for (let n = issued(w.identity()).length; n < AHEAD; n++) await issueRequest(w);
}

// Issue requests ahead, in the wallet's queue, until there are `AHEAD`.
function topUpIssued() {
  for (let n = keptRequests()?.requests.length ?? 0; n < AHEAD; n++) {
    serialized(() => {
      const w = requireWallet();
      return issued(w.identity()).length < AHEAD ? issueRequest(w) : undefined;
    }).catch(() => {});
  }
}

// One check of the wallet stored here, and what it allows: `owner` as
// `storedOwner` gives it; `holds(request)`, whether that keyfile has issued
// the address `request` pays, so that a payment to it is received; and
// `take()`, which hands out a request that owner issued ahead and that keyfile
// holds, once, with another issued behind it (`null` when none is stored,
// or the owner could not be told). Requests kept whose address the keyfile
// does not hold, as after another tab restored an older file of the same
// wallet, are dropped. Neither reads a keyfile again, so a request and the
// owner it is shown for come from the same check: a caller that checked
// twice could show one wallet's request as verified for another, replaced
// between the two.
async function checkStored() {
  const { owner, addresses } = await storedWallet();
  const holds = (request) => {
    if (!addresses || typeof request !== "string" || !request) return false;
    try {
      return addresses.has(GlassWallet.parse_request(network, request).address);
    } catch {
      return false;
    }
  };
  const take = () => {
    if (owner === undefined) return null;
    // Read and written back without a pause between: two takers get two.
    const kept = issued(owner);
    const held = kept.filter(holds);
    const [request = null, ...rest] = held;
    if (request !== null || held.length !== kept.length) keepIssued(rest, owner);
    topUpIssued();
    return request;
  };
  return { owner, holds, take };
}

// A request issued ahead, handed out once. `null` when none is stored yet,
// or the wallet stored here is not verified to be the one that issued them:
// `createLightningInvoice` makes one then, under the wallet's lock.
async function takeIssuedRequest() {
  return (await checkStored()).take();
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

// Welcome and proof recovery keep one receiving address in this browser;
// another wallet gets a new one. Each provider keeps one unfinished claim
// request, separate from the welcome and the other providers. A retry reuses
// that receiver until its payment is observed; only then is it retired.
// Both name this network's own courier whichever courier is chosen: the
// wallet always pulls from it.
const FAUCET_REQUEST_KEY = "glass_faucet_request";
const FAUCET_CLAIM_REQUEST_PREFIX = "glass_faucet_claim_request:";
// A successful SDK issuance is retained while a failed cache write is retried.
// Nothing is returned for OAuth until that public request is durable too.
const unsavedClaimRequests = new Map();
// The call under way: two at once would each take an address.
let faucetRequesting = null;

function faucetRequest({ provider = null, reuse = null } = {}) {
  if (provider !== null) {
    if (!isFaucetProvider(provider)) return Promise.reject(new Error("This sign-in provider is unavailable."));
    return serialized(async () => {
      const w = requireWallet();
      const key = FAUCET_CLAIM_REQUEST_PREFIX + provider;
      // The read must succeed before issuance: a denied read is not evidence
      // that an earlier unfinished receiver does not exist.
      const stored = localStorage.getItem(key);
      const canonical = localStorage.getItem(FAUCET_REQUEST_KEY);
      let welcomeAddress = null;
      try { welcomeAddress = canonical && GlassWallet.parse_request(network, canonical).address; } catch {}
      const pendingKey = JSON.stringify([metadata.bind().token, provider]);
      const addresses = new Set(w.addresses());
      const paid = new Set([
        ...w.history().filter((transfer) => transfer.direction === "received").map((transfer) => transfer.counterparty),
        ...w.incoming().map((transfer) => transfer.address),
      ]);
      const reusable = (request) => {
        if (!request) return false;
        try {
          const { address } = GlassWallet.parse_request(network, request);
          return address !== welcomeAddress && addresses.has(address) && !paid.has(address);
        } catch { return false; }
      };
      const pending = unsavedClaimRequests.get(pendingKey);
      // Existing isolated Activity rows can seed this cache after upgrade.
      // An already committed provider cache wins over an older UI hint.
      let request = reusable(stored) ? stored : reusable(pending) ? pending : reusable(reuse) ? reuse : null;
      if (!request) {
        request = await w.new_request(undefined, undefined);
        unsavedClaimRequests.set(pendingKey, request);
      }
      request = GlassWallet.with_courier(network, request, DEFAULT_COURIER ?? undefined);
      if (request !== stored) localStorage.setItem(key, request);
      unsavedClaimRequests.delete(pendingKey);
      return request;
    });
  }
  faucetRequesting ??= keptFaucetRequest().finally(() => (faucetRequesting = null));
  return faucetRequesting;
}

async function keptFaucetRequest() {
  let request = localStorage.getItem(FAUCET_REQUEST_KEY);
  // A kept request for another network does not parse.
  const address = request && (await parseRequest(request).catch(() => null))?.address;
  if (!address || !(await serialized(() => requireWallet().addresses())).includes(address)) {
    request = (await takeIssuedRequest()) ?? (await createLightningInvoice()).encoded_invoice;
    localStorage.setItem(FAUCET_REQUEST_KEY, request);
  }
  return GlassWallet.with_courier(network, request, DEFAULT_COURIER ?? undefined);
}

// The wallet's side of the faucet's claim tokens (get-coins.js): its token
// requests and the tokens the faucet's responses complete, both derived
// from the seed inside the wallet, and the identity the kept tokens are
// filed under.
const faucetTokens = {
  owner: () => serialized(() => requireWallet().identity()),
  requests: (issuer, provider, keys) => serialized(() => requireWallet().faucet_token_requests(issuer, provider, keys)),
  finish: (issuer, provider, keys, responses) => serialized(() => requireWallet().faucet_tokens(issuer, provider, keys, responses)),
};

// Withdrawals to Bitcoin through the network's bridge (withdraw.js; docs/
// wallet.md, Withdrawals). `available` is whether this network names a
// bridge and the key its acknowledgements are checked under. Every
// operation is bound to the wallet it was begun for (`createWithdrawals`).
const withdrawals = createWithdrawals({ serialized, requireWallet, available: !!(network.bridge && network.bridge_key), chain: network.chain, bridge: network.bridge });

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
      // Rewritten for whoever kept them: handing one out still waits on its
      // owner being the wallet here.
      const kept = keptRequests();
      if (kept && kept.chain === network.chain) keepIssued(kept.requests.map(withCourier), kept.owner);
    } catch {}
    serialized(() => requireWallet().set_courier(chosen ?? undefined)).catch(() => {});
  });
}

// A payment request for `amount` (none: any amount), with an optional note the payer sees, on
// a fresh address of its own: a payment to that address answers it. The
// request issued ahead takes them at once when there is one.
async function createRequest(amount, memo) {
  const ahead = await takeIssuedRequest();
  if (ahead) return GlassWallet.with_terms(network, ahead, amount ? BigInt(amount) : undefined, memo || undefined);
  return serialized(async () =>
    withCourier(await requireWallet().new_request(amount ? BigInt(amount) : undefined, memo || undefined)),
  );
}

// `request` as a contact card hands it out: naming the courier requests name
// now or, with none, this network's, so requests sent to it arrive, and
// carrying the key the requests this wallet sends are signed by. Every
// courier chosen stays pulled from, so one an older card named still is.
// An older restored keyfile may no longer hold the card's address.
function contactRequest(request) {
  return serialized(() => {
    const w = requireWallet();
    if (!w.addresses().includes(GlassWallet.parse_request(network, request).address)) return null;
    return w.contact_card(request, network.courier ?? DEFAULT_COURIER ?? undefined);
  });
}

// Ask a contact to pay `request`, signed by the key on this wallet's
// contact card: posted to the courier the contact's request `to` names, in
// its address's mailbox.
function sendRequest(to, request) {
  return serialized(() => {
    const w = requireWallet();
    if (!w.addresses().includes(GlassWallet.parse_request(network, request).address)) {
      throw Object.assign(new Error("The saved wallet no longer holds this request's receiving address"), {
        code: "RequestAddressMissing",
      });
    }
    return w.send_request(to, request);
  });
}

// Hand the pending payment's coins to their payees' couriers, once the
// receipt is in hand: `pay` does so itself, and this retries any a courier
// refused. The app calls it after a send has shown, since it waits in the
// wallet queue for the courier; the background cycle tries again.
function deliverPending() {
  return serialized(() => requireWallet().deliver_pending()).catch(() => {});
}

// `{ address, courier, amount, memo }` of a request, or a bare address;
// throws for anything else. Outside the wallet queue: a pasted request is
// read at once, not after the background cycle's network calls, and needs
// only the wasm, not an open wallet.
async function parseRequest(request) {
  await ensureReady();
  return GlassWallet.parse_request(network, String(request || "").trim());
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


ensureReady().catch(() => {});

export {
  DEMO_STARTING_BALANCE,
  FAUCET,
  metadata,
  cleanupMetadata,
  backupError,
  coinProof,
  createLightningInvoice,
  createRequest,
  courier,
  checkCourier,
  setCourier,
  withCourier,
  payMany,
  createWallet,
  faucetRequest,
  faucetTokens,
  giftAddress,
  giftMadeHere,
  giftStatus,
  giveGift,
  givenHere,
  isGiftSecret,
  pendingGifts,
  restoreKeyfile,
  retryPublication,
  saveKeyfile,
  savePreviousNetworkKeyfile,
  askToDiscardPreviousNetworkWallet,
  discardPreviousNetworkWallet,
  getBalance,
  getHistory,
  hasStoredWallet,
  storedIsUnreadable,
  storedIsOtherNetwork,
  importProof,
  initialize,
  parseRequest,
  claimGift,
  deliverPending,
  contactRequest,
  sendRequest,
  pay,
  shareProof,
  takeWallet,
  storedMnemonic,
  subscribeEvents,
  takeIssuedRequest,
  storedOwner,
  checkStored,
  unlockStored,
  withdrawals,
};
