// The browser wallet: `globalThis.clientWallet` over the Glass Coins wasm
// package (client/pkg, built from the glass-wallet-wasm crate). The surface
// is the one the app already speaks — a Lightning-shaped API — mapped onto
// Glass Coins:
//
// - an "invoice" is a payment request (`tscsv1…`, see docs/protocol.md) on a
//   fresh address, naming this wallet's courier from network.json;
// - paying it sends a coin to that address; once the wallet's sync sees the
//   payment on the ledger, `exchange` delivers the coin proof to the courier
//   the request named, and the recipient's `exchange` pulls its addresses'
//   mailboxes from its courier and credits what verifies;
// - the keyfile (the whole wallet, mnemonic included) is kept by the wasm
//   wallet itself, in localStorage.
//
// Calls into the wasm wallet are serialised: it is single-threaded and a
// second call while one is in flight would fail.

import init, { GlassWallet } from "../pkg/glass_wallet.js";
import jsQR from "jsqr";

const NETWORK_URL = "/network.json";
const BACKGROUND_MS = 4000;
// Failed deliveries in a row before a payment shows it in the history.
const FAILED_DELIVERY_NOTICE = 3;
const DEMO_STARTING_BALANCE = 100;

let wallet = null;
let network = null;
let ready = null;
let queue = Promise.resolve();
let backgroundTimer = null;
let backgroundRun = 0;
const eventSubscribers = new Set();
// Payment id → deliveries to its request's courier that failed in a row.
const deliveryFailures = new Map();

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

async function ensureReady() {
  if (!ready) {
    ready = (async () => {
      await init(new URL("/pkg/glass_wallet_bg.wasm", location.origin));
      const res = await fetch(NETWORK_URL, { cache: "no-store" });
      if (!res.ok) throw new Error("network.json is missing");
      network = await res.json();
    })().catch((err) => {
      ready = null;
      throw err;
    });
  }
  await ready;
}

// Run `fn` after every earlier wallet call has finished.
function serialized(fn) {
  const run = queue.then(fn, fn);
  queue = run.catch(() => {});
  return run;
}

function requireWallet() {
  if (!wallet) {
    throw new Error("Wallet is locked");
  }
  return wallet;
}

// The backup words of the stored wallet, read from its keyfile.
async function storedMnemonic() {
  await ensureReady();
  return GlassWallet.stored_mnemonic() || "";
}

function attach(instance) {
  wallet = instance;
  wallet.set_clock(() => Math.floor(Date.now() / 1000));
  // Listeners fire inside a wallet call; defer so subscribers can call back
  // into the wallet.
  wallet.subscribe((event) => setTimeout(() => forwardEvent(event), 0));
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
    // No courier to deliver to: hand the proof to the user as a file.
    if (!event.transfer?.courier && event.proof) downloadProof(event.transfer.id, event.proof);
  } else if (event.type === "payment_delivered") {
    emitWalletEvent({ type: "payment_delivered", transfer_id: String(event.transfer?.id ?? "") });
  }
}

function startBackground() {
  stopBackground();
  const run = backgroundRun;
  // One cycle at a time, the next scheduled only once this one has finished:
  // a slow courier then delays the cycle instead of piling calls up in the
  // queue ahead of the user's own.
  const tick = async () => {
    await sync().catch(() => {});
    await exchange().catch(() => {});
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

// Update the ledger state and confirm pending payments; the wallet emits events
// for whatever changed.
function sync() {
  return serialized(() => requireWallet().sync());
}

// Deliver confirmed payments' proofs to their requests' couriers and credit
// what this wallet's courier holds for its addresses.
async function exchange() {
  const report = await serialized(() => requireWallet().exchange());
  for (const id of report.delivered) deliveryFailures.delete(String(id));
  for (const id of report.failed) {
    const failures = (deliveryFailures.get(String(id)) || 0) + 1;
    deliveryFailures.set(String(id), failures);
    if (failures === FAILED_DELIVERY_NOTICE) emitWalletEvent({ type: "delivery_failed", transfer_id: String(id) });
  }
  return report;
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

async function openStored() {
  await ensureReady();
  return serialized(async () => {
    attach(await GlassWallet.open(network));
  });
}

async function createFresh() {
  await ensureReady();
  return serialized(async () => {
    const created = await GlassWallet.create(network);
    attach(created.wallet);
    // Demo bootstrap: there is no bridge yet, so a new wallet starts funded.
    if (DEMO_STARTING_BALANCE > 0) await wallet.mint(BigInt(DEMO_STARTING_BALANCE));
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
  throw new Error("Restoring from words alone is not supported yet: the balance lives in the wallet's keyfile");
}

async function createWallet() {
  await ensureReady();
  GlassWallet.clear_keyfile();
  const created = await createFresh();
  return { mnemonic: created.mnemonic };
}

async function unlockStored() {
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
  try {
    await openStored();
  } catch (err) {
    if (/keyfile is not a valid wallet/.test(String(err?.message || err))) {
      throw new Error("This wallet was saved by an older version of the app and can't be opened. Create a new wallet.");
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
  const history = await serialized(() => requireWallet().history());
  const transfers = history.map((t) => {
    const incoming = t.direction === "received";
    return {
      id: String(t.id),
      direction: incoming ? "INCOMING" : "OUTGOING",
      amount: Number(t.amount),
      status: t.status === "confirmed" || t.status === "delivered" ? "COMPLETED" : "PENDING",
      type: "TRANSFER",
      created: t.timestamp ? new Date(Number(t.timestamp) * 1000).toISOString() : null,
      memo:
        (deliveryFailures.get(String(t.id)) || 0) >= FAILED_DELIVERY_NOTICE
          ? "Couldn't reach the recipient's courier; retrying"
          : null,
      recipient: null,
    };
  });
  return { transfers: transfers.slice(0, limit) };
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

// `{ address, courier, amount, memo }` of a request, or a bare address;
// throws for anything else.
function parseRequest(request) {
  return serialized(() => requireWallet().parse_request(String(request || "").trim()));
}

async function payLightningInvoice({ invoice, amount_sats } = {}) {
  if (!invoice) {
    throw new Error("invoice is required");
  }
  const amount = Number(amount_sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) {
    throw new Error("amount_sats is required");
  }
  // Sent and published; the sync delivers the proof once it is on the ledger.
  const payment = await serialized(() => requireWallet().send(String(invoice).trim(), BigInt(amount)));
  return {
    id: String(payment.id),
    transfer_id: String(payment.id),
    status: "PENDING",
  };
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

function coinProof(paymentId) {
  return serialized(() => requireWallet().coin_proof(BigInt(paymentId)));
}

function receive(handoff) {
  return serialized(() => requireWallet().receive(String(handoff || "").trim()));
}

function mint(amount) {
  return serialized(() => requireWallet().mint(BigInt(amount)));
}

// app.js scans QR codes with the global jsQR.
globalThis.jsQR = jsQR;

globalThis.clientWallet = {
  coinProof,
  createLightningInvoice,
  createWallet,
  exportKeyfile,
  getBalance,
  getHistory,
  getSparkAddress,
  initialize,
  mint,
  parseRequest,
  payLightningInvoice,
  receive,
  setTransferMeta,
  storedMnemonic,
  subscribeEvents,
  sync,
  unlockStored,
};
