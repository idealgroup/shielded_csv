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
// none saves over another's payment. A hidden tab takes that lock only to
// finish a payment (wallet-lock.js): a browser that freezes it would
// otherwise hold every other tab up.
//
// Importing this module starts loading the wasm, so it compiles while the
// page renders. The wallet runs in a worker (wallet-proxy.js,
// docs/wallet-worker.md), so proving does not hold the page up.

import init, { GlassWallet } from "./wallet-proxy.js";
import wasmUrl from "../pkg/glass_wallet_bg.wasm";
import { startingBalance } from "./demo.js";
import { isFaucetProvider } from "./faucet-providers.js";
import { milestone } from "./metrics.js";
import { createPublicationRetries } from "./publication-retry.js";
import { createWalletDriver } from "./wallet-driver.js";
import { createWalletLock } from "./wallet-lock.js";
import { createWithdrawRails, createWithdrawals } from "./withdraw.js";
import { createLightning } from "./lightning.js";
import { lookupProfile, namesOrigin, pictureUrl, RESTORE_KEY, restoreAsked, restoreSaved } from "./tips.js";
import { createGiftClaims, isGiftSecret } from "./gift-claims.js";
import { readTipBatch, tipBatchDelivery } from "./tip-batch.js";
import { createWalletMetadata, formerNetworkScopes, TIP_BATCH_KEY } from "./wallet-metadata.js";
import { createAppData, ownedBy } from "./app-data.js";
import { createGivenGiftStore } from "./given-gifts.js";
import { removalGuard } from "./previous-network.js";
import { isView, makeView, requireView, sameView } from "./wallet-view.js";

const network = JSON.parse(document.getElementById("network").textContent);
// The origin of the names service this page is configured with
// (`namesOrigin`): what a code or secret kept for later is bound to, and
// sent only while it is this.
const NAMES_ORIGIN = namesOrigin(network.names);
// This page's localStorage. A browser that blocks website storage throws as
// the page first reaches for it, and loading the app then fails with a
// `WalletStorageBlocked` error: what index.html tells apart from any other
// failure to load, a SecurityError from elsewhere included.
const pageStorage = (() => {
  try {
    return localStorage;
  } catch (error) {
    throw Object.assign(new Error("Browser storage is blocked", { cause: error }), { name: "WalletStorageBlocked" });
  }
})();
// Browser-only UI metadata belongs to the public wallet identity and the
// protocol network identity (`activateMetadata`), so it survives a rotated
// L1 validator key and never crosses to another network. Keyfiles and signed
// payment state remain in their existing stores.
const metadata = createWalletMetadata({
  storage: pageStorage,
  formerScopes: formerNetworkScopes(network),
  // A change for a wallet view (`view`) runs only in that wallet's turn,
  // after the lock has reconciled the keyfile (`bound`): another installed
  // meanwhile, a copy of the same seed included, refuses it.
  // The change may read that wallet, in that turn, as `turn` gives it:
  // `requestStatus(request)`, how a request of its own stands (null where
  // it cannot be read), so what it writes rests on the wallet as it is then.
  transact: (change, view) => (view ? bound(view, (w) => change({
    // A request the worker's snapshots do not carry yet reads as null.
    requestStatus: (request) => {
      try {
        const status = w.request_status(request);
        return typeof status?.then === "function" ? (status.catch(() => {}), null) : status;
      } catch { return null; }
    },
  })) : serialized(change)),
});
// The courier this wallet's requests name: the network's by default, one
// the user set, or none (`null`), when payers hand proofs over by file.
// Kept as `{ courier }`; every courier set is kept too, since a payment to
// a request issued earlier is delivered to the courier that request named.
const COURIER_KEY = "glass_courier";
const COURIERS_KEY = "glass_couriers";
const DEFAULT_COURIER = network.courier ?? null;
const appData = createAppData({
  metadata, storage: pageStorage, gifts: createGivenGiftStore(pageStorage),
  addressOf: (secret) => GlassWallet.gift_address(network, secret),
  courierOf: (request) => GlassWallet.parse_request(network, request).courier,
});
// The wallet whose app data this tab has put back (`syncAppData`), and the
// gift rows of its app data this browser could not store: they go back into
// what the tab writes, since the wallet's copy may be a gift's only secret.
let appDataMerged = null;
let appDataCarried = [];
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
// could not be saved, in memory for that copy of the wallet alone (its
// identity and keyfile instance, wallet-view.js), dropped once another is
// open.
const RECOVERED_COURIERS_KEY = "glass_x_couriers";
const RECOVERED_COURIERS_KEPT = 16;
let recoveredHeld = { identity: null, instance: null, couriers: [] };
const courierUrl = (c) => typeof c === "string" && /^https?:\/\//.test(c);
const heldBy = (held, identity, instance) => held.identity === identity && held.instance === instance;
function recoveredCouriers(owner, instance) {
  if (!owner || owner !== metadata.identity) return [];
  if (!heldBy(recoveredHeld, owner, instance)) recoveredHeld = { identity: null, instance: null, couriers: [] };
  let saved = [];
  try {
    saved = JSON.parse(metadata.getItem(RECOVERED_COURIERS_KEY)) ?? [];
  } catch {}
  return [...(Array.isArray(saved) ? saved.filter(courierUrl) : []), ...recoveredHeld.couriers];
}

// Every courier a sync of the wallet `w` (the one open, by default) pulls
// from: the ones chosen here and the ones its own recovery found.
function couriersUsed(w = wallet) {
  let owner = null, instance = null;
  try {
    owner = w?.identity?.() ?? null;
    instance = w?.instance?.() ?? null;
  } catch {}
  return [...new Set([...couriersChosen(), ...recoveredCouriers(owner, instance)])];
}

