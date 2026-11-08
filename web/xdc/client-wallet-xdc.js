// The wallet seam of the mini-app (webxdc) build: the same exports as
// client/src/client-wallet.js, over a bot instead of the wasm. The webxdc
// sandbox has no network and no wasm, so the wallet lives in the owner's
// Delta Chat bot and this app is its remote control. Calls go out as webxdc
// status updates and the bot answers in kind (docs/chat-wallet.md):
//
// - app → bot:  { req: n, call: "<name>", args: [...] }
// - bot → app:  { res: n, ok: ... } or { res: n, err: "<message>" }
// - bot → app:  { push: { balance, history, pool } }   a snapshot, unsolicited
// - bot → app:  { event: { type, ... } }               a wallet event
//
// Status updates persist and replay when the app opens, so an answer to a
// request this session never made is dropped, and the latest `push` is the
// snapshot. The calls the UI makes synchronously are answered from local
// mirrors of that snapshot: the bot always holds a wallet, so there is no
// login; it keeps a pool of any-amount requests issued ahead, which
// `takeIssuedRequest` hands out; there are no couriers (bots deliver proofs
// to each other over chat).

import { CHAT_STARTING_BALANCE as DEMO_STARTING_BALANCE } from "../client/src/demo.js";
import { parseRequest as readRequest, withTerms } from "./bech32m.mjs";

// The network's human-readable part, for reading requests here.
const HRP = { main: "scsv", test: "tscsv", local: "rscsv" }[JSON.parse(document.getElementById("network").textContent).chain] ?? "rscsv";

// Request ids: a random prefix per session, so a reply to another session's
// request (replayed, or still in flight when the app was reopened) never
// matches one of ours.
const PREFIX = Math.random().toString(36).slice(2, 8);
let counter = 0;
const pending = new Map();

// The latest snapshot the bot pushed.
let snapshot = null;
// Requests issued ahead, handed out once each; the bot tops the pool up.
let pool = [];
const AHEAD_MIN = 2;
let topUpAsked = false;

const eventSubscribers = new Set();
function emitWalletEvent(event) {
  for (const subscriber of eventSubscribers) {
    try {
      subscriber(event);
    } catch {}
  }
}

// Resolves once the first push has arrived: the UI's `opened`.
let firstPush;
const ready = new Promise((resolve) => (firstPush = resolve));

function xdc() {
  const api = globalThis.webxdc;
  if (!api) throw new Error("Not running inside a chat: window.webxdc is missing");
  return api;
}

function call(name, ...args) {
  return new Promise((resolve, reject) => {
    const id = `${PREFIX}-${++counter}`;
    pending.set(id, { resolve, reject });
    try {
      xdc().sendUpdate({ payload: { req: id, call: name, args } }, "");
    } catch (e) {
      pending.delete(id);
      reject(e);
    }
  });
}

function onUpdate({ payload }) {
  if (!payload || typeof payload !== "object") return;
  if ("res" in payload) {
    const waiting = pending.get(payload.res);
    if (!waiting) return;
    pending.delete(payload.res);
    if ("err" in payload) waiting.reject(new Error(String(payload.err)));
    else waiting.resolve(payload.ok);
  } else if (payload.push) {
    const first = snapshot === null;
    snapshot = payload.push;
    if (Array.isArray(snapshot.pool)) {
      // The pool as the bot has it: requests handed out already are left out.
      pool = snapshot.pool.filter((r) => !handedOut.has(r));
      topUpAsked = false;
    }
    if (first) firstPush();
    emitWalletEvent({
      type: "balance_update",
      available: Number(snapshot.balance ?? 0),
      owned: Number(snapshot.balance ?? 0),
      incoming: 0,
    });
  } else if (payload.event && typeof payload.event.type === "string") {
    emitWalletEvent(payload.event);
  }
}

// Requests taken from the pool this session, so a replayed or later push
// listing them does not hand them out again.
const handedOut = new Set();

