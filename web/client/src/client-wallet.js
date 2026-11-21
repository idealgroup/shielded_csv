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
import { lookupProfile, pictureUrl, RESTORE_KEY, restoreAsked, restoreSaved } from "./tips.js";
import { createGiftClaims, isGiftSecret } from "./gift-claims.js";
import { readTipBatch, tipBatchDelivery } from "./tip-batch.js";
import { inviteApi, inviteCredentials, readHostedInvite } from "./invites.js";
import { createWalletMetadata, HOST_INVITE_KEY, TIP_BATCH_KEY } from "./wallet-metadata.js";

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

// The couriers chosen in this browser (`setCourier`), with the network's
// own and the one new requests name now: the same for every wallet opened
// here, as a courier chosen by hand is a choice of this browser's.
function couriersChosen() {
  let used = [];
  try {
    used = JSON.parse(localStorage.getItem(COURIERS_KEY)) ?? [];
  } catch {}
  return [...new Set([network.courier, DEFAULT_COURIER, ...(Array.isArray(used) ? used : [])].filter(Boolean))];
}

// The couriers a recovery found one wallet's own uploads named
// (`names.recover`): tips paid to those uploads' addresses were delivered
// there. They are that wallet's alone, never this browser's: pulling from
// them for another wallet would show them every address it issued, and its
// settings would show where the first one's tips went. So they are kept in
// the wallet's own metadata (`RECOVERED_COURIERS_KEY`), at most
// RECOVERED_COURIERS_KEPT, newest first, and, for a recovery whose couriers
// could not be saved, in memory for the wallet's session alone
// (`{ owner, epoch }`), dropped once another session is open.
const RECOVERED_COURIERS_KEY = "glass_x_couriers";
const RECOVERED_COURIERS_KEPT = 16;
let recoveredHeld = { owner: null, epoch: null, couriers: [] };
const courierUrl = (c) => typeof c === "string" && /^https?:\/\//.test(c);
function recoveredCouriers(owner) {
  if (!owner || owner !== metadata.identity) return [];
  if (recoveredHeld.owner !== owner || recoveredHeld.epoch !== metadata.epoch) recoveredHeld = { owner: null, epoch: null, couriers: [] };
  let saved = [];
  try {
    saved = JSON.parse(metadata.getItem(RECOVERED_COURIERS_KEY)) ?? [];
  } catch {}
  return [...(Array.isArray(saved) ? saved.filter(courierUrl) : []), ...recoveredHeld.couriers];
}

// Every courier a sync of the wallet `w` (the one open, by default) pulls
// from: the ones chosen here and the ones its own recovery found.
function couriersUsed(w = wallet) {
  let owner = null;
  try {
    owner = w?.identity?.() ?? null;
  } catch {}
  return [...new Set([...couriersChosen(), ...recoveredCouriers(owner)])];
}