// Keep `couriers` (`recover_issued`: the couriers a restored wallet's
// uploads named, each from a bundle its own key signed) among the couriers
// the wallet `view` names (wallet-view.js) pulls from: held for that copy
// of the wallet at once, then added to those saved with that wallet in its
// next turn, refused (`walletChanged`) if another is open by then. Rejects
// when they cannot be saved there, or those saved cannot be read, so the
// recovery that found them is not counted done and runs again; they are
// pulled from for this copy meanwhile.
function rememberCouriers(view, couriers) {
  const found = (Array.isArray(couriers) ? couriers : []).filter(courierUrl);
  if (!heldBy(recoveredHeld, view.identity, view.instance)) recoveredHeld = { identity: view.identity, instance: view.instance, couriers: [] };
  recoveredHeld.couriers = [...new Set([...recoveredHeld.couriers, ...found])];
  return metadata.bind(view.identity).transact((tx) => {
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
  }, view);
}
const BACKGROUND_MS = 4000;
// Where the wasm wallet keeps its keyfile (`KEYFILE_KEY` in crates/wallet-wasm).
const KEYFILE_KEY = "glass_wallet_keyfile";
// Per tab (sessionStorage): two tabs taking from one shared list could hand
// out one address twice. The list an older version kept for all tabs goes.
const NEXT_REQUEST_KEY = "glass_next_request";
try { localStorage.removeItem(NEXT_REQUEST_KEY); } catch {}
// When a tab last ran the background cycle, which an older version kept so
// that a hidden tab ran it when none shown had.
try { localStorage.removeItem("glass_cycled_at"); } catch {}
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
  storage: pageStorage, network,
  changed: () => emitWalletEvent({ type: "publication_changed" }),
});
// The wallet's Web Lock (wallet-lock.js), shared by every tab.
const walletLock = createWalletLock({ locks: navigator.locks, document });
// The view token of the wallet `w` open now (wallet-view.js): its identity,
// its keyfile's instance and the generation of its metadata. Only inside a
// turn, where the wallet answers.
function viewOf(w) {
  return makeView(w.identity(), w.instance(), metadata.generation);
}
const { serialized, bound, attempt, requireWallet, cycle, retryPublication, pay, payMany, tip, tipMany, giveGift, getHistory } = createWalletDriver({
  locked, getWallet: () => wallet, publicationRetries, network, couriersUsed,
  emitWalletEvent, parseRequest, ensureReady, defaultCourier: DEFAULT_COURIER,
  giftSecret: () => GlassWallet.gift_secret(), viewOf,
});
const { pendingGifts, giftAddress, givenHere, locateGiven, giftStatus, claimGift } = createGiftClaims({
  storage: pageStorage, network, defaultCourier: DEFAULT_COURIER,
  // A claim's crediting turn runs while it holds the gift's lock, which a
  // tab opening the same link waits for: it is urgent (wallet-lock.js).
  walletDriver: { bound: (view, fn) => bound(view, fn, { urgent: true }) }, ensureReady, glassWallet: GlassWallet,
  takeRequest: takeIssuedRequest,
  // A request of the claim's wallet's own, issued only while it is the one
  // `view` names.
  createInvoice: (view) => bound(view, async (w) => ({ encoded_invoice: await w.new_request(undefined, undefined) })),
  withGiftLock: (name, body) => navigator.locks ? navigator.locks.request(name, body) : body(),
  // Check the destination and persist the signature in one wallet turn, of
  // the wallet `view` names (the claim's): another installed meanwhile is
  // refused before any destination is chosen in it. A saved unsigned
  // payment already has a destination, which must be held before signing.
  // A new payment can use a fresh request.
  // Urgent (wallet-lock.js): a sweep signs while holding its gift's lock.
  signSweep: (view, issued, recipient, sign) =>
    bound(view, async (w) => {
      const addresses = await savedAddresses();
      if (recipient != null) {
        if (!addresses.has(recipient)) {
          throw Object.assign(new Error("Restore the wallet this gift was prepared for to finish receiving it"), {
            giftCode: "GiftDestinationMissing",
          });
        }
        const index = w.addresses().indexOf(recipient);
        if (index < 0) {
          throw Object.assign(new Error("Restore the wallet this gift was prepared for to finish receiving it"), {
            giftCode: "GiftDestinationMissing",
          });
        }
        return sign(await w.contact_card(index), w);
      }
      const held = addresses.has(GlassWallet.parse_request(network, issued).address);
      if (held) return sign(issued, w);
      // The keyfile that holds the fresh address is shared before anything
      // is signed for it (`requireShared`): this call's own share comes
      // only as it ends, after the signature, and may fail.
      const fresh = await w.new_request(undefined, undefined);
      await requireShared();
      return sign(fresh, w);
    }, { urgent: true }),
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
// saved a newer keyfile in it, even another wallet's. Nor does one whose
// very access throws: that is a store that could not be reached this time,
// and every use tries it again (`sharedStore`), failing its call meanwhile.
const sharedMissing = (() => {
  try {
    const db = globalThis.indexedDB;
    return db === undefined || db === null;
  } catch {
    return false;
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
        tx.onabort = () => reject(tx.error ?? new Error("The transaction was aborted"));
      }),
  );
}

// The keyfile this tab's wallet was opened from or last saved.
let loaded = null;
// Counts the changes of `loaded`: the same keyfile text can come back after
// another (the same addresses issued again after a restore), and is then a
// later state of the wallet all the same.
let loadedChanges = 0;
function setLoaded(hex) {
  if (hex !== loaded) loadedChanges += 1;
  loaded = hex;
}

// A wallet made here (on the login screen, ahead of Create) is unused until
// a tab takes it as the user's (`takeWallet`): only then is it backed up, and
// until then a restore may replace it, as it may no other wallet. The mark
// is kept beside the shared keyfile, so every tab reads it alike under the
// lock; where it cannot be read, no wallet is replaced, taken or restored.
const UNUSED = "unused";

// The mark's copy in `localStorage`, which a page reads before anything
// asynchronous: a stored wallet whose copy is "1" is not opened by a page
// (`hasTakenWallet`), and the prerendered login stays on screen for it
// (index.html). "1" is put once the mark is; "0" once the mark is cleared or
// found gone. Absent is a wallet an earlier build made, whose mark has not
// been looked at yet (`settleUnusedHint`). The mark in IndexedDB stays the
// one that decides (`stillUnused`).
const UNUSED_HINT_KEY = "glass_wallet_unused";

// Whether the copy was written: a full `localStorage` refuses it.
function setUnusedHint(on) {
  try {
    localStorage.setItem(UNUSED_HINT_KEY, on ? "1" : "0");
    return true;
  } catch {
    return false;
  }
}

// Whether this browser holds a wallet the user has taken, known without the
// wasm: not one still marked unused, which a reload shows the login for.
// A wallet whose copy is absent counts as taken until the mark is read.
function hasTakenWallet() {
  try {
    return hasStoredWallet() && localStorage.getItem(UNUSED_HINT_KEY) !== "1";
  } catch {
    return false;
  }
}

// The hint read at boot checked against the mark: a hint left standing where
// the mark is gone (a clear that was cut short) is set to taken, and the page
// then opens the wallet. A mark that cannot be read is taken as standing.
async function stillUnused() {
  try {
    const unused = Boolean(await readShared(UNUSED));
    setUnusedHint(unused);
    return unused;
  } catch {
    return true;
  }
}

// For a stored wallet with no copy of the mark (made by an earlier build):
// the mark is read once before the wallet is taken, and the copy written
// either way, so no later page reads it again. Resolves with whether the
// mark stands; the page then loads again to show the login (where the copy
// could not be written, a page loaded again would find none and load again,
// so the page shows the login in place: `hasTakenWallet` tells which), or
// opens the wallet. Resolves false where the copy is already there.
async function settleUnusedHint() {
  try {
    if (localStorage.getItem(UNUSED_HINT_KEY) !== null) return false;
  } catch {
    return false;
  }
  const unused = await stillUnused();
  // Unreadable counts as standing, and the copy says so: the page loads
  // once, not again.
  if (unused) setUnusedHint(true);
  return unused;
}

// Read as the shared keyfile is: tried a few times, and then the call fails
// (`WalletUnreconciled`). A mark that cannot be read is not taken for no
// mark: a restore would be refused over the unused wallet, the reload it
// asks for would take that wallet as the user's, and no restore could
// replace it after.
async function storedUnused() {
  return Boolean(await readShared(UNUSED));
}

// Whether `latest`, the keyfile shared between tabs, is newer than `stored`,
// this tab's localStorage copy at count `seq`: another tab saved it since
// this tab's localStorage last heard.
function sharedIsNewer(latest, stored, seq) {
  return Boolean(latest) && latest.hex !== stored && (stored === null || latest.seq > seq);
}

const STORAGE_BLOCKED_MESSAGE =
  "Browser storage is blocked. Check your browser’s cookie and website data settings, or open the wallet in another browser.";

function isStorageBlockedError(error) {
  return error?.name === "SecurityError";
}

function storageBlockedError() {
  return Object.assign(new Error(STORAGE_BLOCKED_MESSAGE), { code: "WalletUnreconciled" });
}

// The keyfile shared between tabs, as every wallet call and every check of
// the stored wallet starts by reading it; `undefined` when none is shared,
// as in a browser without IndexedDB. A store that does not open or read is
// tried a few times, and then this throws: the copy there may be newer than
// this tab's, and nothing may be done or shown on the strength of this
// tab's until it is read.
const SHARED_READS = 3;
async function readShared(key = "latest") {
  if (sharedMissing) return undefined;
  for (let attempt = 1; ; attempt++) {
    try {
      return await sharedRecord(key);
    } catch (error) {
      if (attempt >= SHARED_READS) {
        if (isStorageBlockedError(error)) throw storageBlockedError();
        throw Object.assign(new Error("Could not read the saved wallet. Try again."), { code: "WalletUnreconciled" });
      }
    }
  }
}

// The removals of this browser's wallets (`discardPreviousNetworkWallet`),
// recorded beside the shared keyfile they delete: for each wallet removed,
// by its identity, the count of saves it was removed at. Without them a tab
// that has not heard of a removal finds no keyfile shared, takes its own for
// the only one, and shares it back. Each wallet keeps its own record, so a
// later removal of another wallet does not free the first to come back.
const REMOVALS = "removals";

// The removals recorded: `{ [identity]: seq }`, empty when there are none or
// the browser has no IndexedDB. Throws as `readShared` does.
async function readRemovals() {
  const removals = await readShared(REMOVALS);
  return removals && typeof removals === "object" ? removals : {};
}

// Record or forget (`seq` null) the removal of the wallet `owner`. Read and
// written under the wallet's lock, which every tab of this build takes.
async function writeRemoval(owner, seq) {
  const removals = { ...(await readRemovals()) };
  if (seq === null) {
    if (!(owner in removals)) return;
    delete removals[owner];
  } else {
    removals[owner] = seq;
  }
  await sharedRecord(REMOVALS, Object.keys(removals).length ? removals : null);
}

// A restore under way in the lock's call: the restored keyfile, checked and
// not yet stored (`hex`), and whether it replaces the unused wallet
// (`replace`). Set by the restore; the lock commits it between tabs as the
// call ends (`commitRestore`) and only then stores it here, so a restore
// that cannot be committed changes nothing.
let restoring = null;

// The restored keyfile `hex`, of the wallet `owner`, committed to the copy
// shared between tabs in one transaction with what the restore changes
// beside it: the wallet's removal on record is forgotten, so no tab removes
// it again (`removalOf`), and the unused mark goes with the wallet it marked
// (`replace`). Two writes could leave the record forgotten and the keyfile
// unshared, for a tab still holding the removed one to share back. The
// keyfile is counted past everything there: the latest copy, and the count
// the removal recorded, which a rejected copy shared since raised. Gives
// that count; throws if the transaction does not commit. `replaced`: the identity of the unused wallet it replaces,
// recorded as removed with it.
function commitRestore(hex, seq, owner, replaced = null) {
  return sharedStore().then(
    (db) =>
      new Promise((resolve, reject) => {
        const tx = db.transaction("keyfile", "readwrite");
        const store = tx.objectStore("keyfile");
        let next = seq;
        const latest = store.get("latest");
        const removals = store.get(REMOVALS);
        removals.onsuccess = () => {
          const kept = removals.result && typeof removals.result === "object" ? { ...removals.result } : {};
          next = Math.max(seq, latest.result?.seq ?? 0, typeof kept[owner] === "number" ? kept[owner] : 0) + 1;
          const had = JSON.stringify(kept);
          delete kept[owner];
          // The unused wallet this restore replaces is recorded as removed,
          // at the restore's own count: a tab that saved a newer revision
          // of it and could not share it would otherwise find that copy
          // level with the restore, take it for the newer, and share the
          // replaced wallet back over the restored one.
          if (replaced && replaced !== owner) kept[replaced] = next;
          if (JSON.stringify(kept) !== had) {
            if (Object.keys(kept).length) store.put(kept, REMOVALS);
            else store.delete(REMOVALS);
          }
          store.put({ hex, seq: next }, "latest");
          // Whatever the restore read of the mark (`replace`): a restored
          // wallet is never the unused one, and a mark left standing would
          // let a later restore replace it.
          store.delete(UNUSED);
        };
        tx.oncomplete = () => {
          setUnusedHint(false);
          resolve(next);
        };
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error ?? new Error("The transaction was aborted"));
      }),
  );
}

// The identity of the wallet whose keyfile is `hex`, whatever its network;
// the last one asked is kept, since every call asks again of the same.
let identityOf = { hex: null, owner: null };
function keyfileIdentity(hex) {
  if (identityOf.hex !== hex) identityOf = { hex, owner: GlassWallet.keyfile_identity(hex) ?? null };
  return identityOf.owner;
}

// The removal on record of `hex`, a keyfile a call would open, when that
// keyfile is the removed wallet's; else null. The record names the wallet
// the user agreed to remove, so no other is ever taken for it, whatever
// network a tab runs, and it stands until the wallet is restored here
// (`restoreKeyfile`, `restoreWords`), which forgets the record before
// reporting success. Whatever count the keyfile is at, then, it was not put
// back by the user: a tab that has not heard of the removal still holds it,
// or a tab still running the build from before these records, which ignores
// them, shares the wallet it holds open back on its next call, at a count
// past the record. That holds on the wallet's own network as on any other.
async function removalOf(hex, removals) {
  if (hex == null || sharedMissing) return null;
  if (!Object.keys(removals).length) return null;
  await ensureReady();
  const owner = keyfileIdentity(hex);
  if (typeof owner !== "string" || typeof removals[owner] !== "number") return null;
  return { owner, seq: removals[owner] };
}

// The keyfile shared between tabs and the removals on record, read in one
// transaction, tried as `readShared` is. A restore commits both at once
// (`commitRestore`): read apart, a check could see no keyfile shared from
// before the restore and no record from after it, and take a tab's stale
// copy of the removed wallet for a wallet that was never removed.
async function readSharedState() {
  if (sharedMissing) return { latest: undefined, removals: {}, unused: false };
  for (let attempt = 1; ; attempt++) {
    try {
      const db = await sharedStore();
      const [latest, removals, unused] = await new Promise((resolve, reject) => {
        const tx = db.transaction("keyfile", "readonly");
        const store = tx.objectStore("keyfile");
        const reads = [store.get("latest"), store.get(REMOVALS), store.get(UNUSED)];
        tx.oncomplete = () => resolve(reads.map((read) => read.result));
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error ?? new Error("The transaction was aborted"));
      });
      return { latest, removals: removals && typeof removals === "object" ? removals : {}, unused: Boolean(unused) };
    } catch (error) {
      if (attempt >= SHARED_READS) {
        if (isStorageBlockedError(error)) throw storageBlockedError();
        throw Object.assign(new Error("Could not read the saved wallet. Try again."), { code: "WalletUnreconciled" });
      }
    }
  }
}

// Write the count of saves to localStorage; whether it was written. A full
// store must not fail the call whose keyfile is already saved.
function countSave(seq) {
  try {
    localStorage.setItem(SEQ_KEY, String(seq));
    return true;
  } catch {
    return false;
  }
}

// Establish the local sequence before calling the SDK. If the next save
// can write only the keyfile, this sequence lets it win against the older
// shared copy. A tie between different keyfiles favors the local copy.
function mirrorSharedSequence(seq) {
  if (!countSave(seq)) {
    throw Object.assign(new Error("Could not save the wallet revision. Free some browser storage and try again."), {
      code: "WalletUnreconciled",
    });
  }
}

async function walletCopies() {
  const { latest, removals, unused } = await readSharedState();
  const stored = localStorage.getItem(KEYFILE_KEY);
  const seq = Number(localStorage.getItem(SEQ_KEY)) || 0;
  const removedStored = await removalOf(stored, removals);
  const removedLatest = latest?.hex === stored ? removedStored : await removalOf(latest?.hex, removals);
  return { latest, stored, seq, removedStored, removedLatest, unused };
}

