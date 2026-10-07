// The browser wallet: `globalThis.clientWallet` over the Glass Coins wasm
// package (client/pkg, built from the glass-wallet-wasm crate). The surface
// is the one the app already speaks — a Lightning-shaped API — mapped onto
// Glass Coins:
//
// - an "invoice" is a receiving address, encoded `lnbcglass1<64 hex>` so the
//   app routes it through its invoice flow;
// - paying it sends a coin to that address; once the wallet's sync sees
//   the payment on the ledger it drops the coin proof in the server's
//   mailbox for the recipient, whose wallet polls the mailbox for its own
//   addresses and credits what arrives;
// - the keyfile (the whole wallet, mnemonic included) is kept by the wasm
//   wallet itself, in localStorage.
//
// Calls into the wasm wallet are serialised: it is single-threaded and a
// second call while one is in flight would fail.

import init, { GlassWallet } from "../pkg/glass_wallet.js";

const NETWORK_URL = "/network.json";
const INVOICE_PREFIX = "lnbcglass1";
const MAILBOX_POLL_MS = 3000;
const SYNC_MS = 4000;
const DEMO_STARTING_BALANCE = 100;

let wallet = null;
let network = null;
let ready = null;
let queue = Promise.resolve();
let mailboxTimer = null;
let syncTimer = null;
let polling = false;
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

function encodeInvoice(address) {
  return `${INVOICE_PREFIX}${address}`;
}

function decodeInvoice(invoice) {
  const text = String(invoice || "").trim().toLowerCase();
  if (text.startsWith(INVOICE_PREFIX)) {
    const address = text.slice(INVOICE_PREFIX.length);
    if (/^[0-9a-f]{64}$/.test(address)) return address;
  }
  if (/^[0-9a-f]{64}$/.test(text)) return text;
  throw new Error("Not a Glass Coins address or request");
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
    // The proof exists from this moment; it is the recipient's handoff.
    deliverCoin(event.transfer.counterparty, event.proof).catch((err) =>
      console.warn("payment confirmed, but the coin could not be delivered", err),
    );
  }
}

function startBackground() {
  stopBackground();
  syncTimer = setInterval(() => sync().catch(() => {}), SYNC_MS);
  mailboxTimer = setInterval(() => pollMailbox().catch(() => {}), MAILBOX_POLL_MS);
  sync().catch(() => {});
  pollMailbox().catch(() => {});
  emitWalletEvent({ type: "stream_connected" });
}

function stopBackground() {
  if (syncTimer) clearInterval(syncTimer);
  if (mailboxTimer) clearInterval(mailboxTimer);
  syncTimer = null;
  mailboxTimer = null;
}

// Advance the anchor and confirm pending payments; the wallet emits events
// for whatever changed.
function sync() {
  return serialized(() => requireWallet().sync());
}

// Coins fetched from the mailbox but not yet credited: the mailbox hands
// each out once, and a proof can still be a poll or two ahead of this
// wallet's view of the ledger, so they are kept here and retried.
const PENDING_COINS_KEY = "glass_pending_coins";

function pendingCoins() {
  try {
    return JSON.parse(localStorage.getItem(PENDING_COINS_KEY) || "[]");
  } catch {
    return [];
  }
}

function savePendingCoins(coins) {
  localStorage.setItem(PENDING_COINS_KEY, JSON.stringify(coins));
}

// Fetch what the mailbox holds for our addresses and credit every coin
// whose sender has landed.
async function pollMailbox() {
  if (!wallet || polling) return;
  polling = true;
  try {
    const addresses = await serialized(() => requireWallet().addresses());
    let coins = pendingCoins();
    if (addresses.length) {
      const res = await fetch(`/api/coins?addresses=${encodeURIComponent(addresses.join(","))}`, { cache: "no-store" });
      if (res.ok) {
        const data = await res.json();
        for (const entry of data.coins || []) {
          if (!coins.includes(entry.coin)) coins.push(entry.coin);
        }
        savePendingCoins(coins);
      }
    }
    for (const coin of [...coins]) {
      try {
        await serialized(() => requireWallet().receive(coin));
        coins = coins.filter((c) => c !== coin);
      } catch (err) {
        const message = String(err?.message || err);
        // Already ours, or not for us: drop it; anything else is retried.
        if (/already received|different account|neither a coin code|not enough to credit/i.test(message)) {
          coins = coins.filter((c) => c !== coin);
        } else {
          console.debug("coin not receivable yet", message);
        }
      }
      savePendingCoins(coins);
    }
  } finally {
    polling = false;
  }
}

async function deliverCoin(address, coin) {
  const res = await fetch("/api/coins", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ address, coin }),
  });
  if (!res.ok) throw new Error("Payment sent, but the coin could not be delivered to the recipient");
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
  localStorage.removeItem(PENDING_COINS_KEY);
  const created = await createFresh();
  return { mnemonic: created.mnemonic };
}

async function unlockStored() {
  await ensureReady();
  if (!GlassWallet.exists()) return { unlocked: false };
  await openStored();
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
      status: t.status === "confirmed" ? "COMPLETED" : "PENDING",
      type: "TRANSFER",
      created: t.timestamp ? new Date(Number(t.timestamp) * 1000).toISOString() : null,
      memo: null,
      recipient: null,
      onchain_withdrawal: false,
      onchain_txid: null,
      onchain_status: null,
    };
  });
  return { transfers: transfers.slice(0, limit) };
}

// A payment request: a fresh diversified address, as an "invoice".
async function createLightningInvoice({ amount_sats = 0 } = {}) {
  const address = await serialized(() => requireWallet().new_address());
  return {
    id: address,
    encoded_invoice: encodeInvoice(address),
    amount_sats,
  };
}

async function payLightningInvoice({ invoice, amount_sats } = {}) {
  if (!invoice) {
    throw new Error("invoice is required");
  }
  const address = decodeInvoice(invoice);
  const amount = Number(amount_sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) {
    throw new Error("amount_sats is required");
  }
  // Sent and published; the sync delivers the proof once it is on the ledger.
  const payment = await serialized(() => requireWallet().send(address, BigInt(amount)));
  return {
    id: String(payment.id),
    transfer_id: String(payment.id),
    status: "PENDING",
  };
}

function validateBitcoinAddress(address) {
  const text = String(address || "").trim();
  if (!text) {
    throw new Error("Address is required");
  }
  decodeInvoice(text);
  return true;
}

async function withdrawOnchain() {
  throw new Error("Bitcoin withdrawals are not available yet");
}

async function estimateOnchainFee() {
  throw new Error("Bitcoin withdrawals are not available yet");
}

async function getStaticDepositAddress() {
  return serialized(() => requireWallet().address());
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

globalThis.clientWallet = {
  coinProof,
  createLightningInvoice,
  createWallet,
  estimateOnchainFee,
  exportKeyfile,
  getBalance,
  getHistory,
  getSparkAddress,
  getStaticDepositAddress,
  initialize,
  mint,
  payLightningInvoice,
  receive,
  setTransferMeta,
  storedMnemonic,
  subscribeEvents,
  sync,
  unlockStored,
  validateBitcoinAddress,
  withdrawOnchain,
};