try {
  // The second argument: replay every update kept, so the latest push is
  // seen whenever the app opens.
  xdc().setUpdateListener(onUpdate, 0);
} catch {}

// Sync calls (the UI's seam map)

// The bot always holds a wallet: the UI goes straight to the wallet screen.
function hasStoredWallet() {
  return true;
}

function storedIsUnreadable() {
  return false;
}

// No couriers in chat mode.
function courier() {
  return { current: null, standard: null, known: [] };
}

function withCourier(request) {
  return request;
}

// A request issued ahead, from the pushed pool, handed out once; the bot is
// asked for more when the pool runs low. `null` before the first push.
function takeIssuedRequest() {
  const [request = null, ...rest] = pool;
  pool = rest;
  if (request) handedOut.add(request);
  if (pool.length < AHEAD_MIN && !topUpAsked) {
    topUpAsked = true;
    // With the requests taken here, so the bot can drop them from its pool.
    call("topUp", [...handedOut]).catch(() => {});
  }
  return request;
}

function subscribeEvents(listener) {
  if (typeof listener !== "function") return () => {};
  eventSubscribers.add(listener);
  return () => {
    eventSubscribers.delete(listener);
  };
}

// Async calls served from the mirror

async function unlockStored() {
  await ready;
  return { unlocked: true };
}

// The UI never needs a wallet made: the bot's is there. Resolves like
// `unlockStored`, so a tap that reaches it still opens the wallet.
async function createWallet() {
  await ready;
  return { mnemonic: "" };
}

async function initialize() {
  await ready;
  return { mnemonic: "" };
}

async function ensureReady() {
  await ready;
}

async function getBalance() {
  await ready;
  const available = Number(snapshot.balance ?? 0);
  return { available, owned: available, incoming: 0 };
}

// History rows come from the bot in the shape the UI consumes:
// `{ id, direction, amount, status, courier, counterparty, nullifier, type,
// created, memo, recipient }`.
async function getHistory(limit = 20) {
  await ready;
  const transfers = Array.isArray(snapshot.history) ? snapshot.history : [];
  return { transfers: transfers.slice(0, limit) };
}

// The chat: the bots this one is paired with, `[{ id, name }]`, and the
// requests they sent this owner, `[{ id, from, amount, memo, request }]`,
// newest last; both from the snapshot, so a push refreshes them.
function contacts() {
  return Array.isArray(snapshot?.contacts) ? snapshot.contacts : [];
}

function inbox() {
  return Array.isArray(snapshot?.inbox) ? snapshot.inbox : [];
}

// This wallet's own Delta Chat invite link, `""` until pushed: sent to a
// human chat as "Add contact", whose reader forwards it to their wallet.
function invite() {
  return typeof snapshot?.invite === "string" ? snapshot.invite : "";
}

// Ask a contact's bot for a payment: the bot issues the request and sends
// it over; resolves with the request string.
function requestFrom(contactId, amount, memo) {
  return call("requestFrom", String(contactId), amount ? Number(amount) : null, memo || null);
}

// Pay a contact without a request in hand: the bot asks the contact's
// wallet for one and pays it, answering as `payLightningInvoice` does, after
// a few seconds; its error (the contact's wallet did not answer, say) is the
// rejection's message.
async function payTo(contactId, amount, memo) {
  const sum = Number(amount || 0);
  if (!Number.isSafeInteger(sum) || sum <= 0) throw new Error("amount_sats is required");
  const id = String(await call("payTo", String(contactId), sum, memo || null));
  return { id, transfer_id: id, status: "PENDING" };
}

// The card the owner shares into a chat: this wallet's invite, with a line
// saying to forward it to a wallet.
async function contactCard() {
  const link = invite();
  if (!link) throw new Error("The bot has not said its invite yet");
  return `Add my wallet as a contact: forward this message to your wallet.\n${link}`;
}