// The newer copy that has not been removed, as the wallet lock sees it
// (`hex`). A removed local copy cannot suppress a valid shared keyfile.
// `unused`: this browser's wallet is still marked unused, read in the same
// transaction as the shared keyfile.
async function newestKeyfile() {
  const { latest, stored, seq, removedStored, removedLatest, unused } = await walletCopies();
  const eligibleStored = removedStored ? null : stored;
  const hex = !removedLatest && sharedIsNewer(latest, eligibleStored, seq) ? latest.hex : eligibleStored;
  // `unshared`: the keyfile is this tab's own, saved by a call that did not
  // get to share it. The lock would open it, and share it, but until that
  // is done another tab can have shared a different keyfile at the same
  // count, and which of the two stands is settled only by the next call.
  return { hex, unused, unshared: !sharedMissing && hex !== null && latest?.hex !== hex };
}

// Share the keyfile, which is already saved in localStorage. The next
// wallet turn can retry if the shared store is unwritable.
async function shareSave(hex, seq) {
  if (!sharedMissing) await sharedRecord("latest", { hex, seq }).catch(() => {});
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
// Tell the app, once, that the wallet open here is no longer verified to be
// the one stored: what it shows for that wallet comes off the screen until
// it has checked again. Once per run of failed calls, not at each: the
// app's refresh follows a wallet event, and would otherwise call, fail and
// be told again, over and over, for as long as the failure lasts. A call
// that reconciles, or a check of the stored wallet that answers, ends the
// run.
//
// Told with no wallet open here too, as `announceReplaced` tells: a tab
// that released its wallet (the stored one was removed) still has the app
// that unlocked it, which shows an address again once a check finds the
// wallet restored, and must take it off when a later check does not.
let toldUnverified = false;
// The call holding the lock: the keyfile it started from, and its count.
let turn = null;
function unverified() {
  if (toldUnverified) return;
  toldUnverified = true;
  emitWalletEvent({ type: "wallet_changed" });
}

// `urgent`: a call that must finish, which a hidden tab still makes
// (wallet-lock.js); every other call there waits until the tab is shown,
// or as `standAside` says (wallet-driver.js).
function locked(fn, options) {
  const urgent = options?.urgent === true;
  const standAside = options?.standAside;
  let entered = false;
  const body = async () => {
    entered = true;
    // A restore staged by a call that did not get to commit it (its lock
    // was lost, or its cleanup threw) is not this call's to commit.
    restoring = null;
    let copies;
    try {
      copies = await walletCopies();
    } catch (e) {
      // The stored copies could not be read, so the wallet open here is not
      // known to be the one stored: one read can have found a replacement
      // and the next one failed.
      unverified();
      throw e;
    }
    let { latest, stored, seq, removedStored, removedLatest } = copies;
    // Whether this call has seen that the wallet open here is no longer the
    // one stored: removed, or the keyfile this call selects (another tab's
    // newer one, or what this tab's storage has since heard) is not the one
    // the open wallet was loaded from.
    const selected = sharedIsNewer(latest, stored, seq) ? latest.hex : stored;
    // With none open (this tab released it when the stored one was removed)
    // the app may still show an address, of the keyfile a check last read
    // (`lastChecked`): the wallet restored since. That one is compared.
    const shown = wallet ? loaded : (lastChecked.keyfile ?? null);
    // With one open, the keyfile a check last read counts as well: it may
    // be a newer one than the open wallet's, whose addresses the views show.
    const checkedLast = lastChecked.keyfile ?? null;
    const observed =
      (Boolean(wallet) || shown !== null) &&
      (Boolean(removedStored) || selected !== shown || (checkedLast !== null && selected !== checkedLast));
    let before;
    try {
      if (removedStored || removedLatest) {
        // Record the highest known revision of each rejected wallet before
        // dropping copies. A later restore of it must outrank any parked tab.
        const revisions = new Map();
        for (const [removed, saved] of [[removedStored, seq], [removedLatest, latest?.seq]]) {
          if (removed && saved > (revisions.get(removed.owner) ?? removed.seq)) revisions.set(removed.owner, saved);
        }
        for (const [owner, saved] of revisions) await writeRemoval(owner, saved);
        const rejected = Math.max(seq, latest?.seq ?? 0, removedStored?.seq ?? 0, removedLatest?.seq ?? 0);
        if (removedLatest) {
          await sharedRecord("latest", null);
          latest = undefined;
        }
        if (removedStored) {
          localStorage.removeItem(KEYFILE_KEY);
          stored = null;
        }
        if (!latest) {
          seq = rejected + 1;
          countSave(seq);
        }
      }
      if (latest && latest.hex !== stored) {
        if (sharedIsNewer(latest, stored, seq)) {
          // Another tab saved since this one's localStorage last heard.
          localStorage.setItem(KEYFILE_KEY, latest.hex);
          seq = latest.seq;
          mirrorSharedSequence(seq);
        } else {
          // Saved here by a call that did not get to share it: still the newest.
          seq = Math.max(seq, latest.seq) + 1;
          mirrorSharedSequence(seq);
          await shareSave(stored, seq);
        }
      } else if (latest && latest.seq > seq) {
        // A restore or save can commit in IndexedDB even when the local
        // sequence write failed. Recover it before saving another revision.
        seq = latest.seq;
        mirrorSharedSequence(seq);
      }
      before = localStorage.getItem(KEYFILE_KEY);
      if (wallet && before === null) {
        // No keyfile is left to open: this call found the wallet removed, or
        // this tab's storage had already heard of its removal in another tab.
        // The wallet open here is released, not reopened from nothing.
        wallet.free();
        wallet = null;
        emitWalletEvent({ type: "wallet_changed" });
      } else if (wallet && before !== loaded) {
        const previous = wallet;
        load(await previous.reopen());
        previous.free();
        emitWalletEvent({ type: "wallet_reloaded" });
      } else if (!wallet && shown !== null && before !== shown) {
        // No wallet is open, and the keyfile a check last read for display
        // is not the one stored now: the app is told, as a check that found
        // this would tell it (`announceReplaced`), and the next check
        // compares afresh.
        lastChecked = { keyfile: undefined, owner: null, addresses: null, changes: loadedChanges };
        emitWalletEvent({ type: "wallet_changed" });
      } else if (wallet && lastChecked.addresses && before !== lastChecked.keyfile) {
        // The open wallet's own keyfile is the one stored, and a check has
        // since read another: a newer one another tab saved, whose addresses
        // the views may show, before the store went back to this one (the
        // same backup restored). Where this one lacks an address that one
        // held, the app is told; a keyfile that only adds to what was
        // checked is this wallet's own save, and says nothing.
        if (loadedAddresses.keyfile !== before) {
          loadedAddresses = { keyfile: before, addresses: GlassWallet.keyfile_addresses(network, before) ?? [] };
        }
        const held = (loadedAddresses.set ??= new Set(loadedAddresses.addresses));
        for (const address of lastChecked.addresses) {
          if (held.has(address)) continue;
          lastChecked = { keyfile: undefined, owner: null, addresses: null, changes: loadedChanges };
          emitWalletEvent({ type: "wallet_changed" });
          break;
        }
      }
    } catch (e) {
      // The change was seen, and taking it in failed (a write to this
      // tab's storage, say): the app is told all the same, so that what it
      // shows for the wallet open here comes off the screen until it has
      // been verified again. The next call tries the reconciliation again.
      if (observed) unverified();
      throw e;
    }
    toldUnverified = false;
    setLoaded(before);
    // Metadata activation may have failed while this keyfile still opened.
    // Retry under the wallet lock, including after another tab changed only
    // the metadata generation or storage recovered without a keyfile change.
    if (wallet) activateMetadata(wallet);
    turn = { before, seq };
    try {
      return await fn();
    } finally {
      turn = null;
      // Taken and cleared before anything here that can throw: a staged
      // restore belongs to this call alone.
      const restore = restoring;
      restoring = null;
      const now = localStorage.getItem(KEYFILE_KEY);
      if (restore) {
        // The restored keyfile is staged (`restore.hex`): the stored one is
        // untouched until the restore is committed between tabs
        // (`commitRestore`). A commit that fails therefore leaves nothing to
        // undo: the wallet stored before is still the one stored, here and
        // in the shared copy.
        try {
          const replaced = restore.replace && before !== null ? keyfileIdentity(before) : null;
          seq = sharedMissing ? seq + 1 : await commitRestore(restore.hex, seq, keyfileIdentity(restore.hex), replaced);
        } catch {
          throw new Error("Could not save the restored wallet. Nothing was restored: try again.");
        }
        try {
          localStorage.setItem(KEYFILE_KEY, restore.hex);
        } catch {
          // Without a shared store this write is the whole restore, and it
          // changed nothing. With one, the restore has committed there: it
          // is the wallet of this browser now, and this tab takes it from
          // the shared copy at its next call, once it has room to.
          if (sharedMissing) throw new Error("Could not save the restored wallet. Nothing was restored: try again.");
          throw new Error("The wallet was restored, but this browser's storage is full. Free some space and reload: Create then opens it.");
        }
        // The restore has committed. A full local store cannot undo the
        // shared revision, and the next turn can read its sequence there.
        countSave(seq);
        try { sessionStorage.removeItem(NEXT_REQUEST_KEY); } catch {}
        // Activation retires the old wallet's UI metadata irreversibly, so
        // it starts only after the restore can no longer be rolled back.
        // Should the open fail, `loaded` still names the old keyfile, and
        // the next call opens the wallet again from the restored one.
        const restored = await GlassWallet.open(network);
        setLoaded(restore.hex);
        const priorWallet = wallet;
        attach(restored);
        priorWallet?.free();
        restore.asking = askHandle();
        serialized(() => wallet === restored && issueAhead(restored)).catch(() => {});
        syncAppData();
      } else {
        setLoaded(now);
        if (now !== null && (now !== before || (!latest && !sharedMissing))) {
          if (now !== before) {
            seq += 1;
            countSave(seq);
          }
          await shareSave(now, seq);
        }
      }
    }
  };
  return walletLock.request(body, { urgent, standAside }).catch((error) => {
    if (!entered && isStorageBlockedError(error)) throw storageBlockedError();
    throw error;
  });
}

// Another tab saved the wallet: show what it did.
// A whole-store clear comes with no key. Told with no wallet open here too:
// a tab that released its wallet can show an address again once a check
// finds the wallet restored.
addEventListener("storage", (event) => {
  if (event.key === KEYFILE_KEY || event.key === null) emitWalletEvent({ type: "wallet_changed" });
});

// Bind the metadata to `instance` on this network. The wasm derives the
// network identity, so this runs only once it has loaded, which an open
// wallet shows. The chain is no part of that identity, but payment requests
// are written for one chain, so it is part of the scope.
function activateMetadata(instance) {
  metadata.activate(instance.identity(), [network.chain, GlassWallet.network_id(network)]);
}

// A network whose proofs are MORPS's (network.json names its `morps_key`)
// needs its key directory before any wallet is made or opened: the site
// serves it beside the app. A build names it by its content under assets/
// (`MORPS_KEYS_URL`, build.mjs), so a browser keeps it across deploys;
// unbuilt, the app reads it at /morps-keys.bin.
// Its download is tried as the wasm's is (`downloaded`); setting the keys is
// not, as nothing about the connection changes how that goes.
async function loadMorpsKeys() {
  if (!network.morps_key) return;
  const keys = await downloaded(async () => {
    const keysUrl = typeof MORPS_KEYS_URL === "string" ? MORPS_KEYS_URL : "/morps-keys.bin";
    const response = await fetch(new URL(keysUrl, location.origin));
    if (!response.ok) throw new Error(`The network's proof keys did not load (${response.status})`);
    return new Uint8Array(await response.arrayBuffer());
  });
  GlassWallet.set_morps_keys(keys);
  // The page's own module decides the keyfiles it reads (`keyfile_identity`
  // and the like) with the network's prover, as an opened wallet would.
  GlassWallet.load_prover(network);
}

// A browser whose policy refuses to compile the wasm still has
// `WebAssembly`, so index.html offers Create. WebKit tells that refusal by
// naming the policy: a CompileError (or, in some builds, an EvalError)
// "Refused to create a WebAssembly object because 'unsafe-eval' or
// 'wasm-unsafe-eval' is not an allowed source of script in the following
// Content Security Policy directive". That is told as `WalletWasmBlocked`,
// with what to do, whatever the error's name. Any other module that does
// not compile or link (a CompileError or LinkError: a damaged or stale
// download, as often as anything) is told as `WalletWasmFailed`, offering a
// reload, as nothing says the browser blocks it. Known by name, since the
// error can come from another realm. Either comes the same way every time,
// so neither is tried again. Anything else is taken as a download that did
// not finish (a fetch's TypeError, a body a lossy connection aborted, a
// response that was not OK): that is tried again after a pause, and told as
// `WalletWasmDownloadFailed` once every try has failed. The user's next
// action that needs the wasm starts the tries afresh.
const WASM_POLICY_REFUSAL = /Content Security Policy|wasm-unsafe-eval|Refused to (create|compile)/i;
const WASM_BLOCKED_MESSAGE =
  "This browser would not start the wallet’s WebAssembly. Safari’s Lockdown Mode or a browser policy can block it: turn Lockdown Mode off for this site, or open the wallet in another browser.";
const WASM_FAILED_MESSAGE =
  "Could not load the wallet. Reload to try again, or open the wallet in another browser if it keeps failing.";
const WASM_DOWNLOAD_FAILED_MESSAGE =
  "Could not download the wallet. Check your connection and try again.";
// The pause before each try after the first: three tries in all.
const DOWNLOAD_PAUSES_MS = [1000, 2000];

function wasmLoadError(err) {
  const unbuilt = err?.name === "CompileError" || err?.name === "LinkError";
  // The policy check comes first: its refusal is a CompileError too.
  if (err?.name === "EvalError" || (unbuilt && WASM_POLICY_REFUSAL.test(String(err.message)))) {
    return Object.assign(new Error(WASM_BLOCKED_MESSAGE, { cause: err }), { name: "WalletWasmBlocked" });
  }
  if (unbuilt) {
    return Object.assign(new Error(WASM_FAILED_MESSAGE, { cause: err }), { name: "WalletWasmFailed" });
  }
  return null;
}

// What `download` gives, tried again after each pause while it fails as a
// download does. The module's `init` keeps nothing of a failed try, so a try
// again fetches again.
async function downloaded(download) {
  for (let tried = 0; ; tried++) {
    try {
      return await download();
    } catch (err) {
      const told = wasmLoadError(err);
      if (told) throw told;
      if (tried === DOWNLOAD_PAUSES_MS.length) {
        throw Object.assign(new Error(WASM_DOWNLOAD_FAILED_MESSAGE, { cause: err }), { name: "WalletWasmDownloadFailed" });
      }
      await new Promise((resolve) => setTimeout(resolve, DOWNLOAD_PAUSES_MS[tried]));
    }
  }
}

async function ensureReady() {
  if (!ready) {
    ready = downloaded(() => init({ module_or_path: new URL(wasmUrl, location.origin) }))
      .then(loadMorpsKeys)
      .catch((err) => {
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

// The backup words of the wallet `view` names, which the backup view the
// hold was made in shows: refused once another is installed.
function backupWords(view) {
  return bound(view, async (w) => (await w.mnemonic()) || "");
}

function load(instance) {
  activateMetadata(instance);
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
    activateMetadata(requireWallet());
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

// The tabs shown run the background cycle; a hidden one waits until it is
// shown again. A browser can freeze a hidden tab (Android does) in the
// middle of a cycle's call, holding the wallet's lock, and every other tab,
// a payment link just opened included, would wait for it until it is shown
// (wallet-lock.js). The deliveries, retries and backups a hidden tab would
// make are made by the next tab shown.

function startBackground() {
  stopBackground();
  const run = backgroundRun;
  // One cycle at a time, the next scheduled only once this one has finished:
  // a slow courier then delays the cycle instead of piling calls up in the
  // queue ahead of the user's own.
  const tick = async () => {
    try {
      await walletLock.whenVisible();
      if (run !== backgroundRun) return;
      await cycle().catch(() => {});
      // Whatever changed since the last cycle, this one's changes included.
      if (backups) await backUp();
    } finally {
      const every = network.sequencing === "validator" ? BACKGROUND_MS_VALIDATOR_SEQUENCED : BACKGROUND_MS;
      if (run === backgroundRun) backgroundTimer = setTimeout(tick, every);
    }
  };
  tick();
  emitWalletEvent({ type: "stream_connected" });
}

// Back the wallet up; why it failed is kept (`backupError`) until an upload
// succeeds.
// A backup whose app data could not be brought level first is made all the
// same, and said to be incomplete until a later cycle brings it level, with
// why (`syncAppDataLocked`): the browser's storage refused a write, which
// freeing some helps, or the unclaimed gifts here are more than a backup's
// app data holds (`APP_DATA_BUDGET`), where only fewer of them help:
// everything else, claimed gifts included, was left out before any of them.
// An unclaimed gift leaves the count once its link is claimed, by whoever
// it was sent to or by the giver pasting it into Send. Where carried rows
// (gift records this browser could not write yet) took the room, freeing
// storage is what helps: they land here and stop being carried.
const INCOMPLETE_BACKUP = {
  carried: "backed up, but gift records this browser could not save yet fill the backup, so some unclaimed gift links are left out: free some browser storage so this wallet's gift records can finish restoring",
  both: "backed up, but gift records this browser could not save yet, and more unclaimed gift links than a backup holds, leave some links out: free some browser storage so this wallet's gift records can finish restoring, and send unclaimed links or paste one into Send to take its coins back",
  storage: "backed up, but the backup may not hold the newest gift links and labels: free some browser storage",
  budget: "backed up, but this wallet has more unclaimed gift links than a backup holds, so some are left out: send them, or take back those no longer needed (Take back in Activity, or paste one into Send)",
};
async function backUp() {
  const failure = await serialized(async () => {
    let short = "storage";
    try { short = await syncAppDataLocked(); } catch {}
    await requireWallet().back_up();
    return short;
  }).then(
    (short) => (short ? INCOMPLETE_BACKUP[short] : null),
    (e) => String(e?.message || e),
  );
  if (failure !== backupFailure) {
    backupFailure = failure;
    emitWalletEvent({ type: "backup_changed" });
  }
}

// Keep the browser's wallet data and the wallet's app data level: what the
// wallet holds and the browser lacks is put back once per wallet (a restore,
// or a browser that never had it), then what the browser holds goes into the
// wallet, which makes a backup due. Best effort: failing only leaves the
// backup without it until the next cycle. The app calls it too, right after
// a change the blob must take before the page can close (an entry label).
async function syncAppData() {
  try {
    await serialized(() => syncAppDataLocked());
  } catch {}
}

// The same, for a caller in the wallet's queue. Resolves with null where the
// blob written holds every gift here, or "budget" where gifts were left out
// for its size ("carried" where carried rows, kept whole, took the room and
// the rest would fit once they are stored here, "both" where it would not);
// throws where it could not be written (storage refused it,
// or the gifts only the wallet's blob holds do not fit).
async function syncAppDataLocked() {
  const w = requireWallet();
  const view = metadata.bind();
  // Once per wallet binding the wallet's app data is put back; after that,
  // while gift rows are carried (a store or status write that failed), they
  // are tried again by the same path, each dropped once it lands.
  if (appDataMerged !== view.token || appDataCarried.length) {
    const before = JSON.stringify(appDataCarried);
    const raw = appDataMerged !== view.token ? w.app_data() : appData.carriedBlob(appDataCarried);
    const { changed, unstored } = view.held((held) => appData.merge(raw, held));
    appDataMerged = view.token;
    appDataCarried = unstored;
    // Activity shows a carried status over the record's (`carriedGifts`).
    if (changed || JSON.stringify(unstored) !== before) metadata.refresh();
  }
  const omitted = { gifts: 0, carried: 0 };
  const encoded = appData.encode(ownedBy(w), appDataCarried, omitted);
  // Gifts whose only copy is the wallet's blob do not fit beside what is
  // here: that blob stays as it is, rather than be replaced without them.
  if (encoded === null) throw new Error("The wallet's app data does not fit what this browser holds");
  if (encoded !== w.app_data()) await w.set_app_data(encoded);
  if (!omitted.gifts) return null;
  if (!omitted.carried) return "budget";
  // "carried" only where the gifts left out would fit once the carried rows
  // are stored here; "both" where they still would not.
  const landed = { gifts: 0, carried: 0 };
  appData.encode(ownedBy(w), appDataCarried, landed, true);
  return landed.gifts ? "both" : "carried";
}

// The gift rows of the wallet's app data this browser has not stored yet,
// or whose status it has not written yet (`syncAppDataLocked`).
function carriedGifts() {
  return appDataCarried;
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
  return serialized(clearUnused);
}

// The take itself, inside a wallet call. A mark that cannot be read is not
// taken for no mark: left standing, it would let a restore in another tab
// replace the wallet the user is now using. The read is tried as the shared
// keyfile's is, and then the take fails; so does a mark that cannot be
// cleared.
async function clearUnused() {
  const unused = await storedUnused();
  const hex = localStorage.getItem(KEYFILE_KEY);
  // No mark, and no keyfile of this wallet shared either (none at all, or
  // one of a wallet this one replaced): a wallet made while the store took
  // no writes (Create goes on without the mark, and the keyfile's share
  // fails with it). It is in the same position as a marked one.
  let unshared = false;
  if (!unused && !sharedMissing && hex !== null) {
    const latest = await readShared();
    if (latest && latest.hex !== hex) await ensureReady();
    unshared = !latest || (latest.hex !== hex && keyfileIdentity(latest.hex) !== keyfileIdentity(hex));
  }
  if (unused || unshared) {
    // The keyfile is shared in the transaction that clears the mark, at the
    // count this call's own share would give it (`turn`). A take reported
    // with no keyfile in the shared store would leave nothing there of the
    // wallet just taken: a tab whose localStorage has not yet heard of it
    // would read an empty browser, and restore another wallet over it.
    // Failed as an unread store is, so that what waits on the wallet's
    // opening tries the take again (`WalletUnreconciled`).
    const seq = turn && hex !== turn.before ? turn.seq + 1 : (turn?.seq ?? 0);
    await takeShared(hex, seq).catch((error) => {
      if (isStorageBlockedError(error)) throw storageBlockedError();
      throw Object.assign(new Error("Could not save the wallet. Try again."), { code: "WalletUnreconciled" });
    });
  }
  return unused;
}

// The unused mark cleared, and the keyfile `hex` shared at count `seq`, in
// one transaction.
function takeShared(hex, seq) {
  return sharedStore().then(
    (db) =>
      new Promise((resolve, reject) => {
        const tx = db.transaction("keyfile", "readwrite");
        const store = tx.objectStore("keyfile");
        if (hex !== null) store.put({ hex, seq }, "latest");
        store.delete(UNUSED);
        tx.oncomplete = () => {
          setUnusedHint(false);
          resolve();
        };
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error ?? new Error("The transaction was aborted"));
      }),
  );
}

function stopBackground() {
  backgroundRun += 1;
  if (backgroundTimer) clearTimeout(backgroundTimer);
  backgroundTimer = null;
}

function downloadHandoff(file) {
  const url = URL.createObjectURL(file);
  const link = document.createElement("a");
  link.href = url;
  link.download = file.name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// The first line of the placeholder file earlier builds shared for a payment
// whose courier carries its proof. Such a file carries no coin; Import a coin
// proof still recognises one a user saved, and says so.
const PROOF_PLACEHOLDER_HEADER = "Shielded CSV coin proof for transfer ";

// Share a transfer's sealed handoff as a file, or save it where files cannot be
// shared: the coin proof `prepareHandoff` built ahead from the keyfile, sealed
// to the payee, the same for every finalised payment whether or not a courier
// also carries it. The file is made at the tap, from what was prepared, and
// handed out in the wallet turn that checks it may be, as `handOutRequest`
// hands out a request: share() is called there before anything else is
// awaited, which a browser allows while the tap is recent.
//
// `view` is the screen's that offers the share; `handoff`, prepared for it
// (`prepareHandoff`), is shared only for that view and payment, and nothing
// is shared without one. The file is handed out only while the wallet open is
// still the one `view` names, checked under its lock before the share or
// download starts (`bound`): a handoff prepared under a view that matches the
// screen's still names a wallet another tab may have replaced since. The
// share is started in that turn and not waited for there; the call itself
// resolves once the share sheet has closed or the download has started. Only
// a handoff that is the payment's delivery (`handOver`: the payment has no
// courier) is marked shared, in the wallet the view names, which counts it
// as delivered; a courier payment's delivery state is left to its courier.
async function shareHandoff(view, id, handoff) {
  if (!handoff || !sameView(handoff.view, view) || handoff.id !== id) return;
  // Named as the wallet file is (`shielded-csv-wallet-<date>.wallet`); Import
  // a coin proof reads any file, whatever its name.
  const filename = `shielded-csv-coin-proof-${new Date().toISOString().slice(0, 10)}.txt`;
  const file = new File([handoff.text], filename, { type: "text/plain" });
  // A share that fails falls back to a download, started only once the
  // wallet is checked again under its lock: the share sheet may have been
  // open while another tab replaced the wallet.
  const { handed } = await bound(view, () => ({ handed: handOverHandoff(file, (start) => bound(view, start)) }));
  // Waited for outside any wallet turn, for every payment: the caller shows
  // the hand-out as under way until the share sheet has closed. A browser
  // can take a second to put the sheet up (Chrome on macOS), and a second
  // share asked for meanwhile is refused and saved as a download instead.
  const done = await handed;
  if (handoff.handOver && done) await bound(view, (wallet) => wallet.mark_handoff_shared(BigInt(id)));
}

// The share sheet on phones and tablets (a coarse pointer), as for a
// request (`RequestPanel`); a desktop browser saves the file. On a desktop
// a download is the usual way to hand a file on, and Chrome on macOS can
// cancel a file share without ever showing its sheet (`AbortError`, which
// reads as the user closing it), handing nothing out.
function sharesFiles(file) {
  const touch = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  return touch && !!navigator.canShare?.({ files: [file] });
}

// Whether `file` was handed over: shared, or its download started. Not when
// the user closed the share sheet. Starts at once, so a share sheet opens
// within the call. A share that fails is saved instead, through
// `checked(start)`, which starts the download only where the wallet is
// still the one the file was made for (false, nothing started, otherwise).
// That includes a share the browser refuses (`NotAllowedError`: Safari, once
// the tap that asked is too long ago, as after a long wait for the wallet's
// lock); only the user closing the share sheet (`AbortError`) saves nothing.
function handOverHandoff(file, checked) {
  if (!sharesFiles(file)) {
    downloadHandoff(file);
    return Promise.resolve(true);
  }
  return navigator.share({ files: [file] }).then(() => true, (e) => {
    if (e?.name === "AbortError") return false;
    return checked(() => downloadHandoff(file)).then(() => true, () => false);
  });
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
    // this tab looked. Read once, and a read that fails stops the call: taken
    // for no wallet, or for one that does not parse, it would let the clear
    // below erase a wallet another tab has just restored.
    const held = localStorage.getItem(KEYFILE_KEY);
    if (held !== null && keyfileIdentity(held) !== null) throw new Error("This browser holds a wallet already");
    // Marked unused first. One made ahead is made only where the mark is
    // kept: elsewhere a restore could never replace it, and a reload would
    // take it as the user's, so there Create makes the wallet instead.
    await sharedRecord(UNUSED, true).then(
      () => setUnusedHint(true),
      (e) => {
        if (ahead) throw e;
      },
    );
    // Cleared inside the queue: an old wallet's step still in flight cannot
    // save its keyfile back after the clear.
    GlassWallet.clear_keyfile();
    try { sessionStorage.removeItem(NEXT_REQUEST_KEY); } catch {}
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
  await ensureReady();
  const typed = (mnemonic || "").trim();
  let words = typed;
  // The words are matched against the keyfile the lock has reconciled,
  // and that wallet opened and taken, in one call under the lock. Matched
  // against this tab's copy before it, they could be those of a wallet
  // another tab has replaced since: the call would then open the wallet
  // restored there, and report it unlocked by words that are not its own.
  const restored = await serialized(async () => {
    // A keyfile that does not parse has no words to match. Words typed
    // then go to the backup restore, which keeps its own checks of what
    // it may replace; with none typed, there is nothing else to open.
    let stored = "";
    try {
      stored = GlassWallet.stored_mnemonic() || "";
    } catch (e) {
      if (!typed) throw e;
    }
    words = typed || stored;
    if (!words) throw new Error("mnemonic is required");
    if (!stored || words !== stored) return true;
    attach(await GlassWallet.open(network));
    await issueAhead(wallet);
    backups = true;
    await clearUnused();
    return false;
  });
  if (restored) {
    await restoreWords(words);
    await takeWallet();
  }
  return { mnemonic: words, restored };
}

// A wallet stored here that is not the unused one made here may hold coins
// and pending payments: a restore refuses to replace it (as the wasm does).
// What else it refuses is said in the app's words too.
function refusal(e) {
  if (/holds a wallet already/.test(e.message)) return new Error("This browser holds a wallet already: reload to open it");
  if (/was made on network/.test(e.message)) return new Error("This wallet is from another network, or from before the network was restarted. Its coins can't be used on this network.");
  if (/keyfile is not a valid wallet/.test(e.message)) return new Error("This file can't be opened. It may be damaged, not a wallet file, or from another version of the app, such as one used before the network was restarted.");
  return e;
}

// A wallet restored here, where the network has a names service, is asked
// once which X handle it linked, if any (main.jsx, `RestoreHandle`): its
// backup may predate uploads that gave senders addresses it no longer
// counts. The question (tips.js, `RESTORE_KEY`) is saved in the restored
// wallet's metadata as the restore opened it, in the lock's turn, so
// another wallet installed before the write is not asked, and a reload
// before it is answered asks again. It is awaited once the restore's own
// turn is over. A save that fails is not dropped: the question is held here
// for that copy of the wallet (`heldAsk`, by its view: wallet-view.js),
// which main.jsx shows as asked, saying it is not saved, and writes once
// storage takes it. The question names the restored keyfile's instance
// (tips.js, `restoreAsked`), which every restore makes afresh, so an answer
// saved by an earlier restore of the same wallet does not settle it.
let heldAsk = null;
function askHandle() {
  if (!network.names) return Promise.resolve();
  const view = viewOf(wallet);
  const question = restoreAsked(view.instance);
  return metadata.bind().transact((tx) => tx.setItem(RESTORE_KEY, restoreSaved(question))).then(
    () => { heldAsk = null; },
    () => { heldAsk = { identity: view.identity, instance: view.instance, question }; },
  );
}
const heldFor = (view) => !!heldAsk && isView(view) && heldBy(heldAsk, view.identity, view.instance);

// Restore the wallet `words` backed up at the courier, replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background — once the backup is found.
async function restoreWords(words) {
  await ensureReady();
  let staged = null;
  await serialized(async () => {
    const replace = await storedUnused();
    // Fetched and checked, not stored: the lock commits it (`restoring`).
    const hex = await GlassWallet.restored_keyfile(network, words, replace).catch((e) => {
      throw /no backup/.test(e.message) ? new Error("No backup found for these words") : refusal(e);
    });
    restoring = staged = { hex, replace };
  });
  milestone("backup_restored");
  // The restored wallet's question for its X handle, asked as the lock
  // opened it (`askHandle`).
  await staged?.asking;
}

// Restore a wallet from its saved file (`saveKeyfile`), replacing the one in
// this browser — on the login screen, the unused wallet made in the
// background.
async function restoreKeyfile(file) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  await ensureReady();
  let staged = null;
  await serialized(async () => {
    const replace = await storedUnused();
    // Checked, not stored: the lock commits it (`restoring`).
    let hex;
    try {
      hex = GlassWallet.checked_keyfile(network, bytes, replace);
    } catch (e) {
      throw refusal(e);
    }
    restoring = staged = { hex, replace };
  });
  await staged?.asking;
  backups = true;
}

// The wallet as a file to keep somewhere safe: the share sheet where the
// device has one (Files, a password manager, …), else a download. Anyone
// with the file can spend the wallet. The app data is brought level first,
// so a gift just funded is in the file with its secret, not only its
// payment. Where that falls short the file is still given, its keyfile being
// whole, and `stale` says why it may lack gift links and labels: "storage"
// (a write was refused), "budget" (more gifts than the app data holds) or
// "carried" (gift records not yet saved here took the room) or "both";
// false where it holds them all. Resolves with `{ handed, stale }`.
// The wallet `view` names, as a file: the backup view's Save wallet file,
// refused once another wallet (another copy of the same seed included) is
// installed.
async function saveKeyfile(view) {
  let stale = false;
  const bytes = await bound(view, async (w) => {
    try { stale = (await syncAppDataLocked()) ?? false; } catch { stale = "storage"; }
    return w.export_keyfile();
  });
  const handed = await shareKeyfile(bytes, `shielded-csv-wallet-${new Date().toISOString().slice(0, 10)}.wallet`);
  return { handed, stale };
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
    try {
      await openStored();
    } catch (opening) {
      // What was stored was this tab's stale copy of a wallet removed in
      // another tab: the lock took it away, and nothing is stored now. The
      // wallet asked for is made after all.
      if (hasStoredWallet()) throw opening;
      return { mnemonic: (await createFresh(ahead, mint)).mnemonic };
    }
    return { mnemonic: await storedMnemonic() };
  }
}

// A stored keyfile in a format this app cannot read (an older one): it holds
// nothing this app can spend, so a new wallet may replace it.
let storedUnreadable = false;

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
    // The lock found the wallet removed in another tab (`removalOf`).
    if (!GlassWallet.exists()) throw new Error("This wallet was removed from this browser");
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
    // A browser without IndexedDB shares no copy: this tab's is the only one.
    const latest = await readShared().catch(() => {
      throw new Error("Could not check for a newer copy of this wallet. Nothing was removed.");
    });
    if (latest && latest.hex !== stored) previousRemoval.changed();
    previousRemoval.check(stored);
    if (!sharedMissing) {
      // The copy shared between tabs goes first, so no tab's next call
      // brings the old keyfile back; if it cannot be deleted, the keyfile
      // stays too. The removal is recorded before it, under the wallet's
      // identity, with the count of its last save: a tab that still reads
      // the keyfile in its localStorage then knows it for the one removed
      // (`removalOf`).
      const owner = GlassWallet.keyfile_identity(stored);
      if (typeof owner !== "string") throw new Error("This browser's wallet has changed: reload to open it");
      const seq = Math.max(Number(localStorage.getItem(SEQ_KEY)) || 0, latest?.seq ?? 0);
      await writeRemoval(owner, seq);
      if (latest) await sharedRecord("latest", null);
      await sharedRecord(UNUSED, null).then(() => setUnusedHint(false), () => {});
      GlassWallet.clear_keyfile();
      // After the keyfile, and one past the record: whatever is saved here
      // next is past the removal from its first byte, counted or not.
      localStorage.setItem(SEQ_KEY, String(seq + 1));
    } else {
      GlassWallet.clear_keyfile();
    }
    try { sessionStorage.removeItem(NEXT_REQUEST_KEY); } catch {}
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
  const { available, view } = await serialized(() => {
    const w = requireWallet();
    return { available: Number(w.balance()), view: viewOf(w) };
  });
  return { available, owned: available, incoming: 0, view };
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

// A check of the stored wallet, which reads and changes nothing, can be the
// first to find the wallet replaced: the view that asked withholds its own
// address, and every other view still shows one of the wallet from before.
// The app is told, and all of them check again.
//
// Each check is compared with what was verified before it: the keyfile the
// last check read, which is what the views show addresses of, and the
// keyfile the open wallet was loaded from, where a wallet call has handed
// one out since. Replaced means another wallet's keyfile, none at all, or a
// file of the same wallet lacking an address either of those holds (an
// older file restored). A keyfile that only adds to them is this wallet's
// own save, still under way in a call here or made in another tab, and no
// replacement. A check that reads the same keyfile as the last, with the
// open wallet's keyfile unchanged since, says nothing more; the same keyfile
// coming back after another was read, or after the open wallet reloaded or
// saved (the same backup restored a second time), is compared afresh.
let lastChecked = { keyfile: undefined, owner: null, addresses: null, changes: 0 };
let loadedAddresses = { keyfile: null, addresses: [] };
function announceReplaced(stored, owner, addresses) {
  const last = lastChecked;
  if (last.keyfile === stored && last.changes === loadedChanges) return;
  const changes = loadedChanges;
  let replaced = false;
  // Whether `stored` lacks an address of `held`. Iterated: a wallet can
  // have issued more addresses than a call takes arguments.
  const lacks = (held) => {
    for (const address of held) if (!addresses?.has(address)) return true;
    return false;
  };
  let was = null;
  let compared = false;
  if (last.keyfile != null && last.keyfile !== stored) {
    compared = true;
    was = last.owner;
    replaced = last.addresses ? lacks(last.addresses) : false;
  }
  if (loaded !== null && loaded !== stored) {
    compared = true;
    was ??= metadata.identity;
    if (loadedAddresses.keyfile !== loaded) {
      loadedAddresses = { keyfile: loaded, addresses: GlassWallet.keyfile_addresses(network, loaded) ?? [] };
    }
    replaced ||= lacks(loadedAddresses.addresses);
  }
  replaced = compared && (replaced || stored === null || (was !== null && owner !== was));
  // Recorded once the comparison is made, not before: one that throws
  // partway is made again by the next check, not taken for done.
  lastChecked = { keyfile: stored, owner, addresses, changes };
  if (replaced) emitWalletEvent({ type: "wallet_changed" });
}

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
    const { hex: stored, unused, unshared } = await newestKeyfile();
    if (stored === null) {
      announceReplaced(stored, null, null);
      toldUnverified = false;
      return { owner: null, addresses: null };
    }
    if (verified.keyfile !== stored) {
      verified = { keyfile: stored, owner: GlassWallet.keyfile_owner(network, stored) ?? null };
    }
    const { owner } = verified;
    // Read at each check from the same keyfile text the owner was read
    // from, so the two come from one reading.
    const addresses = owner ? new Set(GlassWallet.keyfile_addresses(network, stored) ?? []) : null;
    announceReplaced(stored, owner, addresses);
    toldUnverified = false;
    return { owner, addresses, unused, unshared };
  } catch {
    // The stored wallet could not be told this time, so nothing shown for
    // the wallet open here is verified any longer: the view that asked
    // withholds its own address, and the others are told, once for a run
    // of failures (`unverified`), to do the same.
    unverified();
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
  // The wallet names the courier set now, should it have changed while this waited.
  const request = await w.new_request(undefined, undefined);
  const owner = w.identity();
  keepIssued([...issued(owner), request], owner);
}

// Issue requests ahead until there are `AHEAD`, inside a wallet call (as the
// wallet opens, before the background cycle's calls queue up). Best effort:
// a cache that cannot be written (a full `sessionStorage`) or an address
// that cannot be issued now leaves the wallet open, with requests made
// directly under its lock (`createLightningInvoice`), and the cache topped up
// later (`topUpIssued`). The opening, creation or restore the wallet is in
// does not fail for it.
async function issueAhead(w) {
  try {
    for (let n = issued(w.identity()).length; n < AHEAD; n++) await issueRequest(w);
  } catch {}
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
  const { owner, addresses, unused, unshared } = await storedWallet();
  // A wallet still marked unused is not yet the user's: until a tab takes
  // it (`takeWallet`), a restore in any tab may replace it, and a payment
  // to an address handed out for it meanwhile would be lost. Whichever tab
  // made it, and whatever this tab's own opening came to, it is treated as
  // a wallet that cannot be told: nothing is handed out, shown or posted.
  if (unused) return { owner: undefined, holds: () => false, take: () => null };
  // Nor for a keyfile saved here and not yet shared between tabs: another
  // tab may have saved a different one at the same count meanwhile, without
  // the addresses this one issued, and the two are told apart only by the
  // next wallet call, which shares this one or takes the other. Every call
  // tries the share again, so the wait ends with the next one that succeeds.
  if (unshared) return { owner: undefined, holds: () => false, take: () => null };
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

// Inside a wallet call: the addresses the keyfile stored now has issued, as
// a Set. Read from the keyfile the lock opened the wallet from and each
// save since wrote, not from the open wallet's memory: an address issued
// there whose save failed is in neither stored copy, and a payment to it is
// not received by the wallet a reload opens.
//
// That keyfile is in the copy shared between tabs before any of them is
// acted on (`requireShared`): an address handed out, or paid to, from a
// keyfile only this tab's localStorage holds is lost with it when a tab
// that has not yet read that write goes on from the older shared copy.
async function savedAddresses() {
  await requireShared();
  const stored = localStorage.getItem(KEYFILE_KEY);
  return new Set(stored === null ? [] : (GlassWallet.keyfile_addresses(network, stored) ?? []));
}

// Inside a wallet call: the keyfile stored now is the one shared between
// tabs, written there now if it is not (the lock's own share of it failed,
// or this call saved it and has yet to end), at the count the call's own
// share would give it (`turn`). Throws, as a store that cannot be read
// does, where it cannot be written.
async function requireShared() {
  if (sharedMissing) return;
  const hex = localStorage.getItem(KEYFILE_KEY);
  if (hex === null || (await readShared())?.hex === hex) return;
  const seq = turn && hex !== turn.before ? turn.seq + 1 : (turn?.seq ?? 0);
  await sharedRecord("latest", { hex, seq }).catch(() => {
    throw Object.assign(new Error("Could not save the wallet. Try again."), { code: "WalletUnreconciled" });
  });
}

// A request issued ahead, handed out once. `null` when none is stored yet,
// or the wallet stored here is not verified to be the one that issued them:
// `createLightningInvoice` makes one then, under the wallet's lock.
async function takeIssuedRequest() {
  return (await checkStored()).take();
}

// A payment request on a fresh diversified address, as an "invoice".
// `owner`: the wallet that issued it, the one the lock opened.
async function createLightningInvoice({ amount_sats = 0 } = {}) {
  const { request, owner } = await serialized(async () => {
    const w = requireWallet();
    return { request: await w.new_request(undefined, undefined), owner: w.identity() };
  });
  return {
    id: request,
    encoded_invoice: request,
    amount_sats,
    owner,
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
      const addresses = await savedAddresses();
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
      request = await w.with_courier(request, DEFAULT_COURIER ?? undefined);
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
  if (!address || !(await serialized(() => (requireWallet(), savedAddresses()))).has(address)) {
    request = (await takeIssuedRequest()) ?? (await createLightningInvoice()).encoded_invoice;
    localStorage.setItem(FAUCET_REQUEST_KEY, request);
  }
  return serialized(() => requireWallet().with_courier(request, DEFAULT_COURIER ?? undefined));
}

// The wallet's side of the faucet's claim tokens (get-coins.js): its token
// requests and the tokens the faucet's responses complete, both derived
// from the seed inside the wallet, and the identity the kept tokens are
// filed under.
// The wallet's side of the faucet's claim tokens, for the wallet `view`
// names: the ask that began for it, and no other.
const faucetTokens = {
  owner: (view) => bound(view, (w) => w.identity()),
  requests: (view, issuer, provider, keys) => bound(view, (w) => w.faucet_token_requests(issuer, provider, keys)),
  finish: (view, issuer, provider, keys, responses) => bound(view, (w) => w.faucet_tokens(issuer, provider, keys, responses)),
};

// Where this network withdraws: `withdraw` in network.json, the bridge's
// address, whose status names the bridge's key and the Lightning payout
// service. Withdraw is offered while the bridge names both; it is asked
// once here, and a bridge that cannot be reached hides nothing. Withdrawals
// already made are followed whenever `withdraw` is set (`createWithdrawRails`).
// The status is judged by the wallet's own reading of it, once the wasm has
// loaded: a check that answers first waits for it, and one whose wasm does
// not load counts as unanswered.
const withdrawRails = createWithdrawRails({
  url: network.withdraw,
  usable: async (body) => {
    await ensureReady();
    return GlassWallet.usable_bridge_status(body);
  },
});
withdrawRails.check();
// An answer the wallet refused is asked for again when the page is shown
// again (and with Activity's checks, main.jsx), so Withdraw comes back
// without a reload once the bridge is put right.
if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") withdrawRails.recheck();
  });
}

// Withdrawals to Bitcoin through the network's bridge (withdraw.js; docs/
// wallet.md, Withdrawals). Every operation is bound to the wallet it was
// begun for (`createWithdrawals`).
const withdrawals = createWithdrawals({ serialized, bound, attempt, requireWallet, viewOf, rails: withdrawRails, chain: network.chain });

// Lightning payments through the payout service the network's bridge names
// (lightning.js; docs/wallet.md, Lightning payments). Each payment is bound
// to the wallet view it was begun for, as withdrawals are.
const lightning = createLightning({ serialized, bound, attempt, requireWallet, viewOf, rails: withdrawRails, journal: (change) => metadata.bind().held(change) });

// Tips to X handles through the network's names service (tips.js; docs/
// wallet.md, Names and tips), where `network.json` names one (`names`):
// without it `available` is false and nothing here is called. Every call
// takes the wallet's turn; failures carry `namesCode` (crates/wallet-wasm).
// Signed calls are dated by the clock `load` sets.
//
// Every call is bound to the wallet it was begun for, as every
// wallet-scoped call is (wallet-driver.js, `bound`): a turn can wait behind
// a restore in this tab or another, and a call begun for one wallet must not
// register, claim, collect, top up, tip, take back or cache a handle's
// bundle with another's keys. The calls are made through `names.as(view)`,
// `view` the token of the wallet the screen read (wallet-view.js), so a
// call begun before a replacement, such as a claim's retry or a sign-in's
// return, still names the wallet it was begun for. In its turn the call is
// refused (`walletChanged`), before the wallet is asked anything and so with
// no request to the service, unless the wallet open is the one the view
// names: the same identity and keyfile instance, which a restore or an
// import of the same seed, here or in another tab, makes afresh; another
// revision of the same keyfile is still that wallet. A missing or malformed
// view is a TypeError.
function namesBoundTo(view) {
  view = requireView(view);
  const call = (fn) => (...args) => bound(view, (w) => fn(w, ...args));
  // A call that hands the service, or a sweep, addresses of this wallet's
  // (a top-up's bundles, a claim's request, a take-back's refund), as a
  // request handed out from the app is (`handOutRequest`): only for a wallet
  // taken as the user's, which no restore may replace, and only from a
  // keyfile in the copy shared between tabs, before the call and again after
  // it, with the addresses it issued. A share that fails fails the call
  // ("Could not save the wallet. Try again.", `WalletUnreconciled`); the
  // wallet's own records of what it handed out (a top-up's pending batch, a
  // claim's address, a take-back's refund) make the retry hand out the same.
  const handing = (fn) =>
    call(async (w, ...args) => {
      if (await storedUnused()) throw Object.assign(new Error("This wallet is not in use here yet. Try again."), { code: "WalletUnreconciled" });
      await requireShared();
      const result = await fn(w, ...args);
      await requireShared();
      return result;
    });
  return {
    // `{ courier, escrow_days, max_bundles, login }`.
    status: call((w) => w.names_status()),
    // Who `handle` names, keeping a registered one's bundle (`GlassWallet.resolve_handle`).
    resolve: call((w, handle) => w.resolve_handle(String(handle))),
    // Drop the bundle kept for a handle whose wallet changed.
    forget: call((w, handle) => w.forget_handle(String(handle))),
    // Pay a tip, classified as any payment (wallet-driver.js `tip`), in
    // the turn of the wallet `view` names.
    tip: (handle, sats, options = {}) => tip(view, handle, sats, options),
    batchLimits: call((w) => ({ balance: Number(w.balance()), escrows: w.escrow_capacity() })),
    // The saved list, in the turn of the wallet `view` names; resumable only
    // in the copy of the wallet that saved it (its keyfile instance).
    loadTipBatch: call(async (w) => {
      const saved = readTipBatch(metadata.bind().getItem(TIP_BATCH_KEY));
      const draft = saved?.draft ?? null;
      const ids = draft ? await w.tip_batch_ids(draft.id) : [];
      return {
        draft, ids,
        resumable: saved?.install === w.instance(),
        delivery: ids.length ? tipBatchDelivery(ids, w.history(), w.tips()) : [],
      };
    }),
    saveTipBatch: call((w, draft) => metadata.bind().held((tx) => {
      if (tx.getItem(TIP_BATCH_KEY) !== null) throw new Error("A tip list is already saved. Reopen it to continue.");
      const saved = JSON.stringify({ draft, install: w.instance(), names: NAMES_ORIGIN });
      readTipBatch(saved, { allowLegacy: false });
      tx.setItem(TIP_BATCH_KEY, saved);
    })),
    sendTipBatch: (draft) => {
      if (typeof navigator.locks?.request !== "function") throw new Error("Sending tip lists requires a browser with Web Locks support");
      const confirmed = JSON.stringify(draft);
      return tipMany(view, draft, async (w) => {
        const saved = readTipBatch(metadata.bind().getItem(TIP_BATCH_KEY));
        if (!saved || JSON.stringify(saved.draft) !== confirmed) throw new Error("This tip list changed. Reopen it to continue.");
        if (saved.install !== w.instance()) throw new Error("This list belongs to a previous wallet installation.");
        // Its handles, and the X accounts a signup list names, go only to
        // the names service the list was made with; a list already paid
        // asks the service nothing more.
        if ((!NAMES_ORIGIN || saved.names !== NAMES_ORIGIN) && !(await w.tip_batch_ids(draft.id)).length) {
          throw new Error("This tip list was made with another tip service than this app uses now, so nothing was sent. Clear it and make the list again.");
        }
      });
    },
    // The wallet is read first: a metadata change is synchronous.
    clearTipBatch: call(async (w, id, paid) => {
      const made = (await w.tip_batch_ids(id)).length > 0;
      return metadata.bind().held((tx) => {
      if (readTipBatch(tx.getItem(TIP_BATCH_KEY))?.draft.id !== id) throw new Error("This tip list changed. Reopen it to continue.");
      if (made !== paid) throw new Error("The wallet already created these tips. Reopen the list to see them.");
      tx.removeItem(TIP_BATCH_KEY);
      });
    }),
    // The escrowed tips, with their escrows' state: `{ tips }`. Every tip's
    // handle is also in its payment's history (`tip`).
    list: call((w) => ({ tips: w.tips() })),
    // Final tips handed over, claims seen, take-backs finished and expired
    // tips taken back.
    refresh: handing((w) => w.refresh_tips(0)),
    // Takes back the one tip in `escrow` (hex, as `list` gives it), or with
    // none every tip to the handle still in escrow.
    takeBack: handing((w, handle, escrow = null) => w.take_back(String(handle), escrow == null ? undefined : String(escrow), 0)),
    // Where the X sign-in starts; it comes back with `#names=…`.
    loginUrl: call((w) => w.name_login_url()),
    // Every call below signed by a name key names the X account (`id`, its
    // numeric id) whose key signs it: one key per account.
    register: call((w, code, id, replace = false) => w.register_name(String(code), String(id), !!replace)),
    account: call((w, handle, id) => w.name_account(String(handle), String(id))),
    // The account (its id) `handle` names when a key of this wallet's holds
    // it, else null: how a restore's typed handles are resolved.
    ownAccount: call((w, handle) => w.own_account(String(handle))),
    // The X accounts (ids) this wallet's keyfile records handing the
    // service addresses for: what a restore recovers by (`recover`,
    // `collectOwed`), whoever holds their handles now.
    savedAccounts: call((w) => w.named_accounts()),
    topUp: handing((w, handle, id, low) => w.top_up_bundles(String(handle), String(id), Number(low))),
    // Takes up the addresses the account `id`'s uploads named, under any
    // handle, from the hint the service keeps for its name key, and keeps
    // the couriers those uploads named among the ones pulled from
    // (`rememberCouriers`, with this wallet alone): whether it moved.
    // Rejects, for the caller to try again, when the couriers cannot be
    // kept.
    recover: async (id) => {
      const recovered = await bound(view, (w) => w.recover_issued(String(id)));
      await rememberCouriers(view, recovered?.couriers);
      return !!recovered?.moved;
    },
    waitingTips: call((w, handle, id) => w.waiting_tips(String(handle), String(id))),
    // Claims every waiting tip, after collecting earlier claims' payouts.
    claimTips: handing((w, handle, id) => w.claim_tips(String(handle), String(id))),
    // The payouts the service keeps for this wallet's claims under a handle,
    // linked to it or not any more, credited here and acknowledged a page at a
    // time: `[{ escrow, address, coin, amount, state }]`.
    collect: call((w, handle, id) => w.collect_payouts(String(handle), String(id))),
    // The same under every handle, asked by the account `id`'s name key
    // alone: `[{ escrow, handle, address, coin, amount, state }]`, `handle`
    // the one each tip was claimed under.
    collectOwed: call((w, id) => w.collect_owed(String(id))),
    // Which of `coins` (payout coins, hex) this wallet holds, from its saved
    // state as of this call: the latest keyfile any tab saved, so a payout
    // another tab credited counts here too.
    received: call((w, coins) => w.received_coins((Array.isArray(coins) ? coins : []).map(String))),
  };
}

const names = {
  available: !!network.names,
  origin: NAMES_ORIGIN,
  // The calls of the wallet `view` names (`namesBoundTo`).
  as: (view) => namesBoundTo(view),
  // Batch drafts and spends share the wallet lock, including across tabs.
  batchAvailable: typeof navigator.locks?.request === "function",
  // The restore's question this page holds unsaved (`askHandle`) for the
  // wallet `view` names: the question (tips.js, `restoreAsked`), else null;
  // and forgetting it once that wallet's question is saved or answered.
  heldAsk: (view) => (heldFor(view) ? heldAsk.question : null),
  forgetAsk: (view) => { if (heldFor(view)) heldAsk = null; },
  // The keyfile instance of the wallet `view` names (wallet-view.js): what
  // a saved restore question must name to stand (tips.js, `restoreShown`).
  install: (view) => (isView(view) ? view.instance : null),
  // The X account's preview, `handle` lowercase (tips.js, `lookupProfile`):
  // a plain request to the service, no wallet's turn and nothing signed,
  // since it names nothing of this wallet. Never rejects.
  profile: (handle) => lookupProfile(network.names, String(handle)),
  // Where the service relays the account's picture.
  pictureUrl: (handle) => pictureUrl(network.names, String(handle)),
};

// The courier new requests name (`null`: none), the network's own, and
// every courier the wallet open pulls from: those chosen in this browser
// and those its own recovery found (`recoveredCouriers`).
function courier() {
  return { current: network.courier ?? null, standard: DEFAULT_COURIER, known: couriersUsed() };
}

// Whether `url` answers as a courier: its health check says it is up (a
// mailbox is listed with a signature only the wallet can make).
async function checkCourier(url) {
  const res = await fetch(`${url.replace(/\/+$/, "")}/health`, { signal: AbortSignal.timeout(5000) });
  if (!res.ok || (await res.text()).trim() !== "OK") throw new Error("That address does not answer as a courier");
}

// `request` naming the current courier (or none), on the same address, signed
// again by the wallet: call it inside the wallet's queue.
function withCourier(request) {
  return requireWallet().with_courier(request, network.courier ?? undefined);
}

// `request` naming the current courier, signed again in the wallet's queue.
function nameCourier(request) {
  return serialized(() => withCourier(request));
}

// Name `url` as the courier new requests and every contact's cards name, or
// none (`null`). The wallet takes it up in its queue, behind whatever the
// background cycle is doing, tells each contact, and rewrites the requests
// issued ahead to name it, on the same addresses; the returned promise waits
// for all that, and the choice is remembered only once the wallet has it. With
// none, the cards name no courier: contacts are to pay directly and send
// nothing. A contact the update cannot reach yet is told by a later pull.
//
// For the wallet `view` names, whose settings showed the choice.
function setCourier(view, url) {
  const chosen = url ? url.replace(/\/+$/, "") : null;
  return ensureReady().then(() => bound(view, async (w) => {
    const previous = network.courier;
    network.courier = chosen;
    try {
      try {
        // Rewritten for whoever kept them: handing one out still waits on its
        // owner being the wallet here.
        const kept = keptRequests();
        if (kept && kept.chain === network.chain) keepIssued(kept.requests.map(withCourier), kept.owner);
      } catch {}
      await w.set_contacts_courier(undefined, chosen ?? undefined);
    } catch (e) {
      network.courier = previous;
      throw e;
    }
    localStorage.setItem(COURIER_KEY, JSON.stringify({ courier: chosen }));
    if (chosen) localStorage.setItem(COURIERS_KEY, JSON.stringify(couriersChosen()));
  }));
}

// A payment request for `amount` (none: any amount), with an optional note the payer sees, on
// a fresh address of its own: a payment to that address answers it. The
// request issued ahead takes them at once when there is one. Issued by the
// wallet `view` names, whose Request screen asked.
async function createRequest(view, amount, memo) {
  // None issued ahead is taken for a view that is no longer the wallet's.
  await bound(view, () => {});
  const ahead = await takeIssuedRequest();
  if (ahead) return bound(view, (w) => w.with_terms(ahead, amount ? BigInt(amount) : undefined, memo || undefined));
  return bound(view, (w) => w.new_request(amount ? BigInt(amount) : undefined, memo || undefined));
}

// Which of `addresses` (gift accounts) the wallet `view` names has paid,
// and which of those payments it still holds unsent: read from its whole
// history, sent payments only, not from the transfers Activity lists.
// `{ paid, unsent }`, each a list of addresses; `unsent` those with a
// payment whose confirmation is still "pending" (the publisher does not
// hold it yet), whose coin cannot reach the courier until it is sent.
function giftsFunded(view, addresses) {
  const wanted = new Set(addresses);
  return bound(view, (w) => {
    const sent = w.history().filter((t) => t.direction === "sent" && wanted.has(t.counterparty));
    return {
      paid: [...new Set(sent.map((t) => t.counterparty))],
      unsent: [...new Set(sent.filter((t) => t.confirmation === "pending").map((t) => t.counterparty))],
    };
  });
}

// How each of `requests`, this wallet's own (`createRequest`), stands, as
// the wallet `view` names reads its history (`request_status`): `{ [request]:
// { received, payments, pending, status } }`, the amounts decimal strings,
// `status` "open", "partly_paid" or "paid" by confirmed payments alone;
// null for one it cannot read.
function requestStatus(view, requests) {
  return bound(view, async (w) => Object.fromEntries(await Promise.all(requests.map(async (request) => {
    try {
      return [request, await w.request_status(request)];
    } catch {
      return [request, null];
    }
  }))));
}

// Contacts, introductions and the requests sent between this wallet and its
// contacts (docs/wallet.md, Contacts and authenticated messages). The wallet
// keeps them in its keyfile and backup; reads are cheap, the mutations post
// to the courier.
//
// Every call takes the view of the listing it acts on (`list`, `getHistory`)
// and runs only in the wallet that view names: a contact id or mailbox read
// from one wallet's book never acts in another's, even one the lock itself
// brought in before the call's turn.
const contactBook = {
  publicCard: (view) => bound(view, (w) => w.public_card()),
  rotatePublicCard: (view) => bound(view, (w) => w.rotate_public_card()),
  add: (view, name, card) => bound(view, (w) => w.add_contact(name, card)),
  rename: (view, id, name) => bound(view, (w) => w.rename_contact(id, name)),
  // Cancels the open requests sent to them first, and fails, removing nothing, if one
  // cannot be sent; payments to the addresses they were given still arrive.
  remove: (view, id) => bound(view, (w) => w.remove_contact(id)),
  acceptIntroduction: (view, address, name) => bound(view, (w) => w.accept_introduction(address, name)),
  // Dismiss it, with every request it carried, only if it carries exactly
  // the requests `hashes` (those shown; none for a bare introduction), as
  // the wallet checks in the same turn: whether it was.
  dismissIntroduction: (view, address, hashes) => bound(view, (w) => w.dismiss_introduction(address, hashes)),
  // Dismiss it only if it carries exactly the requests `hashes`, each paid
  // and landed, as the wallet checks in the same turn: whether it was.
  dismissSettledIntroduction: (view, address, hashes) => bound(view, (w) => w.dismiss_settled_introduction(address, hashes)),
  sendRequest: (view, id, amount, memo) => bound(view, (w) => w.send_contact_request(id, amount ? BigInt(amount) : undefined, memo || undefined)),
  cancelRequest: (view, id, hash) => bound(view, (w) => w.cancel_contact_request(id, hash)),
  dismissRequest: (view, hash) => bound(view, (w) => w.dismiss_request(hash)),
  // Whom a payment to `request` goes to, whom it can tell who paid, and
  // whether it can carry this wallet's card, as the wallet decides, read in
  // one turn so that they agree: `{ payee, attribution, attachable, view }`,
  // the first two `{ contact, name }` or null. Send names `payee` on the
  // payment, `attribution` on its Tell switch, and offers Attach only where
  // `attachable` (an accepted contact gets no card, told or not); `view` is
  // the wallet that decided, which the payment is made in.
  recipient: (view, request) => bound(view, async (w) => ({
    payee: await w.payee(request), attribution: await w.attribution(request), attachable: await w.can_attach_card(request), view: viewOf(w),
  })),
  // Whether payments to non-contacts carry a card for the payee to add this wallet from.
  shareCard: (view) => bound(view, (w) => w.share_card()),
  setShareCard: (view, on) => bound(view, (w) => w.set_share_card(!!on)),
  newCard: (view, id) => bound(view, (w) => w.new_contact_card(id)),
  // Name `url` (or none) in this wallet's cards for contact `id` alone.
  setCourier: (view, id, url) => bound(view, (w) => w.set_contacts_courier(id, url ? url.replace(/\/+$/, "") : undefined)),
  // The contacts and the introductions waiting, with the view they were read under.
  list: () => serialized(() => {
    const w = requireWallet();
    return { contacts: w.contacts(), introductions: w.introductions(), view: viewOf(w) };
  }),
};

// Copy or Share pressed on `request`, or on a contact card made from it:
// `start` begins the copy or the share, called while the wallet's lock is
// held and only if the keyfile stored now, reconciled by that lock and in
// the copy shared between tabs, holds the address `request` pays, in a
// wallet taken as the user's. Asked of the stored wallet at the press, so
// it does not rest on this tab having heard of a change since the address
// was put on screen; and under the lock, so no tab restores another file
// between the check and the start. What `start` begins is not waited for:
// the clipboard or the share sheet must not hold up wallet calls. Where the
// address is not held, the app is told, as for any change of wallet, and
// its views check again; this throws, as it does where the stored wallet
// cannot be read (`WalletUnreconciled`), and nothing is started.
function handOutRequest(request, start) {
  let checked = false;
  return serialized(async () => {
    if ((await storedUnused()) || !(await savedAddresses()).has(GlassWallet.parse_request(network, request).address)) {
      throw Object.assign(new Error("The saved wallet no longer holds this request's receiving address"), {
        code: "RequestAddressMissing",
      });
    }
    checked = true;
    start();
  }).catch((e) => {
    // Whatever kept the check from passing, taking the lock and reading
    // the stored copies included: an address not held is not told apart
    // from one that could not be verified, for the views. What they show
    // is not verified, and they check again.
    if (!checked) emitWalletEvent({ type: "wallet_changed" });
    throw e;
  });
}

// Whether the keyfile stored now holds the address `request` pays, asked
// under the wallet's lock; throws when it does not. For a request saved
// earlier and about to be handed to someone who pays it (the faucet, back
// from a sign-in): an older file of the same wallet, restored since, has
// the same identity and may lack the address.
function requireRequestHeld(request) {
  return serialized(async () => {
    requireWallet();
    if (!(await savedAddresses()).has(GlassWallet.parse_request(network, request).address)) {
      throw Object.assign(new Error("The saved wallet no longer holds this request's receiving address"), {
        code: "RequestAddressMissing",
      });
    }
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

// Whether a call here has waited a while for the wallet's lock, which
// another tab holds (wallet-lock.js), and `listener(busy)` each time that
// changes; returns the unsubscribe. The app says the wallet is busy in
// another tab meanwhile.
const walletBusy = {
  now: () => walletLock.busy(),
  subscribe: (listener) => walletLock.subscribe(listener),
};

// Prepare a sealed share while the wallet is available, before the gesture,
// for payment `id` of the wallet `view` names (the history row's), with the
// view it was prepared under. `handOver`: the file is the payment's delivery
// (it has no courier), so sharing it marks the payment delivered. The wallet
// builds the coin proof from its keyfile (`prepare_handoff`, running the
// network's prover) and seals it to the payee; it refuses a payment not yet
// finalised, and one whose coin carries a note, which only a courier carries.
function prepareHandoff(view, id, { handOver = false } = {}) {
  return bound(view, async (w) => ({ id, view: viewOf(w), handOver, text: await w.prepare_handoff(BigInt(id)) }));
}

// Receive the coin a payer's sealed handoff carries, into the wallet `view`
// names, whose settings the file was picked from. A placeholder file an
// earlier build shared carries none (`{ placeholder: true }`): that coin
// arrives through the courier. A proof of a coin already received is refused
// by the wallet and changes nothing (`{ alreadyReceived: true }`): the usual
// case for a courier payment's proof, which the courier delivered first.
async function importProof(view, file) {
  await ensureReady();
  if (file.size > GlassWallet.max_handoff_file_bytes()) throw new Error("Coin proof file is too large");
  // Keep a leading BOM for the shared wire parser to reject.
  const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(await file.arrayBuffer());
  if (text.startsWith(PROOF_PLACEHOLDER_HEADER)) return { placeholder: true };
  return bound(view, (w) => w.receive(text)).catch((e) => {
    // The wallet's `BalanceError::AlreadyReceived` ("coin already received").
    if (/coin already received/.test(e?.message ?? "")) return { received: [], alreadyReceived: true };
    throw e;
  });
}


ensureReady().catch(() => {});

export {
  DEMO_STARTING_BALANCE,
  backupWords,
  requestStatus,
  giftsFunded,
  FAUCET,
  metadata,
  cleanupMetadata,
  backupError,
  carriedGifts,
  syncAppData,
  prepareHandoff,
  createLightningInvoice,
  createRequest,
  courier,
  checkCourier,
  setCourier,
  nameCourier,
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
  hasTakenWallet,
  settleUnusedHint,
  stillUnused,
  storedIsUnreadable,
  storedIsOtherNetwork,
  importProof,
  initialize,
  names,
  parseRequest,
  claimGift,
  deliverPending,
  contactBook,
  pay,
  shareHandoff,
  takeWallet,
  requireRequestHeld,
  handOutRequest,
  storedMnemonic,
  subscribeEvents,
  walletBusy,
  takeIssuedRequest,
  storedOwner,
  checkStored,
  unlockStored,
  withdrawals,
  lightning,
  withdrawRails,
};