// Keep `couriers` (`recover_issued`: the couriers a restored wallet's
// uploads named, each from a bundle its own key signed) among the couriers
// the wallet session `view` (`{ owner, epoch }`) pulls from: held for that
// session at once, then added to those saved with that wallet in its next
// turn. Rejects when they cannot be saved there, or those saved cannot be
// read, so the recovery that found them is not counted done and runs
// again; they are pulled from for this session meanwhile.
function rememberCouriers(view, couriers) {
  const found = (Array.isArray(couriers) ? couriers : []).filter(courierUrl);
  if (recoveredHeld.owner !== view.owner || recoveredHeld.epoch !== view.epoch) recoveredHeld = { owner: view.owner, epoch: view.epoch, couriers: [] };
  recoveredHeld.couriers = [...new Set([...recoveredHeld.couriers, ...found])];
  return metadata.bind(view.owner, view.epoch).transact((tx) => {
    // A read that fails rejects, writing nothing: never taken for no
    // couriers saved, which the write would then replace. Only a value
    // that reads but is not a list (nothing in it can be kept) is.
    const text = tx.getItem(RECOVERED_COURIERS_KEY);
    let saved = [];
    try {
      saved = JSON.parse(text) ?? [];
    } catch {}
    if (!Array.isArray(saved)) saved = [];
    if (found.every((c) => saved.includes(c))) return;
    tx.setItem(RECOVERED_COURIERS_KEY, JSON.stringify([...new Set([...found, ...saved.filter(courierUrl)])].slice(0, RECOVERED_COURIERS_KEPT)));
  });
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
const { serialized, requireWallet, cycle, retryPublication, pay, payMany, tip, tipMany, giveGift, getHistory } = createWalletDriver({
  locked, getWallet: () => wallet, publicationRetries, network, couriersUsed,
  emitWalletEvent, parseRequest, ensureReady, defaultCourier: DEFAULT_COURIER,
  giftSecret: () => GlassWallet.gift_secret(),
  walletIdentity: () => metadata.identity,
});
const { pendingGifts, giftStatus, claimGift } = createGiftClaims({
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
const shared = new Promise((resolve, reject) => {
  const open = indexedDB.open("glass-wallet", 1);
  open.onupgradeneeded = () => open.result.createObjectStore("keyfile");
  open.onsuccess = () => resolve(open.result);
  open.onerror = () => reject(open.error);
});
shared.catch(() => {});

// The install marker: a random value, public, that every install (create,
// restore from words or a file) writes afresh beside the keyfile and no
// other save touches, so a tab that finds another than it last read knows
// the wallet was installed again, even as the same wallet with the same
// bytes (`metadata.activate`, `marker`). It is kept beside the keyfile in
// both stores, in localStorage (`INSTALL_KEY`) and in the shared record
// (`install`), and moves with the keyfile between them; a wallet stored
// before markers has none (`null`) until its next install.
const INSTALL_KEY = "glass_keyfile_install";

function storedInstall() {
  return localStorage.getItem(INSTALL_KEY);
}

function keepInstall(marker) {
  if (marker === null) localStorage.removeItem(INSTALL_KEY);
  else localStorage.setItem(INSTALL_KEY, marker);
}

// A record kept there: the keyfile (`"latest"`: `{ hex, seq, install }`,
// one record, so one put shares a keyfile with its install marker) or the
// mark of an unused wallet (`UNUSED`); `write` puts it, or with `null`
// deletes it.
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
    // A record shared before markers has none.
    const latestInstall = latest?.install ?? null;
    if (latest && (latest.hex !== localStorage.getItem(KEYFILE_KEY) || latestInstall !== storedInstall())) {
      if (latest.seq > seq) {
        // Another tab saved since this one's localStorage last heard.
        keepInstall(latestInstall);
        localStorage.setItem(KEYFILE_KEY, latest.hex);
        localStorage.setItem(SEQ_KEY, String((seq = latest.seq)));
      } else {
        // Saved here by a call that did not get to share it: still the newest.
        seq = Math.max(seq, latest.seq) + 1;
        localStorage.setItem(SEQ_KEY, String(seq));
        const hex = localStorage.getItem(KEYFILE_KEY);
        if (hex !== null) await sharedRecord("latest", { hex, seq, install: storedInstall() }).catch(() => {});
      }
    }
    const before = localStorage.getItem(KEYFILE_KEY);
    const installBefore = storedInstall();
    if (wallet && before !== loaded) {
      const previous = wallet;
      load(await previous.reopen(), false, installBefore);
      previous.free();
      emitWalletEvent({ type: "wallet_reloaded" });
    }
    loaded = before;
    // Metadata activation may have failed while this keyfile still opened.
    // Retry under the wallet lock, including after another tab changed only
    // the metadata generation or storage recovered without a keyfile change.
    // A replacement by another tab turns the wallet session over here, the
    // reopen above (another identity) or this (an install marker other than
    // the last this tab read), before the turn's own work.
    if (wallet) metadata.activate(wallet.identity(), { marker: installBefore });
    try {
      return await fn();
    } finally {
      const now = localStorage.getItem(KEYFILE_KEY);
      const installNow = storedInstall();
      const changed = now !== before || installNow !== installBefore;
      loaded = now;
      // A wallet cleared and not made again is not shared: it would leave
      // the other tabs nothing to open.
      if (now !== null && (changed || !latest)) {
        // Counted in localStorage first: should the share fail, the next
        // call finds this keyfile the newer one and shares it then.
        if (changed) localStorage.setItem(SEQ_KEY, String((seq += 1)));
        await sharedRecord("latest", { hex: now, seq, install: installNow }).catch(() => {});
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

// `installed`: opened, created or restored here, rather than reopened on a
// keyfile another tab or call saved; it starts a new wallet session
// (`metadata.epoch`) whatever the identity. `marker`: the install marker
// stored with the keyfile `instance` was opened from.
function load(instance, installed = false, marker = storedInstall()) {
  metadata.activate(instance.identity(), { installed, marker });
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
  load(instance, true);
  startBackground();
}

// Install a wallet, in the wallet's turn: `replace` saves its keyfile (a
// create, or a restore from words or a file). A new install marker is
// written first, so the keyfile is never replaced under the marker before:
// should the marker not be saved, nothing is installed. The lock keeps the
// two from being read apart, and the turn shares them in one record. Should
// the install fail with the keyfile unchanged, nothing was replaced, and the
// marker before is put back; one that cleared or saved the keyfile keeps the
// new marker.
async function installing(replace) {
  const keyfile = localStorage.getItem(KEYFILE_KEY);
  const previous = storedInstall();
  const marker = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
  localStorage.setItem(INSTALL_KEY, marker);
  try {
    return await replace();
  } catch (e) {
    try {
      if (localStorage.getItem(KEYFILE_KEY) === keyfile) keepInstall(previous);
    } catch {}
    throw e;
  }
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
    const created = await installing(() => {
      GlassWallet.clear_keyfile();
      sessionStorage.removeItem(NEXT_REQUEST_KEY);
      return GlassWallet.create(network);
    });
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

// A wallet restored here, where the network has a names service, is asked
// once which X handle it linked, if any (main.jsx, `RestoreHandle`): its
// backup may predate uploads that gave senders addresses it no longer
// counts. The question (tips.js, `RESTORE_KEY`) is saved in the restored
// wallet's metadata, bound to its session as the restore installed it, so
// another wallet installed before the write is not asked, and a reload
// before it is answered asks again. Queued for the wallet's next turn, it
// is awaited once the restore's own turn is over. A save that fails is not
// dropped: the question is held here for that session (`heldAsk`), which
// main.jsx shows as asked, saying it is not saved, and writes once storage
// takes it. The question names the restore's install marker (tips.js,
// `restoreAsked`), read as the restore installed it, so an answer saved by
// an earlier restore of the same wallet does not settle it.
let heldAsk = null;
function askHandle() {
  if (!network.names) return Promise.resolve();
  const view = metadata.bind();
  const question = restoreAsked(storedInstall());
  return view.transact((tx) => tx.setItem(RESTORE_KEY, restoreSaved(question))).then(
    () => { heldAsk = null; },
    () => { heldAsk = { owner: view.owner, epoch: view.epoch, question }; },
  );
}
const heldFor = (binding) => !!heldAsk && !!binding && heldAsk.owner === binding.owner && heldAsk.epoch === binding.epoch;

// Restore the wallet `words` backed up at the courier, replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background — once the backup is found.
async function restoreWords(words) {
  await ensureReady();
  let asking = null;
  await serialized(async () => {
    const replace = await storedUnused();
    await installing(() => GlassWallet.restore(network, words, replace)).catch((e) => {
      throw /no backup/.test(e.message) ? new Error("No backup found for these words") : refusal(e);
    });
    if (replace) await sharedRecord(UNUSED, null);
    milestone("backup_restored");
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    attach(await GlassWallet.open(network));
    asking = askHandle();
    await issueAhead(wallet);
  });
  await asking;
}

// Restore a wallet from its saved file (`saveKeyfile`), replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background.
async function restoreKeyfile(file) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  await ensureReady();
  let asking = null;
  await serialized(async () => {
    const replace = await storedUnused();
    try {
      await installing(() => GlassWallet.import_keyfile(bytes, replace));
    } catch (e) {
      throw refusal(e);
    }
    if (replace) await sharedRecord(UNUSED, null);
    sessionStorage.removeItem(NEXT_REQUEST_KEY);
    attach(await GlassWallet.open(network));
    asking = askHandle();
    await issueAhead(wallet);
  });
  await asking;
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
    request = takeIssuedRequest() ?? (await createLightningInvoice()).encoded_invoice;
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

// Tips to X handles through the network's names service (tips.js; docs/
// wallet.md, Names and tips), where `network.json` names one (`names`):
// without it `available` is false and nothing here is called. Every call
// takes the wallet's turn; failures carry `namesCode` (crates/wallet-wasm).
// Signed calls are dated by the clock `load` sets.
//
// Every call is bound to the wallet it was begun for, as payments are
// (wallet-driver.js, `walletActedOn`) and withdrawals (`createWithdrawals`):
// a turn can wait behind a restore in this tab or another, and a call begun
// for one wallet must not register, claim, collect, top up, tip, take back
// or cache a handle's bundle with another's keys. The binding is the
// wallet's identity and session (`{ owner, epoch }`, as a `metadata.bind()`
// view carries them), taken as the call is made, or earlier by the caller
// (`names.as(binding)`) for work it began before then, such as a claim's
// retry. In its turn the call is refused, before the wallet is asked
// anything and so with no request to the service, unless the wallet
// installed is that identity in the same session. The session
// (`metadata.epoch`, kept in memory) turns over on every install, switch or
// restore here, on another identity reopened, and on another tab's install,
// which wrote a new install marker beside the keyfile (`INSTALL_KEY`)
// whether or not the registry could be saved, so work begun in one session
// does not resume in another even when the same wallet came back; and it
// does not turn over for another revision of the same wallet, nor when
// storage recovers for the wallet open throughout, so that work still goes
// through. The refusal is the payments' (`walletReplaced`),
// with `walletChanged` and words of its own.
function walletChanged() {
  return Object.assign(new Error("The wallet changed since this began, so nothing was done. Check the wallet shown and try again."), { walletReplaced: true, walletChanged: true });
}

const invites = inviteApi(network.names);

function namesBoundTo(binding) {
  const bound = () => binding ?? metadata.bind();
  // In the wallet's turn, after `locked` has installed the latest keyfile
  // and activated its metadata, and before anything else.
  const check = (view) => {
    const w = requireWallet();
    if (typeof view?.owner !== "string" || !view.owner || w.identity() !== view.owner || metadata.epoch !== view.epoch) throw walletChanged();
    return w;
  };
  const call = (fn) => (...args) => {
    const view = bound();
    return serialized(() => fn(check(view), ...args));
  };
  // The wallet's metadata for the session the calls are bound to: a
  // binding passed in (`as`) keeps only its identity and session, so the
  // metadata is bound again to those, as `rememberCouriers` does.
  const metadataView = () => {
    const view = bound();
    return typeof view.getItem === "function" ? view : metadata.bind(view.owner, view.epoch);
  };
  return {
    available: !!network.names,
    // The same calls, bound to `binding` (`{ owner, epoch }`, or a
    // `metadata.bind()`) instead of the wallet installed when each is made;
    // with none, every one is refused.
    as: (binding) => namesBoundTo(binding ? { owner: binding.owner, epoch: binding.epoch } : { owner: null }),
    // `{ courier, escrow_days, max_bundles, login }`.
    status: call((w) => w.names_status()),
    // Who `handle` names, keeping a registered one's bundle (`GlassWallet.resolve_handle`).
    resolve: call((w, handle) => w.resolve_handle(String(handle))),
    // Drop the bundle kept for a handle whose wallet changed.
    forget: call((w, handle) => w.forget_handle(String(handle))),
    // Pay a tip, classified as any payment (wallet-driver.js), its binding
    // checked in the payment's own turn before anything is paid.
    tip: (handle, sats, options = {}) => {
      const view = bound();
      return tip(handle, sats, { ...options, beforePay: () => { check(view); options.beforePay?.(); } });
    },
    invites,
    // Store the capability before creating the link so a lost response can
    // be retried. It is never part of the public invitation or keyfile.
    hostInvite: async (action) => {
      const view = metadataView();
      const credentials = action === "create" ? await inviteCredentials() : null;
      const saved = await view.transact((tx) => {
        check(view);
        const current = readHostedInvite(tx.getItem(HOST_INVITE_KEY));
        if (current || action !== "create") return current;
        const pending = { ...credentials, requestedAt: Date.now(),
          created: false, install: storedInstall() };
        tx.setItem(HOST_INVITE_KEY, JSON.stringify(pending));
        return pending;
      });
      if (!saved) return null;
      let review;
      if (saved.install !== storedInstall() || (!saved.created && Date.now() - saved.requestedAt > 3_600_000)) {
        review = { closed: true, expired: true, count: 0, signups: [] };
      } else {
        const command = !saved.created ? "create" : action === "close" ? "close" : "review";
        try {
          review = await invites.host(saved, command);
        } catch (e) {
          if (e.code !== "invite" || !saved.created) throw e;
          review = { closed: true, expired: true, count: 0, signups: [] };
        }
      }
      return view.transact((tx) => {
        check(view);
        const current = readHostedInvite(tx.getItem(HOST_INVITE_KEY));
        if (current?.id !== saved.id) throw new Error("This invitation changed. Reopen Invite listeners.");
        if (action === "clear" && review.closed) {
          if (readTipBatch(tx.getItem(TIP_BATCH_KEY))?.draft.id === current.id) {
            throw new Error("Open the saved tip list and clear it before starting another invitation.");
          }
          tx.removeItem(HOST_INVITE_KEY);
          return null;
        }
        if (!current.created && !review.expired) {
          tx.setItem(HOST_INVITE_KEY, JSON.stringify({ ...current, created: true }));
        }
        return { saved: { id: current.id }, review };
      });
    },
    // Batch drafts and spends share the wallet lock, including across tabs.
    batchAvailable: typeof navigator.locks?.request === "function",
    batchLimits: call((w) => ({ balance: Number(w.balance()), escrows: w.escrow_capacity() })),
    loadTipBatch: (inviteId) => {
      const view = metadataView();
      return serialized(() => {
        const w = check(view);
        const saved = readTipBatch(view.getItem(TIP_BATCH_KEY));
        const draft = saved?.draft ?? null;
        const ids = draft ? w.tip_batch_ids(draft.id) : [];
        return {
          draft, ids,
          invitePaid: !!inviteId && w.tip_batch_ids(inviteId).length > 0,
          resumable: saved?.install === storedInstall(),
          delivery: ids.length ? tipBatchDelivery(ids, w.history(), w.tips()) : [],
        };
      });
    },
    saveTipBatch: (draft) => {
      const view = metadataView();
      return view.transact((tx) => {
        const w = check(view);
        if (draft.recipients.some((row) => row.user_id != null)) {
          const invite = readHostedInvite(tx.getItem(HOST_INVITE_KEY));
          if (invite?.id !== draft.id || invite.install !== storedInstall()) {
            throw new Error("This invitation changed. Reopen Invite listeners.");
          }
          if (w.tip_batch_ids(draft.id).length) throw new Error("The wallet already created the tips for this invitation.");
        }
        if (tx.getItem(TIP_BATCH_KEY) !== null) throw new Error("A tip list is already saved. Reopen it to continue.");
        const saved = JSON.stringify({ draft, install: storedInstall() });
        readTipBatch(saved);
        tx.setItem(TIP_BATCH_KEY, saved);
      });
    },
    sendTipBatch: (draft) => {
      if (typeof navigator.locks?.request !== "function") throw new Error("Sending tip lists requires a browser with Web Locks support");
      const view = metadataView();
      const confirmed = JSON.stringify(draft);
      return tipMany(draft, () => {
        check(view);
        const saved = readTipBatch(view.getItem(TIP_BATCH_KEY));
        if (!saved || JSON.stringify(saved.draft) !== confirmed) throw new Error("This tip list changed. Reopen it to continue.");
        if (saved.install !== storedInstall()) throw new Error("This list belongs to a previous wallet installation.");
      });
    },
    clearTipBatch: (id, paid) => {
      const view = metadataView();
      return view.transact((tx) => {
        const w = check(view);
        if (readTipBatch(tx.getItem(TIP_BATCH_KEY))?.draft.id !== id) throw new Error("This tip list changed. Reopen it to continue.");
        if ((w.tip_batch_ids(id).length > 0) !== paid) throw new Error("The wallet already created these tips. Reopen the list to see them.");
        tx.removeItem(TIP_BATCH_KEY);
      });
    },
    // The escrowed tips, with their escrows' state: `{ tips }`. Every tip's
    // handle is also in its payment's history (`tip`).
    list: call((w) => ({ tips: w.tips() })),
    // Final tips handed over, claims seen, take-backs finished and expired
    // tips taken back.
    refresh: call((w) => w.refresh_tips(0)),
    // Takes back the one tip in `escrow` (hex, as `list` gives it), or with
    // none every tip to the handle still in escrow.
    takeBack: call((w, handle, escrow = null) => w.take_back(String(handle), escrow == null ? undefined : String(escrow), 0)),
    // Where the X sign-in starts; it comes back with `#names=…`.
    loginUrl: call((w) => w.name_login_url()),
    register: call((w, code, replace = false) => w.register_name(String(code), !!replace)),
    account: call((w, handle) => w.name_account(String(handle))),
    topUp: call((w, handle, low) => w.top_up_bundles(String(handle), Number(low))),
    // Takes up the addresses this wallet's uploads named, under any handle,
    // from the hint the service keeps for its name key, and keeps the
    // couriers those uploads named among the ones pulled from
    // (`rememberCouriers`, with this wallet alone): whether it moved.
    // Rejects, for the caller to try again, when the couriers cannot be
    // kept.
    recover: async () => {
      const view = bound();
      const recovered = await serialized(() => check(view).recover_issued());
      await rememberCouriers(view, recovered?.couriers);
      return !!recovered?.moved;
    },
    waitingTips: call((w, handle) => w.waiting_tips(String(handle))),
    // Claims every waiting tip, after collecting earlier claims' payouts.
    claimTips: call((w, handle) => w.claim_tips(String(handle))),
    // The payouts the service keeps for this wallet's claims under a handle,
    // linked to it or not any more, credited here and acknowledged a page at a
    // time: `[{ escrow, address, coin, amount, state }]`.
    collect: call((w, handle) => w.collect_payouts(String(handle))),
    // The same under every handle, asked by the wallet's name key alone:
    // `[{ escrow, handle, address, coin, amount, state }]`, `handle` the one each
    // tip was claimed under.
    collectOwed: call((w) => w.collect_owed()),
    // Which of `coins` (payout coins, hex) this wallet holds, from its saved
    // state as of this call: the latest keyfile any tab saved, so a payout
    // another tab credited counts here too.
    received: call((w, coins) => w.received_coins((Array.isArray(coins) ? coins : []).map(String))),
    // The restore's question this page holds unsaved (`askHandle`) for the
    // wallet session `binding` names (`{ owner, epoch }`, or a
    // `metadata.bind()`): the question (tips.js, `restoreAsked`), else null;
    // and forgetting it once that session's question is saved or answered.
    heldAsk: (binding) => (heldFor(binding) ? heldAsk.question : null),
    forgetAsk: (binding) => { if (heldFor(binding)) heldAsk = null; },
    // The install marker of the wallet installed now (`INSTALL_KEY`), for
    // the wallet session `binding` names while it is this tab's, else null:
    // what a saved restore question must name to stand (tips.js,
    // `restoreShown`).
    install: (binding) => (binding && binding.owner === metadata.identity && binding.epoch === metadata.epoch ? storedInstall() : null),
    // The X account's preview, `handle` lowercase (tips.js, `lookupProfile`):
    // a plain request to the service, no wallet's turn and nothing signed,
    // since it names nothing of this wallet. Never rejects.
    profile: (handle) => lookupProfile(network.names, String(handle)),
    // Where the service relays the account's picture.
    pictureUrl: (handle) => pictureUrl(network.names, String(handle)),
  };
}
const names = namesBoundTo(null);

// The courier new requests name (`null`: none), the network's own, and
// every courier the wallet open pulls from: those chosen in this browser
// and those its own recovery found (`recoveredCouriers`).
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
  if (chosen) localStorage.setItem(COURIERS_KEY, JSON.stringify(couriersChosen()));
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
  names,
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
  unlockStored,
  withdrawals,
};