// The same card at once, when the invite is known.
function cachedContactCard() {
  const link = invite();
  return link ? `Add my wallet as a contact: forward this message to your wallet.\n${link}` : null;
}

// Backup is the bot's business (its keyfile on the owner's machine).
async function saveBackup() {
  throw new Error(NOT_HERE);
}

async function restoreBackup() {
  throw new Error(NOT_HERE);
}

// Turn an inbox entry down: the bot drops it and the next push lacks it.
function declineRequest(id) {
  return call("declineRequest", String(id)).then(() => null);
}

// Forwarded to the bot

// A request for `amount` (none: any) with `memo`: one the bot issued ahead,
// given those terms here (the same address and reply record, so the bot
// credits a payment to it as any other), at once rather than after a round
// trip through the relay; the bot is asked only when the pool is empty.
function createRequest(amount, memo) {
  const sum = amount ? Number(amount) : null;
  const note = memo || null;
  const ahead = takeIssuedRequest();
  if (ahead) {
    try {
      return Promise.resolve(withTerms(ahead, sum, note));
    } catch {}
  }
  return call("createRequest", sum, note);
}

async function createLightningInvoice({ amount_sats = 0 } = {}) {
  const request = await createRequest(amount_sats, null);
  return { id: request, encoded_invoice: request, amount_sats };
}

// `{ address, courier, amount, memo, reply }` of a request, or a bare
// address, read here at once; what this reader refuses goes to the bot,
// whose answer (or error) is the one that counts.
function parseRequest(request) {
  const text = String(request || "").trim();
  try {
    return Promise.resolve(readRequest(text, HRP));
  } catch {
    return call("parseRequest", text);
  }
}

async function payLightningInvoice({ invoice, amount_sats } = {}) {
  if (!invoice) throw new Error("invoice is required");
  const amount = Number(amount_sats || 0);
  if (!Number.isSafeInteger(amount) || amount <= 0) throw new Error("amount_sats is required");
  const id = String(await call("payLightningInvoice", { invoice: String(invoice).trim(), amount_sats: amount }));
  return { id, transfer_id: id, status: "PENDING" };
}

// `[{ to, amount }]` paid on one sigil; the payments' ids, in order.
async function payMany(recipients) {
  const ids = await call(
    "payMany",
    recipients.map(({ to, amount }) => ({ to: String(to).trim(), amount: Number(amount) })),
  );
  return (ids ?? []).map(String);
}

async function transferCount() {
  return Number(await call("transferCount"));
}

function coinProof(paymentId) {
  return call("coinProof", String(paymentId));
}

function receive(handoff) {
  return call("receive", String(handoff || "").trim());
}

// The proof file is read here; the bot gets its text.
async function importProof(file) {
  const text = await file.text();
  return call("importProof", text);
}

function mint(amount) {
  return call("mint", Number(amount));
}

async function getSparkAddress() {
  return call("address");
}

// No-ops and clear refusals

// The bot announces its own payments.
async function announce() {}

function setTransferMeta() {}

// Backup is the bot's business.
async function storedMnemonic() {
  return "";
}

const NOT_HERE = "The wallet lives in the chat bot: back it up there, not from this app";

async function exportKeyfile() {
  throw new Error(NOT_HERE);
}

async function saveKeyfile() {
  throw new Error(NOT_HERE);
}

async function restoreKeyfile() {
  throw new Error(NOT_HERE);
}

async function checkCourier() {
  throw new Error("Couriers are not used in the chat wallet");
}

function setCourier() {}

// Never reached: every history row names a courier (the payee's reply link),
// so the UI shares placeholders only, and the bot delivers the proofs.
async function shareProof() {
  throw new Error("The chat bot delivers coin proofs itself");
}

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
  invite,
  requestFrom,
  restoreBackup,
  saveBackup,
  checkCourier,
  setCourier,
  withCourier,
  payMany,
  payTo,
  transferCount,
  createWallet,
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
