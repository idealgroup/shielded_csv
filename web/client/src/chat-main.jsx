// The wallet app over the browser wallet in client-wallet.js, built from the
// interior.dev components in components/interior. One screen, no overlays:
// the balance on top, and a segmented control switching the pane below it
// between the activity, a request QR, and sending.
//
// Nothing on screen waits for the wasm: a stored wallet renders at once with
// the balance and history it last showed (kept in localStorage next to the
// keyfile), the Request screen shows a request the wallet issued ahead, the
// onboarding QR carries a secret made here, and a payment shows as its
// pending row in Activity while the screen moves on. The wasm loads underneath; calls
// that need it wait on `opened`.

import { Component, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal, flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useAnimate, useIsPresent, useReducedMotion } from "motion/react";
import * as wallet from "./client-wallet.js";

// The Telegram build (docs/telegram-wallet.md); undefined in the others.
const TG = typeof TELEGRAM !== "undefined" && TELEGRAM;
import * as rendezvous from "./rendezvous.js";
import { QR_QUIET, SHIELD_FILL, drawQr, drawn, qrShield } from "./qr-draw.js";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { FloatingLabelInput } from "./components/interior/floating-label";
import { CollapsibleBanner } from "./components/interior/collapsible-banner";
import { Modal } from "./components/interior/modal";
import { Popover } from "./components/interior/popover";
import { PressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { SlideToConfirm } from "./components/interior/slide-to-confirm";
import { HoldToConfirm } from "./components/interior/hold-to-confirm";
import { ValueFlash } from "./components/interior/value-flash";
import { MnemonicInput, WORD_COUNT } from "./mnemonic-input.jsx";
import { unsigned, withTerms } from "../../xdc/bech32m.mjs";
import { Login } from "./login.jsx";
import { Collapse, FADE, IN, OUT, Pane, SPRING, Slide, Swap } from "./motion.jsx";
import { ActivityLayout, BackupWordsButton, Balance, KEY_ICON, NoTransactions, SIGN, TABS, TEXT_ACTION, WalletCorners, WalletFrame, formatBtc, formatDigits, pickFile, useFit } from "./shell.jsx";

const CACHE_KEY = "glass_app_cache";
const SEEN_INCOMING_TRANSFERS_KEY = "seen_incoming_transfers";
// Requests made with an amount, newest first:
// `[{ request, address, amount, memo, created, paid }]`.
const REQUESTS_KEY = "glass_requests";
// The mini-app types an amount into the figure from a keyboard, which a
// phone has none of: on a touch screen it shows the number pad, and
// Request's amount is edited by a tap, as in the browser wallet.
const TYPED = XDC && !(typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches);
// The request Request shows, kept across tabs and reloads (its `request`).
const SHOWN_REQUEST_KEY = "glass_shown_request";
// Names for addresses: `{ [address hex]: { name?, request? } }`.
const CONTACTS_KEY = "glass_contacts";
// Payments to send again later: `[{ id, address, amount, created }]`.
const QUEUED_KEY = "glass_queued";
const LIGHTNING_MAX_FEE_SATS = 100;
const WALLET_EVENT_REFRESH_DELAY_MS = 300;
const WALLET_FALLBACK_POLL_MS = 60000;
const PRICE_POLL_MS = 60000;
const MAX_SATS_DIGITS = 10;
const MAX_USD_CENTS_DIGITS = 9;
const QR_SIZE = 220;

// Storage

function readJson(key, fallback) {
  try {
    return JSON.parse(localStorage.getItem(key)) ?? fallback;
  } catch {
    return fallback;
  }
}

function writeJson(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {}
}

// What the wallet screen last showed: `{ balance, transfers, price }`.
function writeCache(patch) {
  writeJson(CACHE_KEY, { ...readJson(CACHE_KEY, {}), ...patch });
}

// Formatting

function formatUsd(sats, price) {
  if (!price || sats === null) return "";
  return "$" + ((sats / 1e8) * price).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
}

function formatCurrencyCentsInput(value) {
  const cents = parseInt(value) || 0;
  return new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", minimumFractionDigits: 2, maximumFractionDigits: 2 }).format(cents / 100);
}

function formatUsdCentsEntryFromSats(sats, price) {
  if (!sats || !price) return "";
  const cents = Math.round((sats / 1e8) * price * 100);
  return cents ? String(cents) : "";
}

function timeAgo(dateStr) {
  const seconds = Math.floor((Date.now() - new Date(dateStr).getTime()) / 1000);
  if (seconds < 60) return "just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} hr ago`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days} days ago`;
  return `${Math.floor(days / 30)} months ago`;
}

function uiError(error, fallback = "Something went wrong") {
  const raw = typeof error === "string" ? error : error?.message;
  const text = String(raw || fallback || "Something went wrong");
  if (/amountSats|amountMSats|maxFeeSats|feeSats|satoshis?|\bsats\b/i.test(text)) {
    return fallback;
  }
  return text;
}

function shortRequest(value) {
  return value.length > 24 ? `${value.slice(0, 12)}…${value.slice(-8)}` : value;
}

function isCrypticPaymentString(value) {
  const text = String(value || "").trim().toLowerCase();
  return text.length > 80 || text.startsWith("lnbc") || text.startsWith("lntb") || text.startsWith("lno1") || text.startsWith("spark");
}

// Contacts: names for the addresses this wallet pays and is paid on, kept in
// this browser only. Counterparties keep sharing one long-lived address, so
// an address stands for a person. A payee's request is remembered when it is
// paid, so a named payee can be paid again; naming one of this wallet's own
// addresses names whoever it was given to.
function useContacts() {
  const [contacts, setContacts] = useState(() => readJson(CONTACTS_KEY, {}));
  const update = useCallback(
    (address, patch) =>
      setContacts((all) => {
        const next = { ...all, [address]: { ...all[address], ...patch } };
        writeJson(CONTACTS_KEY, next);
        return next;
      }),
    [],
  );
  useStoredBy(CONTACTS_KEY, setContacts, {});
  return [contacts, update];
}

// Keep state kept in `localStorage` under `key` up to date with what the
// wallet's other tabs write there.
function useStoredBy(key, set, fallback) {
  useEffect(() => {
    const sync = (event) => event.key === key && set(readJson(key, fallback));
    addEventListener("storage", sync);
    return () => removeEventListener("storage", sync);
  }, []);
}

// Payment links

function normalizeScannedPayment(value) {
  const raw = String(value || "").trim();
  if (!raw) return "";
  if (/^(web\+)?scsv:/i.test(raw)) return raw.replace(/^(web\+)?scsv:/i, "").trim();
  if (raw.toLowerCase().startsWith("lightning:")) return raw.replace(/^lightning:/i, "").trim();
  if (!raw.toLowerCase().startsWith("bitcoin:")) return raw;
  const [address, query = ""] = raw.replace(/^bitcoin:/i, "").split("?");
  for (const [key, paramValue] of new URLSearchParams(query).entries()) {
    if (key.toLowerCase() === "lightning" && paramValue) return paramValue.trim();
  }
  return address.trim();
}

function protocolPayload() {
  if (payLinkRoom(location.href)) return location.href;
  const payload = new URLSearchParams(location.search).get("pay");
  if (!payload) return null;
  try {
    return decodeURIComponent(payload);
  } catch {
    return payload;
  }
}

function clearProtocolPayload() {
  const url = new URL(location.href);
  if (!url.searchParams.has("pay") && !url.searchParams.has("pay-link")) return;
  if (url.searchParams.has("pay-link")) url.hash = "";
  url.searchParams.delete("pay");
  url.searchParams.delete("pay-link");
  history.replaceState(null, "", `${url.pathname}${url.search}${url.hash}`);
}

function registerProtocolHandler() {
  if (!navigator.registerProtocolHandler || location.protocol !== "https:") return;
  try {
    navigator.registerProtocolHandler("web+scsv", `${location.origin}${location.pathname}?pay=%s`);
  } catch {}
}

// History

function historyDescription(tx) {
  if (tx.type === "ONCHAIN_DEPOSIT" && tx.status === "PENDING") return "Usually ready in 10-30 min";
  if (tx.memo && !isCrypticPaymentString(tx.memo)) return tx.memo;
  return "";
}

function historyLabel(tx, contacts) {
  if (tx.type === "ONCHAIN_DEPOSIT" && tx.status === "PENDING") return "Pending deposit";
  if (tx.status === "QUEUED") return "Queued";
  if (tx.status === "PRECONFIRMED") return tx.payer ? `Incoming from ${tx.payer}` : "Incoming";
  if (tx.status === "PENDING") return "Pending";
  const recipient =
    tx.payee ||
    tx.payer ||
    contacts?.[tx.counterparty]?.name ||
    (tx.recipient && !isCrypticPaymentString(tx.recipient) ? String(tx.recipient).trim() : "");
  if (recipient) return tx.direction === "INCOMING" ? `Received from ${recipient}` : `Paid ${recipient}`;
  return tx.direction === "INCOMING" ? "Received" : "Sent";
}

function receiveTransferId(tx) {
  return tx.id || [tx.type, tx.created, tx.amount, tx.txid].filter(Boolean).join(":");
}

function isReceiveCelebrationCandidate(tx) {
  return tx.direction === "INCOMING" && tx.status !== "PENDING" && tx.type !== "ONCHAIN_DEPOSIT" && Number(tx.amount) > 0;
}

// The first incoming transfer not seen before, if any; the first call only
// learns what is there.
function trackReceivedTransfers(transfers, seen) {
  const candidates = transfers.filter(isReceiveCelebrationCandidate);
  if (seen.current === null) {
    seen.current = new Set([...readJson(SEEN_INCOMING_TRANSFERS_KEY, []), ...candidates.map(receiveTransferId)]);
    writeJson(SEEN_INCOMING_TRANSFERS_KEY, [...seen.current].slice(-80));
    return null;
  }
  const fresh = candidates.find((tx) => !seen.current.has(receiveTransferId(tx)));
  for (const tx of candidates) seen.current.add(receiveTransferId(tx));
  writeJson(SEEN_INCOMING_TRANSFERS_KEY, [...seen.current].slice(-80));
  return fresh;
}

// Onboarding

function randomToken(bytes) {
  const raw = String.fromCharCode(...crypto.getRandomValues(new Uint8Array(bytes)));
  return btoa(raw).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

// An invite link, /?invite#<secret>: a friend's wallet sends its request
// back through the courier (rendezvous.js).
function getOnboardInvite() {
  const secret = decodeURIComponent(location.hash.slice(1));
  return new URLSearchParams(location.search).has("invite") && secret ? { secret } : null;
}

// Payment links, /?pay-link#<secret>: a wallet that cannot issue a request
// yet (a first visit whose wasm is still loading) shows one at once, and
// posts its request through the courier as soon as it has one. Whoever opens
// the link chooses the amount meanwhile; a payment confirmed before the
// request has arrived goes out when it does.

function payLinkRoom(value) {
  try {
    const url = new URL(String(value || "").trim());
    const secret = decodeURIComponent(url.hash.slice(1));
    return url.origin === location.origin && url.searchParams.has("pay-link") && secret ? { secret } : null;
  } catch {
    return null;
  }
}

function offerPaymentLink() {
  const secret = randomToken(18);
  (async () => {
    await opened;
    const invoice = wallet.takeIssuedRequest() ?? (await wallet.createLightningInvoice()).encoded_invoice;
    await rendezvous.post(secret, "payer", { type: "request", request: invoice });
  })().catch(() => {});
  return `${location.origin}/?pay-link#${encodeURIComponent(secret)}`;
}

// The request behind a payment link, once its payee has posted it.
const PAY_LINK_WAIT_MS = 10 * 60 * 1000;
function awaitPaymentLink({ secret }) {
  return new Promise((resolve, reject) => {
    const stop = new AbortController();
    const timer = setTimeout(() => {
      stop.abort();
      reject(new Error("The payee has not answered this payment link"));
    }, PAY_LINK_WAIT_MS);
    rendezvous.watch(
      secret,
      "payer",
      (msg) => {
        if (msg.type !== "request") return;
        clearTimeout(timer);
        stop.abort();
        resolve(msg.request);
      },
      stop.signal,
    );
  });
}

// Boot, before the first render: a stored wallet starts opening now.

registerProtocolHandler();
const invite = getOnboardInvite();
let pendingProtocolPayment = protocolPayload();
const earlyTap = globalThis.__earlyTap ?? null;
// Create tapped on the prerendered login: its wallet is on screen already.
const earlyCreate = earlyTap === "Create new wallet";
// An invite makes a new wallet here, unless there is one already: then the
// payment comes to that wallet rather than replacing it.
const freshInvite = invite && !wallet.hasStoredWallet();
const initialScreen = invite || earlyCreate || wallet.hasStoredWallet() ? "wallet" : "login";
// A new wallet's balance is known before it exists.
const cache = freshInvite || earlyCreate ? { balance: wallet.DEMO_STARTING_BALANCE, transfers: [] } : readJson(CACHE_KEY, {});
if (earlyCreate) {
  writeJson(CACHE_KEY, cache);
  writeJson(QUEUED_KEY, []);
  writeJson(REQUESTS_KEY, []);
}

// The opened wallet; every call into it waits on this.
let opened = null;
let invited = null;
if (freshInvite) opened = new Promise((resolve, reject) => (invited = { resolve, reject }));
else if (earlyCreate) opened = wallet.createWallet();
else if (wallet.hasStoredWallet()) opened = wallet.unlockStored();
// No wallet here yet: one is made in the background as soon as the wasm is
// in, so Create shows it at once, funded and with a request issued.
// Not in Telegram: there a wallet made is saved to the device and to
// Telegram's cloud at once, so one is made only when Create is tapped (a
// wallet just deleted must not come back as a new one nobody asked for).
let prepared = initialScreen === "login" && !TG ? wallet.createWallet() : null;
prepared?.catch(() => {});

// Icons (Material Symbols)

function Icon({ path, className = "size-5" }) {
  return (
    <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true" className={className}>
      <path d={path} />
    </svg>
  );
}

const QR_ICON = "M200-400v-80h80v80h-80Zm-80-80v-80h80v80h-80Zm360-280v-80h80v80h-80ZM180-660h120v-120H180v120Zm-60 60v-240h240v240H120Zm60 420h120v-120H180v120Zm-60 60v-240h240v240H120Zm540-540h120v-120H660v120Zm-60 60v-240h240v240H600ZM360-400v-80h-80v-80h160v160h-80Zm40-200v-160h80v80h80v80H400Zm-190-90v-60h60v60h-60Zm0 480v-60h60v60h-60Zm480-480v-60h60v60h-60Zm-50 570v-120H520v-80h120v-120h80v120h120v80H720v120h-80Z";
const SHARE_ICON = "M240-80q-33 0-56.5-23.5T160-160v-400q0-33 23.5-56.5T240-640h120v80H240v400h480v-400H600v-80h120q33 0 56.5 23.5T800-560v400q0 33-23.5 56.5T720-80H240Zm200-240v-447l-64 64-56-57 160-160 160 160-56 57-64-64v447h-80Z";
const SCAN_ICON = "M80-680v-200h200v80H160v120H80Zm0 600v-200h80v120h120v80H80Zm600 0v-80h120v-120h80v200H680Zm120-600v-120H680v-80h200v200h-80ZM700-260h60v60h-60v-60Zm0-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm120-120h60v60h-60v-60Zm-60 60h60v60h-60v-60Zm-60-60h60v60h-60v-60Zm240-320v240H520v-240h240ZM440-440v240H200v-240h240Zm0-320v240H200v-240h240Zm-60 500v-120H260v120h120Zm0-320v-120H260v120h120Zm320 0v-120H580v120h120Z";
const ARROW_ICON = "M647-440H160v-80h487L423-744l57-56 320 320-320 320-57-56 224-224Z";
const COPY_ICON = "M360-240q-33 0-56.5-23.5T280-320v-480q0-33 23.5-56.5T360-880h360q33 0 56.5 23.5T800-800v480q0 33-23.5 56.5T720-240H360Zm0-80h360v-480H360v480ZM200-80q-33 0-56.5-23.5T120-160v-560h80v560h440v80H200Zm160-240v-480 480Z";
const RESEND_ICON = "M480-160q-134 0-227-93t-93-227q0-134 93-227t227-93q69 0 132 28.5T720-690v-110h80v280H520v-80h168q-32-56-87.5-88T480-720q-100 0-170 70t-70 170q0 100 70 170t170 70q77 0 139-44t87-116h84q-28 106-114 173t-196 67Z";
const DELETE_ICON = "M280-120q-33 0-56.5-23.5T200-200v-520h-40v-80h200v-40h240v40h200v80h-40v520q0 33-23.5 56.5T680-120H280Zm400-600H280v520h400v-520ZM360-280h80v-360h-80v360Zm160 0h80v-360h-80v360ZM280-720v520-520Z";
const HOURGLASS_ICON = "M320-160h320v-120q0-66-47-113t-113-47q-66 0-113 47t-47 113v120Zm160-360q66 0 113-47t47-113v-120H320v120q0 66 47 113t113 47ZM160-80v-80h80v-120q0-61 28.5-114.5T348-480q-51-32-79.5-85.5T240-680v-120h-80v-80h640v80h-80v120q0 61-28.5 114.5T612-480q51 32 79.5 85.5T720-280v120h80v80H160Z";
const PASTE_ICON = "M200-120q-33 0-56.5-23.5T120-200v-560q0-33 23.5-56.5T200-840h167q11-35 43-57.5t70-22.5q40 0 71.5 22.5T594-840h166q33 0 56.5 23.5T840-760v560q0 33-23.5 56.5T760-120H200Zm0-80h560v-560h-80v120H280v-120h-80v560Zm280-560q17 0 28.5-11.5T520-800q0-17-11.5-28.5T480-840q-17 0-28.5 11.5T440-800q0 17 11.5 28.5T480-760Z";
const UPLOAD_ICON = "M440-320v-326L336-542l-56-58 200-200 200 200-56 58-104-104v326h-80ZM240-160q-33 0-56.5-23.5T160-240v-120h80v120h480v-120h80v120q0 33-23.5 56.5T720-160H240Z";
const CHECK_ICON = "M382-240 154-468l57-57 171 171 367-367 57 57-424 424Z";
const PERSON_ICON = "M480-480q-66 0-113-47t-47-113q0-66 47-113t113-47q66 0 113 47t47 113q0 66-47 113t-113 47ZM160-160v-112q0-34 17.5-62.5T224-378q62-31 126-46.5T480-440q66 0 130 15.5T736-378q29 15 46.5 43.5T800-272v112H160Zm80-80h480v-32q0-11-5.5-20T700-306q-54-27-109-40.5T480-360q-56 0-111 13.5T260-306q-9 5-14.5 14t-5.5 20v32Zm240-320q33 0 56.5-23.5T560-640q0-33-23.5-56.5T480-720q-33 0-56.5 23.5T400-640q0 33 23.5 56.5T480-560Zm0-80Zm0 400Z";
const ADD_ICON = "M440-440H200v-80h240v-240h80v240h240v80H520v240h-80v-240Z";
const MESSAGE_ICON = "M80-80v-720q0-33 23.5-56.5T160-880h640q33 0 56.5 23.5T880-800v480q0 33-23.5 56.5T800-240H240L80-80Zm126-240h594v-480H160v525l46-45Zm-46 0v-480 480Z";
const COURIER_ICON = "M240-160q-50 0-85-35t-35-85H40v-440q0-33 23.5-56.5T120-800h560v160h120l120 160v200h-80q0 50-35 85t-85 35q-50 0-85-35t-35-85H360q0 50-35 85t-85 35Zm0-80q17 0 28.5-11.5T280-280q0-17-11.5-28.5T240-320q-17 0-28.5 11.5T200-280q0 17 11.5 28.5T240-240ZM120-360h32q17-18 39-29t49-11q27 0 49 11t39 29h272v-360H120v360Zm600 120q17 0 28.5-11.5T760-280q0-17-11.5-28.5T720-320q-17 0-28.5 11.5T680-280q0 17 11.5 28.5T720-240Zm-40-200h170l-90-120h-80v120ZM360-540Z";
const LIST_ICON = "M280-600v-80h560v80H280Zm0 160v-80h560v80H280Zm0 160v-80h560v80H280ZM160-600q-17 0-28.5-11.5T120-640q0-17 11.5-28.5T160-680q17 0 28.5 11.5T200-640q0 17-11.5 28.5T160-600Zm0 160q-17 0-28.5-11.5T120-480q0-17 11.5-28.5T160-520q17 0 28.5 11.5T200-480q0 17-11.5 28.5T160-440Zm0 160q-17 0-28.5-11.5T120-320q0-17 11.5-28.5T160-360q17 0 28.5 11.5T200-320q0 17-11.5 28.5T160-280Z";
const CHEVRON_LEFT_ICON = "M560-240 320-480l240-240 56 56-184 184 184 184-56 56Z";
const CHEVRON_RIGHT_ICON = "M504-480 320-664l56-56 240 240-240 240-56-56 184-184Z";
// Material Symbols "edit".
const EDIT_ICON = "M200-200h57l391-391-57-57-391 391v57Zm-80 80v-170l528-527q12-11 26.5-17t30.5-6q16 0 31 6t26 18l55 56q12 11 17.5 26t5.5 30q0 16-5.5 30.5T817-647L290-120H120Zm640-584-56-56 56 56Zm-141 85-28-29 57 57-29-28Z";
const CLOSE_ICON = "m256-200-56-56 224-224-224-224 56-56 224 224 224-224 56 56-224 224 224 224-56 56-224-224-224 224Z";
const BACKSPACE_ICON = "m456-320 104-104 104 104 56-56-104-104 104-104-56-56-104 104-104-104-56 56 104 104-104 104 56 56Zm-96 160q-19 0-36-8.5T296-192L80-480l216-288q11-15 28-23.5t36-8.5h440q33 0 56.5 23.5T880-720v480q0 33-23.5 56.5T800-160H360ZM180-480l180 240h440v-480H360L180-480Zm400 0Z";

// Pieces

// Copy as a PressDepth, like every other button; it says when it copied.
// `copier`: a useCopyToClipboard shared with another way to copy the same.
function CopyPress({ value, label = "Copy", disabled, copier }) {
  const own = useCopyToClipboard();
  const { copy, status } = copier ?? own;
  return (
    <PressDepth onClick={() => copy(value)} disabled={disabled} aria-label={label} className="min-w-[96px]">
      <Swap id={status} className="gap-2">
        <Icon path={status === "copied" ? CHECK_ICON : COPY_ICON} className="size-[14px]" />
        {status === "copied" ? "Copied" : status === "error" ? "Failed" : label}
      </Swap>
    </PressDepth>
  );
}

// Small, inside the empty request field: one tap pastes the clipboard. Just
// the icon where the field is narrowed by the contacts button.
function PasteButton({ onPaste, compact }) {
  const paste = async () => {
    try {
      onPaste(await navigator.clipboard.readText());
    } catch {}
  };
  return (
    <PressDepth onClick={paste} depth={2} aria-label="Paste payment request" className="h-6! gap-1! px-2! text-[11px]!">
      <Icon path={PASTE_ICON} className="size-[12px]" />
      {!compact && "Paste"}
    </PressDepth>
  );
}

const QR_WAVE = 520;
const QR_POP = 160;
const easeOut = (p) => 1 - (1 - Math.min(1, Math.max(0, p))) ** 3;

// The QR's modules in the order they appear: from each corner towards the
// middle, a module's time growing with its distance to the nearest corner
// (eased, so the wave slows as it closes in).
function qrCells(n) {
  const q = QR_QUIET;
  const corners = [[q, q], [n - q, q], [q, n - q], [n - q, n - q]];
  const far = Math.hypot(n / 2 - q, n / 2 - q);
  const cells = [];
  for (let r = q; r < n - q; r++)
    for (let c = q; c < n - q; c++) {
      const d = Math.min(...corners.map(([x, y]) => Math.hypot(c + 0.5 - x, r + 0.5 - y)));
      cells.push([c, r, QR_WAVE * (1 - Math.sqrt(1 - Math.min(1, d / far)))]);
    }
  return cells.sort((a, b) => a[2] - b[2]);
}

// One frame of a QR being drawn in, `t` ms in: each module whose time has
// come grows from its centre, showing the finished QR through it, so the
// last frame is the QR itself. False once done.
function revealQr(ctx, qr, cells, t) {
  const u = qr.image.width / qr.count;
  const shown = new Path2D();
  for (const [c, r, at] of cells) {
    if (at > t) break;
    const side = (u + 1) * easeOut((t - at) / QR_POP);
    shown.rect((c + 0.5) * u - side / 2, (r + 0.5) * u - side / 2, side, side);
  }
  ctx.save();
  ctx.clip(shown);
  ctx.drawImage(qr.image, 0, 0);
  ctx.restore();
  if (t < QR_WAVE + QR_POP) return true;
  ctx.drawImage(qr.image, 0, 0);
  return false;
}

// The QRs drawn so far (a few), by size and text, `{ image, count }`: one
// drawn before shows at once. One let go of is left to the garbage
// collector, not closed: a card may still be drawing it in.
const drawnQrs = new Map();

function keepQr(key, qr) {
  drawnQrs.set(key, qr);
  if (drawnQrs.size > 3) drawnQrs.delete(drawnQrs.keys().next().value);
}

// QRs are drawn in a worker (qr-worker.js, on an OffscreenCanvas), so the
// page never waits for one; where there is no OffscreenCanvas, or the worker
// could not draw (Safari caps canvas memory), on the page after the frame.
let qrWorker;
const asked = new Map();
let asks = 0;
const drawing = new Map();

function drawOnPage(text, size) {
  const { canvas, count } = drawQr(text, size, document.createElement("canvas"));
  if (drawn(canvas)) return { image: canvas, count };
  canvas.width = canvas.height = 0;
  return null;
}

// The QR for `text`, `size` pixels a side: `{ image, count }`, or null when no
// canvas could be drawn.
function renderQr(text, size) {
  const key = `${size}:${text}`;
  if (drawnQrs.has(key)) return Promise.resolve(drawnQrs.get(key));
  if (drawing.has(key)) return drawing.get(key);
  if (qrWorker === undefined) {
    qrWorker = typeof OffscreenCanvas === "function" && typeof Worker === "function" ? new Worker(QR_WORKER_URL) : null;
    if (qrWorker) {
      qrWorker.onmessage = ({ data }) => asked.get(data.id)?.(data);
      // A worker that cannot start answers nothing: draw on the page instead.
      qrWorker.onerror = () => {
        qrWorker = null;
        for (const answer of [...asked.values()]) answer({ image: null });
      };
    }
  }
  const done = new Promise((resolve) => {
    if (!qrWorker) return void setTimeout(() => resolve(drawOnPage(text, size)), 0);
    const id = ++asks;
    asked.set(id, ({ image, count }) => {
      asked.delete(id);
      resolve(image ? { image, count } : drawOnPage(text, size));
    });
    qrWorker.postMessage({ id, text, size });
  }).then((qr) => {
    drawing.delete(key);
    if (qr) keepQr(key, qr);
    return qr;
  });
  drawing.set(key, done);
  return done;
}

let fittedQr = QR_SIZE;

// `size`: its side in CSS pixels. A QR drawn before shows at once. Any other
// shows the placeholder, white with the shield, in the same frame (never the
// QR it replaces), while it is drawn off the page's thread, and then comes in
// from each corner. One that only changes size keeps showing, scaled, until
// it is drawn at the new size. A canvas let go of is emptied at once: Safari
// counts it against its canvas memory until then.
function QrCanvas({ text, onClick, label, size: side = QR_SIZE }) {
  const ref = useRef(null);
  const reduced = useReducedMotion();
  // The text of the QR the card shows (drawn or coming in), or null.
  const showing = useRef(null);
  useEffect(() => {
    const canvas = ref.current;
    return () => void (canvas.width = canvas.height = 0);
  }, []);
  useLayoutEffect(() => {
    const canvas = ref.current;
    const size = side * Math.ceil(window.devicePixelRatio || 1);
    const resized = !!text && showing.current === text && canvas.width > 0;
    let kept = null;
    if (resized) {
      kept = document.createElement("canvas");
      kept.width = kept.height = canvas.width;
      kept.getContext("2d").drawImage(canvas, 0, 0);
    }
    canvas.width = canvas.height = size;
    const ctx = canvas.getContext("2d");
    const ready = text && drawnQrs.get(`${size}:${text}`);
    if (kept) {
      ctx.drawImage(kept, 0, 0, size, size);
      kept.width = kept.height = 0;
    }
    if (ready) {
      showing.current = text;
      return void ctx.drawImage(ready.image, 0, 0);
    }
    if (!resized) {
      showing.current = null;
      ctx.fillStyle = "#fff";
      ctx.fillRect(0, 0, size, size);
      ctx.fillStyle = SHIELD_FILL;
      ctx.fill(qrShield(size));
    }
    if (!text) return;
    let live = true;
    let frame;
    renderQr(text, size).then((qr) => {
      if (!live) return;
      showing.current = text;
      if (!qr) return void drawQr(text, size, canvas);
      if (reduced || resized) return void ctx.drawImage(qr.image, 0, 0);
      const cells = qrCells(qr.count);
      let start;
      const step = (now) => {
        start ??= now;
        if (live && revealQr(ctx, qr, cells, now - start)) frame = requestAnimationFrame(step);
      };
      frame = requestAnimationFrame(step);
    });
    return () => {
      live = false;
      cancelAnimationFrame(frame);
    };
  }, [text, side, reduced]);
  return (
    <PressDepth depth={3} tilt={4} onClick={onClick} aria-label={label} className="h-auto! bg-white! p-2! dark:border-white!">
      <canvas ref={ref} className="block rounded-[5px]" style={{ width: side, height: side }} />
    </PressDepth>
  );
}

function ShareButton({ data, onError, label = "Share" }) {
  if (!navigator.share) return null;
  const share = async () => {
    try {
      await navigator.share(data);
    } catch (e) {
      if (e.name !== "AbortError") onError(uiError(e, "Could not share"));
    }
  };
  return (
    <PressDepth onClick={share} className="min-w-[96px]">
      <Swap id={label} className="gap-2">
        <Icon path={SHARE_ICON} className="size-[14px]" />
        {label}
      </Swap>
    </PressDepth>
  );
}

// Small, one per sent transfer: each has its own proof, which exists only
// once the transfer's sigil is on-chain. Until then the button is greyed and
// a tap or hover says why. A payment with no courier (paid to a bare address)
// reaches its payee only through this button, so its real proof is fetched
// ahead: sharing must start within the tap.
function ProofButton({ id, ready, handOver }) {
  const [proof, setProof] = useState(null);
  useEffect(() => {
    if (ready && handOver) wallet.coinProof(id).then(setProof, () => {});
  }, [ready, handOver, id]);
  const shareable = ready && (!handOver || proof);
  return (
    <Swap id={shareable ? "ready" : "waiting"}>
      {shareable ? (
        <PressDepth onClick={() => wallet.shareProof(id, proof)} aria-label="Share proof" className="h-8! w-8! px-0!">
          <Icon path={SHARE_ICON} className="size-[14px]" />
        </PressDepth>
      ) : (
        <ProofNotReady />
      )}
    </Swap>
  );
}

function ProofNotReady() {
  const [open, setOpen] = useState(false);
  const hovered = useRef(false);
  const hover = (over) => (event) => {
    if (event.pointerType !== "mouse") return;
    hovered.current = over;
    setOpen(over);
  };
  return (
    <span className="inline-flex" onPointerEnter={hover(true)} onPointerLeave={hover(false)}>
      <Popover
        label="Proof not ready"
        open={open}
        onOpenChange={(next) => setOpen(next || hovered.current)}
        side="left"
        className="w-[200px] p-2.5! text-[12px] leading-snug"
        trigger={
          <span className="inline-flex opacity-40">
            <PressDepth aria-label="Proof not ready yet" className="h-8! w-8! px-0!">
              <Icon path={SHARE_ICON} className="size-[14px]" />
            </PressDepth>
          </span>
        }
      >
        Proof comes once the sigil is on-chain.
      </Popover>
    </span>
  );
}

// A payer's proof file, picked from the device; like Copy, the button says
// how it went.
// `asText`: as a text action, for the foot under the tab bar.
function ImportProof({ asText }) {
  const [status, setStatus] = useState("");
  const timer = useRef(null);
  useEffect(() => () => clearTimeout(timer.current), []);
  const show = (next) => {
    setStatus(next);
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setStatus(""), 2000);
  };
  const pick = async () => {
    const file = await pickFile(".txt,text/plain");
    if (!file) return;
    try {
      const result = await wallet.importProof(file);
      show(result.placeholder ? "Placeholder" : result.received.length ? "Imported" : "Nothing new");
    } catch {
      show("Failed");
    }
  };
  return (
    <>
      {asText ? (
        <TextAction icon={status === "Imported" ? CHECK_ICON : UPLOAD_ICON} onClick={pick}>
          {status || "Import"}
        </TextAction>
      ) : (
        <PressDepth onClick={pick} aria-label="Import proof" className="min-w-[96px]">
          <Swap id={status} className="gap-2">
            <Icon path={status === "Imported" ? CHECK_ICON : UPLOAD_ICON} className="size-[14px]" />
            {status || "Import"}
          </Swap>
        </PressDepth>
      )}
    </>
  );
}

function Scanner({ onBack, onResult, onCancel }) {
  const video = useRef(null);
  const result = useRef(onResult);
  result.current = onResult;

  useEffect(() => {
    let stream = null;
    let timer = null;
    let stopped = false;
    (async () => {
      try {
        const native = "BarcodeDetector" in window ? new window.BarcodeDetector({ formats: ["qr_code"] }) : null;
        const jsQR = native ? null : (await import("jsqr")).default;
        try {
          stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: "environment" } }, audio: false });
        } catch {
          stream = await navigator.mediaDevices.getUserMedia({ video: true, audio: false });
        }
        if (stopped) return stream.getTracks().forEach((t) => t.stop());
        video.current.srcObject = stream;
        await video.current.play();
        const canvas = document.createElement("canvas");
        let busy = false;
        timer = setInterval(async () => {
          const v = video.current;
          if (busy || !v || v.readyState < 2 || !v.videoWidth) return;
          busy = true;
          try {
            let value = null;
            if (native) {
              value = (await native.detect(v))[0]?.rawValue ?? null;
            } else {
              canvas.width = v.videoWidth;
              canvas.height = v.videoHeight;
              const ctx = canvas.getContext("2d", { willReadFrequently: true });
              ctx.drawImage(v, 0, 0);
              const frame = ctx.getImageData(0, 0, canvas.width, canvas.height);
              value = jsQR(frame.data, frame.width, frame.height, { inversionAttempts: "attemptBoth" })?.data ?? null;
            }
            if (value && !stopped) result.current(value);
          } catch {
            // A frame that cannot be read yet; the next one is tried.
          } finally {
            busy = false;
          }
        }, 200);
      } catch (e) {
        if (!stopped) onCancel(e.name === "NotAllowedError" ? "Camera permission denied" : "QR scanner not available");
      }
    })();
    return () => {
      stopped = true;
      clearInterval(timer);
      stream?.getTracks().forEach((t) => t.stop());
    };
  }, []);

  return (
    <div className="flex flex-col items-center gap-3">
      <video
        ref={video}
        autoPlay
        playsInline
        muted
        className="aspect-square w-full max-w-[280px] rounded-[14px] bg-black object-cover"
      />
      <PressDepth onClick={onBack}>Back</PressDepth>
    </div>
  );
}

// The named payees whose requests are remembered, by name.
function payableContacts(contacts) {
  return Object.values(contacts)
    .filter((c) => c.name && c.request)
    .sort((a, b) => a.name.localeCompare(b.name));
}

function hasContacts(contacts) {
  return payableContacts(contacts).length > 0;
}

// Send's address book, in a modal like the backup words. It shows only once
// there is a named payee.
function ContactPicker({ contacts, onPick }) {
  const [open, setOpen] = useState(false);
  const named = payableContacts(contacts);
  if (!named.length) return null;
  return (
    <>
      <PressDepth aria-label="Contacts" onClick={() => setOpen(true)}>
        <Icon path={PERSON_ICON} className="size-[18px]" />
      </PressDepth>
      <Modal open={open} onClose={() => setOpen(false)} title="Contacts">
        <div className="flex flex-col gap-2">
          {named.map((c) => (
            <PressDepth
              key={c.request}
              onClick={() => {
                setOpen(false);
                onPick(c.request);
              }}
              className="w-full justify-start!"
            >
              {c.name}
            </PressDepth>
          ))}
        </div>
      </Modal>
    </>
  );
}


// Send's way to pay a contact (mini-app) with no request at hand: the same
// list, behind the person button where the browser wallet has its address
// book, scanner and invite (a mini-app gets no camera, and a card replaces
// the invite).
function PayContact({ contacts, onPick, label = "Pay a contact" }) {
  return (
    <ContactChooser
      contacts={contacts}
      onPick={onPick}
      title={label}
      trigger={(open) => (
        <PressDepth aria-label={label} onClick={open} className="h-8! w-8! px-0!">
          <Icon path={PERSON_ICON} className="size-[16px]" />
        </PressDepth>
      )}
    />
  );
}

function ContactChooser({ contacts: all, onPick, title, trigger }) {
  const [open, setOpen] = useState(false);
  // A contact who deleted their wallet has nothing to pay or ask by, nor
  // one whose wallet has not answered their link yet.
  const contacts = all.filter((c) => !c.gone && !c.waiting);
  const addContact = (start) => {
    setOpen(false);
    start();
  };
  return (
    <>
      {trigger(() => setOpen(true))}
      <Modal open={open} onClose={() => setOpen(false)} title={contacts.length ? title : "No contacts yet"}>
        <div className="flex flex-col gap-2">
          {contacts.map((c) => (
            <PressDepth
              key={c.id}
              onClick={() => {
                setOpen(false);
                onPick(c);
              }}
              className="w-full justify-start!"
            >
              {c.name}
            </PressDepth>
          ))}
          {!contacts.length && (
            <p className="text-[13.5px]">Send your wallet's card to someone in a chat; once they forward it to their wallet, you can ask them here.</p>
          )}
          <AddContact
            render={(start, label, icon) => (
              <PressDepth key={label} onClick={() => addContact(start)} className="w-full justify-start! gap-2">
                <Icon path={icon} className="size-[14px]" />
                {label}
              </PressDepth>
            )}
          />
        </div>
      </Modal>
    </>
  );
}

// This wallet's invite, to a chat the owner picks, as a card to forward to
// a wallet: the two bots then pair.
function sendContactCard() {
  // Pre-minted where the seam has it (the bridge's card is asked for as the
  // wallet opens), so the one click opens the chat picker at once.
  const send = (card) => globalThis.webxdc?.sendToChat?.(card.file ? { text: card.text, file: card.file } : { text: card.text });
  const ready = wallet.cachedContactCard?.();
  if (ready) {
    send(ready);
    // The next share gets a card of its own (its spare request is single-use).
    wallet.contactCard().catch(() => {});
    return;
  }
  wallet.contactCard().then(send).catch(() => {});
}

// Add contact: the card goes to the chat the owner picks; `render(start)`
// is the button. (The app never learns which chat was picked, so the card's
// greeting is generic.)
// Telegram: Add contact is Telegram's picker, and Invite shares an open
// link (a week long) into a chat, a group too; whoever taps it gets a
// wallet with this one as a contact. `render(start, label, icon)`.
// Add contact, one button wherever contacts are listed. The Delta Chat app
// sends its card to a chat; elsewhere it opens the contact dialog
// (ContactLinkHost) with the contact link, in Telegram and the browser
// alike. Someone else's link opens from where it was
// tapped, or pasted into Send's field.
function AddContact({ render }) {
  if (XDC && !TG) return render(sendContactCard, "Add contact", ADD_ICON);
  return render(() => showContactLink({ mode: "share" }), "Add contact", ADD_ICON);
}

// Contact links (client-wallet.js, "Contacts through the courier"): one
// dialog for the whole app, opened from Add contact and by a link the page
// was opened with. `share`: this wallet's link (outside Telegram, with the name its card gives); `accept`:
// a link the page came with, or pasted into Send, `{ link }`, to accept
// (under a name, outside Telegram).
const contactLinkListeners = new Set();
function showContactLink(request) {
  for (const listener of contactLinkListeners) listener(request);
}

function ContactLinkHost({ onNote }) {
  const [request, setRequest] = useState(null);
  useEffect(() => {
    contactLinkListeners.add(setRequest);
    return () => contactLinkListeners.delete(setRequest);
  }, []);
  return <ContactLinkDialog request={request} onClose={() => setRequest(null)} onNote={onNote} />;
}

function ContactLinkDialog({ request, onClose, onNote }) {
  const mode = request?.mode ?? null;
  const [name, setName] = useState("");
  const [link, setLink] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const { copy, status } = useCopyToClipboard();
  const inviter = mode === "accept" ? wallet.readContactLink(request.link)?.name || "" : "";
  useEffect(() => {
    if (!mode) return;
    setName(TG ? "" : wallet.myName());
    setLink("");
    setError("");
    setBusy(false);
  }, [request]);
  const make = async () => {
    setBusy(true);
    setError("");
    try {
      setLink(await wallet.makeContactLink(TG ? undefined : name));
    } catch (e) {
      setError(uiError(e, "Could not make a link"));
    } finally {
      setBusy(false);
    }
  };
  const accept = async (text) => {
    setBusy(true);
    setError("");
    try {
      if (!TG && name.trim()) wallet.setMyName(name);
      const { name: added, known } = await wallet.acceptContactLink(text);
      onClose();
      onNote(known ? `${added} is already a contact` : `Added ${added}: you can pay them once their wallet answers`);
    } catch (e) {
      setError(uiError(e, "Could not open that link"));
      setBusy(false);
    }
  };
  const shareSheet = async () => {
    try {
      if (TG) await wallet.shareContactLink(link);
      else await navigator.share({ text: CONTACT_LINK_TEXT, url: link });
    } catch {}
  };
  const canShare = TG || (!!navigator.share && typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches);
  const title = mode === "share" ? "Invite with a link" : inviter ? `${inviter} wants to add you` : "Someone wants to add you";
  // Outside Telegram, a link made in the Telegram wallet: someone who uses
  // that wallet opens it there instead.
  const inTelegram = mode === "accept" && !XDC ? wallet.telegramLinkFor(request.link) : null;
  const nameField = !TG && (
    <FloatingLabelInput label="Your name, as they see it" value={name} onChange={setName} maxLength={64} autoComplete="off" />
  );
  return (
    <Modal open={!!mode} onClose={onClose} title={title}>
      <div className="flex flex-col gap-3 text-[13.5px]">
        {mode === "share" && !link && TG && (
          // Telegram: the bot's invite for people on Telegram (they start
          // the bot, so it can notify them), the contact link for the rest.
          <>
            <PressDepth
              onClick={() => {
                onClose();
                wallet.inviteFriends().catch(() => {});
              }}
              className="w-full justify-start! gap-2"
            >
              <Icon path={SHARE_ICON} className="size-[14px]" />
              Someone on Telegram
            </PressDepth>
            <PressDepth onClick={make} disabled={busy} className="w-full justify-start! gap-2">
              <Icon path={SHARE_ICON} className="size-[14px]" />
              {busy ? "Making…" : "Someone not on Telegram"}
            </PressDepth>
            <p>Either link works for a week, in any chat, a group too: whoever opens it gets a wallet with you as a contact. On Telegram it opens this wallet, and Telegram tells them when you pay or ask; elsewhere it opens the browser wallet.</p>
          </>
        )}
        {mode === "share" && !link && !TG && (
          <>
            <p>Anyone who opens it in their wallet, in a browser or in Telegram, becomes your contact, for a week from now. Send it in any chat, a group too.</p>
            {nameField}
            <PressDepth onClick={make} disabled={busy} className="w-full">
              {busy ? "Making…" : "Make link"}
            </PressDepth>
          </>
        )}
        {mode === "share" && link && (
          <>
            <p className="break-all font-mono text-[11.5px]">{link}</p>
            <div className="flex gap-2">
              <PressDepth onClick={() => copy(link)} wrapperClassName="flex-1" className="w-full">
                {status === "copied" ? "Copied" : "Copy"}
              </PressDepth>
              {canShare && (
                <PressDepth onClick={shareSheet} wrapperClassName="flex-1" className="w-full">
                  Share
                </PressDepth>
              )}
            </div>
            <p>{TG ? "It opens the browser wallet, with you as a contact." : "It works for a week, a group too. Someone with the Telegram wallet can open it there."}</p>
          </>
        )}
        {mode === "accept" && (
          <>
            <p>{`Add ${inviter || "them"} as a contact, to pay and ask each other. They see your wallet only as a contact, never your other contacts.`}</p>
            {nameField}
            <PressDepth onClick={() => accept(request.link)} disabled={busy} className="w-full">
              {busy ? "Adding…" : "Add contact"}
            </PressDepth>
            {inTelegram && (
              <PressDepth onClick={() => location.assign(inTelegram)} className="w-full">
                I use the Telegram wallet
              </PressDepth>
            )}
          </>
        )}
        {error && <p className="text-red-600">{error}</p>}
      </div>
    </Modal>
  );
}

const CONTACT_LINK_TEXT = "Add me as a contact in Shielded Wallet (test coins only):";

// A contact link the page was opened with (outside Telegram): kept for the
// wallet screen, which asks to accept it, and taken off the address bar.
const CONTACT_LINK_OPENED = "glass_contact_link_opened";
if (!XDC && /[#&]contact=/.test(globalThis.location?.hash || "")) {
  try {
    sessionStorage.setItem(CONTACT_LINK_OPENED, location.href);
  } catch {}
  history.replaceState(null, "", `${location.pathname}${location.search}`);
}
// Whose link it is, for the first screen of someone with no wallet yet:
// one link both makes the wallet and adds them.
// Telegram: the Mini App opened by a contact link's `startapp`, once per
// launch (the parameter stays for the whole launch, reloads included).
if (TG) {
  const start = wallet.startContactLink();
  try {
    if (start && sessionStorage.getItem("glass_start_taken") !== start) {
      sessionStorage.setItem("glass_start_taken", start);
      sessionStorage.setItem(CONTACT_LINK_OPENED, start);
    }
  } catch {}
}
const invitedBy = (() => {
  try {
    const opened = sessionStorage.getItem(CONTACT_LINK_OPENED);
    return opened ? (wallet.readContactLink(opened)?.name ?? "") : null;
  } catch {
    return null;
  }
})();
const invitedInTelegram = (() => {
  try {
    const opened = sessionStorage.getItem(CONTACT_LINK_OPENED);
    return opened && !XDC ? wallet.telegramLinkFor(opened) : null;
  } catch {
    return null;
  }
})();

// Contacts (mini-app): a person button at the wallet's top right corner,
// opening a list under it of the wallets this one is paired with, each with
// Pay (Send with them chosen; the bots settle the request between them) and
// Ask (an amount and a message, sent to their wallet as a request), and Add
// contact at the bottom, alone with a word on it while there are none.
// `askNow`: on Request, a tap on a name asks them for what the page shows
// (`askStart`: its amount and message), nothing more to fill in; on Activity
// each name has Pay and Ask.
// A contact's name, with "New wallet" under it for a week after they paired
// again under another key.
const RENEWED_SHOWN_MS = 7 * 24 * 3600 * 1000;
function ContactName({ contact, className = "" }) {
  const renewed = contact.renewed && Date.now() - contact.renewed < RENEWED_SHOWN_MS;
  return (
    <span className={`flex min-w-0 flex-col ${className}`}>
      <span className="truncate font-medium">{contact.name}</span>
      {renewed && <span className="text-[11.5px]">New wallet</span>}
    </span>
  );
}

function ContactsMenu({ contacts, onPay, onAsk, onAsked, askStart = null, askNow = false }) {
  const [open, setOpen] = useState(false);
  const [asking, setAsking] = useState(null);
  // Edit: each row offers Rename and Remove instead of Pay and Ask; Remove
  // asks first.
  const [editing, setEditing] = useState(false);
  const [removing, setRemoving] = useState(null);
  const [renaming, setRenaming] = useState(null);
  useEffect(() => {
    if (!open || !contacts.length) setEditing(false);
  }, [open, contacts.length]);
  const pick = (action) => () => {
    setOpen(false);
    action();
  };
  const ask = async (c) => {
    const sum = askStart?.amount || null;
    try {
      await onAsk(c, sum, askStart?.memo || null);
      onAsked(`Asked ${c.name} for ${sum ? formatBtc(sum) : "any amount"}`);
    } catch (e) {
      onAsked(uiError(e, "Could not ask"));
    }
  };
  return (
    <>
      <Popover
        label="Contacts"
        open={open}
        onOpenChange={setOpen}
        side="bottom"
        align="end"
        className="w-[min(320px,calc(100vw-32px))] p-2!"
        trigger={
          <PressDepth aria-label="Contacts" className="h-8! w-8! px-0!">
            <Icon path={PERSON_ICON} className="size-[16px]" />
          </PressDepth>
        }
      >
        {contacts.length ? (
          <ul className="max-h-[260px] overflow-y-auto">
            {contacts.map((c) => (
              <li key={c.id} className="border-b border-black last:border-b-0 dark:border-white">
                {editing ? (
                  <div className="flex items-center justify-between gap-3 px-1.5 py-2">
                    <span className="min-w-0 truncate text-[14px] font-medium">{c.name}</span>
                    <span className="flex shrink-0 items-center gap-1.5">
                      <PressDepth onClick={() => setRenaming(c)} className="h-8!">
                        Rename
                      </PressDepth>
                      <PressDepth onClick={() => setRemoving(c)} className="h-8!">
                        Remove
                      </PressDepth>
                    </span>
                  </div>
                ) : c.gone || c.waiting ? (
                  <div className="flex items-center justify-between gap-3 px-1.5 py-2">
                    <span className="min-w-0 truncate text-[14px] font-medium">{c.name}</span>
                    <span className="shrink-0 text-[12.5px]">{c.gone ? "Deleted their wallet" : "Waiting for their wallet"}</span>
                  </div>
                ) : askNow ? (
                  <PressDepth depth={0} tilt={2} onClick={pick(() => ask(c))} wrapperClassName="w-full" className="h-auto! w-full justify-between! rounded-none! border-0! px-1.5! py-2! text-left text-[14px]!">
                    <ContactName contact={c} />
                    <span className="shrink-0 text-[12.5px]">{`Ask for ${askStart?.amount ? formatBtc(askStart.amount) : "any amount"}`}</span>
                  </PressDepth>
                ) : (
                  <div className="flex items-center justify-between gap-3 px-1.5 py-2">
                    <ContactName contact={c} className="text-[14px]" />
                    <span className="flex shrink-0 items-center gap-1.5">
                      <PressDepth onClick={pick(() => onPay(c))} className="h-8!">
                        Pay
                      </PressDepth>
                      <PressDepth onClick={pick(() => setAsking(c))} className="h-8!">
                        Ask
                      </PressDepth>
                    </span>
                  </div>
                )}
              </li>
            ))}
          </ul>
        ) : (
          <p className="px-1.5 pt-1 pb-2 text-[12.5px]">
            {TG
              ? "No contacts yet. Add contact makes an invite link for any chat, a group too. Once they open their wallet, they appear here."
              : XDC
                ? "No contacts yet. Add contact sends your wallet's card to a chat; once they forward it to their wallet, they appear here."
                : "No contacts yet. Add contact makes a link to send in any chat; once their wallet answers, they appear here, to pay and ask."}
          </p>
        )}
        {editing ? (
          <PressDepth onClick={() => setEditing(false)} className="mt-1 w-full">
            Done
          </PressDepth>
        ) : (
          <>
            <AddContact
              render={(start, label, icon) => (
                <PressDepth key={label} onClick={pick(start)} className="mt-1 w-full justify-start! gap-2">
                  <Icon path={icon} className="size-[14px]" />
                  {label}
                </PressDepth>
              )}
            />
            {contacts.length > 0 && (
              <PressDepth onClick={() => setEditing(true)} className="mt-1 w-full justify-start! gap-2">
                <Icon path={EDIT_ICON} className="size-[14px]" />
                Edit contacts
              </PressDepth>
            )}
          </>
        )}
      </Popover>
      <AskPrompt contact={asking} onClose={() => setAsking(null)} onAsk={onAsk} onAsked={onAsked} start={askStart} />
      <RenamePrompt contact={renaming} onClose={() => setRenaming(null)} onDone={onAsked} />
      <Modal
        open={!!removing}
        onClose={() => setRemoving(null)}
        title={removing ? `Remove ${removing.name}?` : ""}
        description="Their requests waiting here go too. Past payments keep their name, they are not told, and you can add them again later."
        footer={
          <>
            <PressDepth onClick={() => setRemoving(null)}>Cancel</PressDepth>
            <PressDepth
              onClick={async () => {
                const c = removing;
                setRemoving(null);
                try {
                  await wallet.removeContact(c.id);
                  onAsked(`Removed ${c.name}`);
                } catch (e) {
                  onAsked(uiError(e, "Could not remove"));
                }
              }}
            >
              Remove
            </PressDepth>
          </>
        }
      />
    </>
  );
}

// A contact's name as this wallet shows it; their own cards and Telegram no
// longer change it.
function RenamePrompt({ contact, onClose, onDone }) {
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  useEffect(() => {
    setName(contact?.name ?? "");
    setError("");
  }, [contact]);
  const save = async (event) => {
    event?.preventDefault?.();
    try {
      await wallet.renameContact(contact.id, name);
      onClose();
      onDone(`Renamed to ${name.trim()}`);
    } catch (e) {
      setError(uiError(e, "Could not rename"));
    }
  };
  return (
    <Modal
      open={!!contact}
      onClose={onClose}
      title="Rename contact"
      footer={
        <>
          <PressDepth onClick={onClose}>Cancel</PressDepth>
          <PressDepth onClick={save} disabled={!name.trim()}>
            Save
          </PressDepth>
        </>
      }
    >
      <form onSubmit={save}>
        <FloatingLabelInput label="Name" value={name} onChange={setName} maxLength={64} autoComplete="off" hint={error} invalid={!!error} />
      </form>
    </Modal>
  );
}

// Ask a contact for a payment: the amount (none: any) and a message, in a
// modal like the backup words; `requestFrom` sends the request to their wallet.
// `start`: the amount and message to begin with (what Request shows).
function AskPrompt({ contact, onClose, onAsk, onAsked, start = null }) {
  const [amount, setAmount] = useState("");
  const [memo, setMemo] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    setAmount(start?.amount ? String(start.amount) : "");
    setMemo(start?.memo || "");
    setError("");
  }, [contact]);
  const ask = async (event) => {
    event.preventDefault();
    if (!contact || busy) return;
    const sum = parseInt(amount) || 0;
    setBusy(true);
    try {
      await onAsk(contact, sum || null, memo.trim() || null);
      onAsked(`Asked ${contact.name} for ${sum ? formatBtc(sum) : "any amount"}`);
      onClose();
    } catch (e) {
      setError(uiError(e, "Could not ask"));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal open={!!contact} onClose={onClose} title={contact ? `Ask ${contact.name}` : "Ask"}>
      <form onSubmit={ask} className="flex flex-col gap-2">
        <FloatingLabelInput
          label="Amount (empty for any)"
          value={amount}
          onChange={(value) => setAmount(String(value).replace(/\D/g, "").slice(0, MAX_SATS_DIGITS))}
          fieldProps={{ inputMode: "numeric" }}
          autoComplete="off"
        />
        <FloatingLabelInput label="Message" value={memo} onChange={setMemo} maxLength={80} autoComplete="off" hint={error} invalid={!!error} />
        {/* Buttons of their own size at the right, as the other dialogs have
            them: a full-width one read as Send's slider. */}
        <div className="mt-1 flex justify-end gap-2">
          <PressDepth type="button" onClick={onClose}>
            Cancel
          </PressDepth>
          <PressDepth type="submit" disabled={busy}>
            {busy ? "Asking…" : "Ask"}
          </PressDepth>
        </div>
      </form>
    </Modal>
  );
}

// What to do next, as a numbered list for the top section above the tab bar.
function Steps({ items }) {
  return (
    <ol className="flex flex-col gap-2">
      {items.map((item, i) => (
        <li key={item} className="flex items-center gap-3 text-[13.5px]">
          <span className="grid size-6 shrink-0 place-items-center rounded-[7px] border border-black text-[12px] font-semibold tabular-nums dark:border-white">{i + 1}</span>
          <span>{item}</span>
        </li>
      ))}
    </ol>
  );
}

// Send: the number pad straight away, with the request it pays in the top
// section above the tab bar (typed, pasted, scanned, or from a friend who
// scans an invite), then slide to send.
function SendFlow({ start, balance, price, header, foot, contacts, chatContacts = [], transfers = [], onSend, onDone }) {
  const reduced = useReducedMotion();
  const [mode, setMode] = useState("pad");
  // Mini-app: the pad, or its History of sends (the foot's History/Back).
  const [page, setPage] = useState(0);
  const [address, setAddress] = useState("");
  // The parsed request, `{ link: true }` for a payment link, or
  // `{ contact }` for a contact paid through the bots (mini-app); null while
  // there is none.
  const [recipient, setRecipient] = useState(start.contact ? { contact: start.contact } : null);
  const [recipientError, setRecipientError] = useState("");
  const [touched, setTouched] = useState(false);
  const [room, setRoom] = useState(start.room);
  // A payment link's request, while it is on its way.
  const pending = useRef(null);
  const reads = useRef(0);
  const field = useRef(null);
  const [status, setStatus] = useState(start.contact ? `To ${start.contact.name}` : "");
  const [requested, setRequested] = useState(null);
  const [sent, setSent] = useState(false);
  // Every payment the slide makes, all on one sigil: `[{ address, amount }]`,
  // the one at `at` on the pad, which holds its request and amount while
  // it is on show (its entry here is updated when the pad moves on).
  const [payments, setPayments] = useState([{ address: "", amount: 0 }]);
  const [at, setAt] = useState(0);
  const many = payments.length > 1;
  const others = payments.reduce((sum, p, i) => (i === at ? sum : sum + p.amount), 0);
  const present = useIsPresent();

  // Activity follows a moment after the slide, unless this pane is already
  // leaving for a tab chosen meanwhile.
  useEffect(() => {
    if (!sent || !present) return;
    const timer = setTimeout(onDone, 450);
    return () => clearTimeout(timer);
  }, [sent, present]);

  const exceeds = (value) => balance !== null && value + others > balance;
  // A request that names its amount fixes the pad.
  const amount = useAmount({ price, initial: start.amount, limit: exceeds, fixed: requested !== null });
  useTypingKeys(amount.press, undefined, TYPED && page === 0);
  const { sats, shake } = amount;

  // Read what was typed, pasted or scanned: a payment link or a request.
  // A contact picked on the pad (mini-app): paid through the bots, no
  // request typed; whatever was typed goes.
  const pickContact = (contact) => {
    reads.current += 1;
    pending.current = null;
    setRecipientError("");
    setRequested(null);
    setStatus("");
    setTouched(false);
    setAddress("");
    setRecipient({ contact });
  };

  const resolve = async (value) => {
    const read = ++reads.current;
    pending.current = null;
    setRecipientError("");
    setRequested(null);
    setStatus("");
    // A contact link pasted or scanned here: the dialog to add them.
    if (wallet.readContactLink(value)) {
      setAddress("");
      setRecipient(null);
      showContactLink({ mode: "accept", link: String(value).trim() });
      return;
    }
    const link = payLinkRoom(value);
    if (link) {
      setAddress(String(value).trim());
      setRecipient({ link: true });
      const arriving = awaitPaymentLink(link);
      pending.current = arriving;
      arriving.then(
        (invoice) => {
          if (pending.current !== arriving) return;
          setAddress(invoice);
          setRecipient({});
        },
        (e) => {
          if (pending.current !== arriving) return;
          setRecipient(null);
          setTouched(true);
          setRecipientError(uiError(e, "This payment link has expired"));
        },
      );
      return;
    }
    const normalized = normalizeScannedPayment(value);
    setAddress(normalized);
    setRecipient(null);
    if (!normalized) return;
    try {
      await opened;
      const request = await wallet.parseRequest(normalized);
      if (read !== reads.current) return;
      // A request naming its amount fixes it; the slide still confirms.
      const fixed = request.amount ? Number(request.amount) : null;
      if (fixed) {
        setRequested(fixed);
        amount.set(fixed);
      }
      const named = contacts[request.address]?.name;
      setStatus(named ? `To ${named}` : "");
      setRecipientError("");
      setRecipient(request);
    } catch (e) {
      if (read === reads.current) setRecipientError("Not a payment request");
    }
  };

  useEffect(() => {
    if (start.address) resolve(start.address);
  }, []);

  // Telegram: its own QR scanner, over the app; what it read goes in the
  // field as if pasted.
  const scanInTelegram = async () => {
    try {
      const text = await wallet.scanCode();
      if (!text) return;
      setTouched(true);
      resolve(text.trim());
    } catch (e) {
      setTouched(true);
      setRecipientError(uiError(e, "Could not scan"));
    }
  };

  // Check the payee on the pad: false, with the reason shown, when it
  // cannot be paid (`together`: with others on one sigil).
  const ready = (together = many) => {
    if (recipient?.link && together) {
      setTouched(true);
      setRecipientError("A payment link is paid on its own");
      return false;
    }
    if (!recipient) {
      setTouched(true);
      if (!recipientError) setRecipientError(TG ? "Enter a payment request or pick a contact" : XDC ? "Select a contact" : "Enter a payment request");
      field.current?.focus();
      return false;
    }
    if (!sats) {
      setStatus("Choose an amount");
      shake();
      return false;
    }
    if (exceeds(sats)) {
      setStatus("Not enough balance");
      shake();
      return false;
    }
    return true;
  };

  // The payments with the pad's own taken in.
  const withPad = () => payments.map((p, i) => (i === at ? { address, amount: sats } : p));

  // Put payment `i` of `list` on the pad: its request read again (and its
  // amount fixed if the request names one), its amount on the pad.
  const show = (i, list) => {
    setPayments(list);
    setAt(i);
    reads.current += 1;
    pending.current = null;
    setTouched(false);
    setRecipientError("");
    setStatus("");
    setRequested(null);
    setRecipient(null);
    setAddress(list[i].address);
    amount.set(list[i].amount);
    if (list[i].address) resolve(list[i].address);
  };

  // "+": the payment on the pad is kept, and a new one comes on the pad.
  const addAnother = () => {
    if (!ready(true)) return;
    const list = [...withPad(), { address: "", amount: 0 }];
    show(list.length - 1, list);
  };

  // ‹ ›: step to another payment to check or change it, once the one on the
  // pad can be paid (or is still empty), so every payment kept can be.
  const step = (by) => {
    if ((address || sats) && !ready(true)) return;
    show(at + by, withPad());
  };

  // ×: drop the payment on the pad.
  const drop = () => {
    const list = payments.filter((_, i) => i !== at);
    show(Math.min(at, list.length - 1), list);
  };

  const confirm = () => {
    if (!many) {
      if (!ready()) return false;
      onSend({ address: recipient.link ? pending.current : address, amount: sats, room, queued: start.queued, contact: recipient.contact ?? null });
      setSent(true);
      return true;
    }
    // A payment begun on the pad must be complete; an empty one is left out.
    // The others were checked as the pad moved on from them.
    if ((address || sats) && !ready()) return false;
    onSend({ batch: withPad().filter((p) => p.address && p.amount) });
    setSent(true);
    return true;
  };

  // Scanning and inviting come in from the right, the pad back from the
  // left; with reduced motion they only fade.
  const side = reduced ? 0 : mode === "pad" ? -1 : 1;
  const top =
    mode === "pad" && XDC && !TG ? (
      // The chat wallet has no request box: a payee is a contact picked here,
      // or a request Activity's Pay brought along; the pane shows which.
      // Telegram's has one (it pays any wallet's request), with Scan by
      // Telegram's own scanner and its contacts beside it.
      <Slide key="pad" dir={side} className="absolute inset-0 flex items-start justify-end">
        <PayContact contacts={chatContacts} onPick={pickContact} />
      </Slide>
    ) : mode === "pad" ? (
      <Slide key="pad" dir={side} className="absolute inset-0 flex items-start gap-2">
        <FloatingLabelInput
          label={many ? `Payment ${at + 1} of ${payments.length}` : recipient?.contact ? "Contact" : "Payment request"}
          value={recipient?.contact ? recipient.contact.name : address}
          inputRef={field}
          onChange={(value) => {
            setTouched(false);
            resolve(value);
          }}
          onBlur={() => setTouched(true)}
          autoComplete="off"
          hint={touched ? recipientError : ""}
          invalid={touched && !!recipientError}
          trailing={
            (many || (!address && !recipient?.contact && navigator.clipboard?.readText)) && (
              <span className="flex items-center gap-1">
                {!address && !recipient?.contact && navigator.clipboard?.readText && (
                  <PasteButton
                    compact={hasContacts(contacts) || many}
                    onPaste={(text) => {
                      setTouched(true);
                      resolve(text.trim());
                    }}
                  />
                )}
                {many && (
                  <PressDepth depth={2} aria-label="Remove this payment" onClick={drop} className="h-6! w-6! px-0!">
                    <Icon path={CLOSE_ICON} className="size-[12px]" />
                  </PressDepth>
                )}
              </span>
            )
          }
          className="min-w-0 flex-1"
        />
        <div className="flex gap-1.5 pt-[20px]">
          {XDC ? (
            <>
              <PayContact contacts={chatContacts} onPick={pickContact} />
              <PressDepth aria-label="Scan QR code" onClick={scanInTelegram} className="h-8! w-8! px-0!">
                <Icon path={SCAN_ICON} className="size-[16px]" />
              </PressDepth>
            </>
          ) : (
            <>
              <ContactPicker
                contacts={contacts}
                onPick={(request) => {
                  setTouched(true);
                  resolve(request);
                }}
              />
              {chatContacts.some((c) => !c.gone && !c.waiting) && <PayContact contacts={chatContacts} onPick={pickContact} />}
              <PressDepth aria-label="Scan QR code" onClick={() => setMode("scan")}>
                <Icon path={SCAN_ICON} className="size-[18px]" />
              </PressDepth>
              <PressDepth aria-label="Invite someone new" onClick={() => setMode("invite")}>
                <Icon path={QR_ICON} className="size-[18px]" />
              </PressDepth>
            </>
          )}
        </div>
      </Slide>
    ) : (
      <Slide key={mode} dir={side} className="absolute inset-0 grid place-items-center pb-4">
        <Steps
          items={
            mode === "scan"
              ? ["Point the camera at a payment QR", "Pick the amount and slide to send"]
              : ["Your friend scans this code", "A wallet opens on their phone", "You pick the amount and send"]
          }
        />
      </Slide>
    );

  // The pad: the recipient, the amount and the slide. In the mini-app the
  // pane pages between it and History, so it is one piece.
  const pad = (
    <div className="flex min-h-0 flex-1 flex-col justify-end">
      <div className="flex min-h-0 flex-1 flex-col justify-center overflow-hidden">
        {recipient?.address && (
          <Swap id={`${recipient.address}:${recipient.courier}:${recipient.memo}`} className="max-w-full">
            <RequestDetails request={recipient} named={contacts[recipient.address]?.name} chatContacts={chatContacts} />
          </Swap>
        )}
        {recipient?.contact && (
          <div className="flex max-w-full flex-col items-start gap-0.5 text-[13px]">
            <span className="font-medium">{recipient.contact.name}</span>
          </div>
        )}
        {XDC && !TG && !recipient && (
          <p className="text-[13px]">{recipientError || "Pick a contact at the top right."}</p>
        )}
      </div>
      <AmountLine
        amount={amount}
        price={price}
        side={
          // Two buttons: ‹ back to the payment before, once there is
          // one; and + for another payee once the one on the pad has a
          // request and an amount, which is › to the next one while
          // the pad is not on the last.
          <span className="flex shrink-0 items-center gap-1.5">
            <AnimatePresence initial={false} mode="popLayout">
              {at > 0 && (
                <motion.span key="back" {...FADE} className="flex">
                  <PressDepth aria-label="Previous payment" onClick={() => step(-1)} className="h-10! w-10! px-0!">
                    <Icon path={CHEVRON_LEFT_ICON} className="size-[18px]" />
                  </PressDepth>
                </motion.span>
              )}
              {at < payments.length - 1 ? (
                <motion.span key="next" {...FADE} className="flex">
                  <PressDepth aria-label="Next payment" onClick={() => step(1)} className="h-10! w-10! px-0!">
                    <Icon path={CHEVRON_RIGHT_ICON} className="size-[18px]" />
                  </PressDepth>
                </motion.span>
              ) : (
                recipient &&
                !recipient.link &&
                !recipient.contact &&
                sats > 0 && (
                  <motion.span key="add" {...FADE} className="flex">
                    <PressDepth aria-label="Add another payee" onClick={addAnother} className="h-10! w-10! px-0!">
                      <Icon path={ADD_ICON} className="size-[16px]" />
                    </PressDepth>
                  </motion.span>
                )
              )}
            </AnimatePresence>
          </span>
        }
        sub={
          // With several payments, the total in place of the pad's
          // other currency; which payment is on the pad is the field's
          // label, and × beside it drops it.
          many ? (
            <span className="truncate">
              <Swap id={status || "many"}>{status || `${formatBtc(sats + others)} total`}</Swap>
            </span>
          ) : (
            <span className="truncate">
              {amount.inUsd ? formatBtc(sats) : formatUsd(sats, price) || (XDC ? "" : "$0.00")}
              {" · "}
              <Swap id={status || "available"}>{status || (balance !== null ? `${formatBtc(balance)} available` : "")}</Swap>
            </span>
          )
        }
      />
      {TYPED ? null : <Keypad onPress={amount.press} />}
      <div className="mt-2">
        <SlideToConfirm onConfirm={confirm} label="Slide to send" confirmedLabel="Sent" />
      </div>
    </div>
  );
  const sends = transfers.filter((t) => t.direction === "OUTGOING");
  return (
    <>
      {header &&
        createPortal(
          <AnimatePresence initial={false} custom={side}>
            {top}
          </AnimatePresence>,
          header,
        )}
      {foot &&
        createPortal(
          <>
            {/* On the right, where Request keeps its History. */}
            <span />
            <TextAction icon={LIST_ICON} onClick={() => setPage((p) => (p ? 0 : 1))}>
              {page ? "Back" : "History"}
            </TextAction>
          </>,
          foot,
        )}
      <AnimatePresence initial={false} mode="popLayout" custom={side}>
        {mode === "scan" && (
          <Slide key="scan" dir={side}>
            <Scanner
              onBack={() => setMode("pad")}
              onResult={(value) => {
                setMode("pad");
                resolve(value);
              }}
              onCancel={(message) => {
                setMode("pad");
                if (message) {
                  setTouched(true);
                  setRecipientError(message);
                }
              }}
            />
          </Slide>
        )}
        {mode === "invite" && (
          <Slide key="invite" dir={side}>
            <InviteQr
              onBack={() => setMode("pad")}
              onReceiverReady={(invoice, room) => {
                setRoom(room);
                setMode("pad");
                resolve(invoice);
              }}
            />
          </Slide>
        )}
        {mode === "pad" && (
          <Slide key="pad" dir={side} className="flex min-h-0 flex-1 flex-col justify-end">
            {XDC ? (
              <Pager page={page}>
                {pad}
                <div className="flex min-h-0 flex-1 flex-col gap-3">
                  {sends.length ? (
                    <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
                      <History transfers={sends} price={price} contacts={contacts} />
                    </div>
                  ) : (
                    <p className="px-1.5 pt-1 text-[13px]">Nothing sent yet.</p>
                  )}
                </div>
              </Pager>
            ) : (
              pad
            )}
          </Slide>
        )}
      </AnimatePresence>
    </>
  );
}

// Who a request pays, in words: the contact it names (by the chat address it
// carries, or a name saved for its address), else what kind of wallet made it.
function payeeOf(request, named, chatContacts) {
  const chat = request.chat || "";
  const tg = /^(\d+)@telegram\.invalid$/.exec(chat);
  const contact = chat ? chatContacts.find((c) => c.id === (tg ? `tg:${tg[1]}` : chat)) : null;
  if (contact?.name || named) return contact?.name || named;
  if (tg) return "a Telegram account";
  if (chat) return chat;
  return request.courier ? "a browser wallet" : "a wallet";
}

// What the payment request on Send's pad is, in the band above the amount.
// The chat wallets (Telegram's too) have one line there on a phone: who it
// pays and the payee's message. The browser wallet has two: the address it
// pays (its start and end), then the courier its proof goes to and the
// message.
function RequestDetails({ request, named, chatContacts = [] }) {
  if (XDC) {
    return (
      <div className="flex max-w-full items-baseline gap-1 text-[13px]">
        <span className="max-w-[16rem] shrink-0 truncate font-medium">{`To ${payeeOf(request, named, chatContacts)}`}</span>
        {request.memo && <span className="min-w-0 truncate">{`· “${request.memo}”`}</span>}
      </div>
    );
  }
  const via = request.courier ? hostOf(request.courier) : "No courier";
  const line = request.memo ? `${via} · “${request.memo}”` : via;
  return (
    <div className="flex max-w-full flex-col items-start gap-0.5 text-[13px]">
      <span className="font-medium tabular-nums">{`${request.address.slice(0, 10)}…${request.address.slice(-10)}`}</span>
      {line && <span className="max-w-full truncate">{line}</span>}
    </div>
  );
}

// The amount typed on the number pad, in ₿ or, at `price`, in dollar cents.
// A key that would take it over `limit` (Send's balance) or a pad that is
// `fixed` (a request that names its amount) shakes the figure instead.
function useAmount({ price, initial = 0, limit = () => false, fixed = false }) {
  const [amountStr, setAmountStr] = useState(initial ? String(initial) : "");
  const [inUsd, setInUsd] = useState(false);
  const [sats, setSats] = useState(initial || 0);
  const [scope, animate] = useAnimate();
  const shake = () => animate(scope.current, { x: [0, -10, 10, -6, 6, 0] }, { duration: 0.36 });
  const satsFrom = (value, usd) => (usd ? (price ? Math.round(((parseInt(value) || 0) / 100 / price) * 1e8) : 0) : parseInt(value) || 0);
  const press = (key) => {
    if (fixed) return shake();
    if (key === "del") {
      if ((parseInt(amountStr) || 0) === 0) return shake();
      const value = amountStr.slice(0, -1);
      setAmountStr(value);
      setSats(satsFrom(value, inUsd));
      return;
    }
    if (amountStr.length >= (inUsd ? MAX_USD_CENTS_DIGITS : MAX_SATS_DIGITS)) return;
    const value = amountStr + key;
    const next = satsFrom(value, inUsd);
    if (limit(next)) return shake();
    setAmountStr(value);
    setSats(next);
  };
  // What was typed into the amount field (mini-app): digits only, within
  // the pad's limits, over `limit` shaken off like a key.
  const type = (text) => {
    if (fixed) return shake();
    const value = String(text).replace(/\D/g, "").replace(/^0+(?=\d)/, "").slice(0, inUsd ? MAX_USD_CENTS_DIGITS : MAX_SATS_DIGITS);
    const next = satsFrom(value, inUsd);
    if (limit(next)) return shake();
    setAmountStr(value);
    setSats(next);
  };
  const setCurrency = (usd) => {
    if (!price || usd === inUsd) return;
    setInUsd(usd);
    setAmountStr(usd ? formatUsdCentsEntryFromSats(sats, price) : sats ? String(sats) : "");
  };
  // Put an amount in ₿ on the pad, or clear it with 0.
  const set = (value) => {
    setAmountStr(value ? String(value) : "");
    setInUsd(false);
    setSats(value);
  };
  return { amountStr, inUsd, sats, scope, shake, press, type, setCurrency, set };
}

// The mini-app's amount entry in place of the number pad: the keyboard
// types straight into the figure on show (digits, Backspace, Enter for
// `onDone`), with no field on screen, unless a text field has focus, whose
// typing is its own. `active` names the screen that takes it.
function useTypingKeys(onPress, onDone, active) {
  const handlers = useRef(null);
  handlers.current = { onPress, onDone };
  useEffect(() => {
    if (!active) return;
    const onKey = (event) => {
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
      const target = event.target;
      if (target instanceof Element && (target.closest("input, textarea, select") || target.isContentEditable)) return;
      const { onPress, onDone } = handlers.current;
      if (/^[0-9]$/.test(event.key)) onPress(event.key);
      else if (event.key === "Backspace" || event.key === "Delete") onPress("del");
      else if (event.key === "Enter" && onDone) onDone();
      else return;
      event.preventDefault();
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [active]);
}

// The amount over the number pad: the figure, the line `sub` under it, and
// the currency toggle with `side` before it.
function AmountLine({ amount, price, side, sub }) {
  const figure = useFit(34);
  return (
    <div className="flex items-center justify-between gap-3 pb-2">
      <div ref={amount.scope} className="min-w-0 flex-1 tabular-nums">
        <div ref={figure} className="inline-flex whitespace-nowrap text-[34px] font-semibold leading-tight tracking-tight">
          <Swap id={amount.inUsd ? "usd" : "btc"}>
            <Typed text={amount.inUsd ? formatCurrencyCentsInput(amount.amountStr) : formatBtc(amount.sats)} />
          </Swap>
        </div>
        <div className="flex items-center gap-1 text-[12.5px] text-black dark:text-white">{sub}</div>
      </div>
      {side}
      {price ? (
        <SegmentedControl
          label="Currency"
          options={[
            { value: "btc", label: SIGN },
            { value: "usd", label: XDC ? "US$" : "$" },
          ]}
          value={amount.inUsd ? "usd" : "btc"}
          onValueChange={(value) => amount.setCurrency(value === "usd")}
          className="w-24 shrink-0"
        />
      ) : null}
    </div>
  );
}

const KEYS = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "", "0", "del"];

// `compact` keys are a little shorter. `onDone` puts a check key in the
// empty corner beside 0, styled like delete: Request's way back to its QR.
// A physical keyboard works the pad too while it is on screen: digits,
// Backspace for delete and Enter for the check key (where there is one),
// unless a text field has focus, whose typing and paste are its own.
function Keypad({ onPress, onDone, compact }) {
  const handlers = useRef(null);
  handlers.current = { onPress, onDone };
  useEffect(() => {
    // The mini-app types into the figure instead (useTypingKeys): no pad keys.
    if (XDC) return;
    const onKey = (event) => {
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
      const target = event.target;
      if (target instanceof Element && (target.closest("input, textarea, select") || target.isContentEditable)) return;
      const { onPress, onDone } = handlers.current;
      if (/^[0-9]$/.test(event.key)) onPress(event.key);
      else if (event.key === "Backspace" || event.key === "Delete") onPress("del");
      else if (event.key === "Enter" && onDone) onDone();
      else return;
      // Not also the focused button's own activation (Enter on a digit).
      event.preventDefault();
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, []);
  return (
    <div className="grid grid-cols-3 gap-2">
      {KEYS.map((key) =>
        key ? (
          <PressDepth
            key={key}
            aria-label={key === "del" ? "Delete" : key}
            onClick={() => onPress(key)}
            className="h-9! w-full text-[20px]! font-normal"
          >
            {key === "del" ? <Icon path={BACKSPACE_ICON} className="size-6" /> : key}
          </PressDepth>
        ) : onDone ? (
          <PressDepth key="done" aria-label="Done" onClick={onDone} className={`${compact ? "h-9!" : "h-10!"} w-full`}>
            {XDC ? "Done" : <Icon path={CHECK_ICON} className="size-6" />}
          </PressDepth>
        ) : (
          <span key="blank" />
        ),
      )}
    </div>
  );
}

// An amount as it is typed: each character keeps its place, counted from
// the left, so a digit added at the end pops in and one deleted fades out.
// interior's streaming-text caret, its blink in CSS (`caret-blink`): what
// is being typed.
function TextCaret() {
  return (
    <span aria-hidden className="relative inline-block h-[0.9em] w-0 justify-self-start">
      <span className="absolute inset-y-0 left-px block w-[3px] animate-[caret-blink_1.06s_linear_infinite] rounded-full bg-current" />
    </span>
  );
}

function Typed({ text }) {
  return (
    <span className="relative inline-flex whitespace-pre">
      <span className="sr-only">{text}</span>
      <AnimatePresence initial={false} mode="popLayout">
        {[...text].map((char, i) => (
          <motion.span
            key={i}
            aria-hidden
            initial={{ opacity: 0, y: "0.3em" }}
            animate={{ opacity: 1, y: 0, transition: SPRING }}
            exit={{ opacity: 0, transition: OUT }}
          >
            {char}
          </motion.span>
        ))}
      </AnimatePresence>
    </span>
  );
}

// How much of a request has arrived: it has an address of its own, so the
// payments received on that address answer it.
function requestPaid(entry, transfers) {
  return transfers
    .filter((t) => t.direction === "INCOMING" && t.counterparty === entry.address)
    .reduce((sum, t) => sum + Number(t.amount), 0);
}

function requestState(entry) {
  const paid = entry.paid ?? 0;
  if (!entry.amount) return paid > 0 ? "Paid" : "Open";
  if (paid >= entry.amount) return "Paid";
  return paid > 0 ? `${formatBtc(paid)} paid` : "Open";
}

// Request: the QR of a request to pay this wallet, and under it one line of
// what it asks, each part its own popup: the amount (any by default) on
// Send's number pad, the message the payer sees, and the courier it names,
// a dropdown. Share (Copy where the device cannot share) and Requests, the
// list of those asked, each open or paid, are text under it. Tapping the QR
// copies, and the link says so.
function RequestPanel({ request, link, requests, inbox = [], price, header, foot, onCreate, onCourier, askable = [], onAsk, onPayAsk, onShown }) {
  // The QR or the requests asked.
  const [page, setPage] = useState(0);
  // The request asked on show, or null for the any-amount one.
  const [shown, setShown] = useState(() => requests.find((entry) => entry.request === readJson(SHOWN_REQUEST_KEY, null)) ?? null);
  useEffect(() => {
    writeJson(SHOWN_REQUEST_KEY, shown?.request ?? null);
    // The app's corner menu asks for what this page shows.
    onShown?.(shown);
  }, [shown]);
  const [courier, setCourierState] = useState(() => wallet.courier());
  const current = shown ? shown.request : request;
  const { copy, status } = useCopyToClipboard();
  // In the mini-app (`XDC`), Share hands the request itself to a chat
  // through the webxdc host: the shortest way to a payer there, and the
  // sandbox has no share sheet (nor a reliable clipboard).
  const share = async () => {
    try {
      if (XDC && globalThis.webxdc?.sendToChat) await globalThis.webxdc.sendToChat({ text: (await commitTyped()) ?? current });
      else await navigator.share({ text: uri });
    } catch {}
  };
  // The share sheet on phones and tablets; Copy on a desktop, whose share
  // sheet is no shorter a way to hand a request over.
  const canShare = XDC ? !!globalThis.webxdc?.sendToChat : !!navigator.share && matchMedia("(pointer: coarse)").matches;
  // The courier the request on show names; one made before couriers could
  // be chosen named the current one.
  const via = (entry) => (entry && "courier" in entry ? entry.courier : courier.current);
  // A new amount or message asks a new request with the other kept; with
  // neither, the any-amount request shows again.
  // One at a time, each replacing the request the one before made, so
  // edits made in quick succession leave one request, not one each.
  const made = useRef(undefined);
  const asking = useRef(Promise.resolve());
  const ask = (amount, memo) => {
    const replaces = made.current === undefined ? shown?.request : made.current;
    const run = asking.current.then(async () => {
      const entry = amount || memo ? await onCreate(amount || null, memo, made.current === undefined ? replaces : made.current) : null;
      made.current = entry?.request ?? null;
      setShown(entry);
      return entry;
    });
    asking.current = run.catch(() => {});
    return run;
  };
  // Mini-app: the amount is typed into the figure over the QR. The QR previews
  // the typed amount at once (re-encoded locally, unsigned); Enter, Share
  // or Ask makes the real request for it. Resolves with that request.
  const typedDiffers = () => TYPED && (amount.sats || 0) !== (shown?.amount || 0);
  const commitTyped = async () => {
    if (!typedDiffers()) return null;
    const entry = await ask(amount.sats, saying ?? shown?.memo ?? "").catch(() => null);
    return entry?.request ?? null;
  };
  const preview = (base) => {
    if (!XDC || !base || !typedDiffers()) return base;
    try {
      return unsigned(withTerms(base, amount.sats || null, (saying ?? shown?.memo) || null));
    } catch {
      return base;
    }
  };
  // The amount asked, in the top section where the balance is elsewhere,
  // ₿ 0 for any amount: tapping it swaps the QR for the number pad, from 0,
  // and tapping it again takes the amount typed and shows the QR of the
  // request for it.
  const [editing, setEditing] = useState(false);
  const amount = useAmount({ price, initial: shown?.amount ?? 0 });
  const toggle = () => {
    if (!editing) {
      amount.set(0);
      setPage(0);
      setEditing(true);
      return;
    }
    setEditing(false);
    if ((amount.sats || 0) === (shown?.amount || 0)) return;
    // Shown at once, while the wallet makes the request for it.
    setTaking(amount.sats);
    ask(amount.sats, saying ?? shown?.memo ?? "")
      .catch(() => {})
      .finally(() => setTaking(null));
  };
  const [taking, setTaking] = useState(null);
  // The message given, likewise shown at once: the request for it waits in
  // the wallet's queue behind the background cycle, seconds on a phone.
  const [saying, setSaying] = useState(null);
  // None while a new amount or message waits for its request: the one on
  // show no longer asks what the page does, so Copy and Share wait too
  // (dimmed only when there is no request at all, not for that moment).
  const uri = taking !== null || saying !== null ? "" : current ? `web+scsv:${current}` : link;
  const asked = TYPED ? amount.sats : editing ? amount.sats : (taking ?? shown?.amount ?? 0);
  // Ask (mini-app): a contact's bot is sent a request for the amount and
  // message on show; the line under the QR says so for a moment.
  const [note, setNote] = useState("");
  const noteTimer = useRef(null);
  // The QR as large as the page leaves room for: its width, less the card's
  // frame, and its height, less the line under it.
  const qrPage = useRef(null);
  // From the last size fitted, so coming back finds that QR already drawn.
  const [qrSize, setQrSize] = useState(() => fittedQr);
  useLayoutEffect(() => {
    // Measured again whenever the QR page comes back.
    const el = qrPage.current;
    if (!el) return;
    const fit = () => {
      const { width, height } = el.getBoundingClientRect();
      // In steps of 8: an animated resize redraws it a few times, not each frame.
      fittedQr = Math.max(QR_SIZE * 0.75, Math.floor(Math.min(width - 22, height - 66, 340) / 8) * 8);
      setQrSize(fittedQr);
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(el);
    return () => observer.disconnect();
  }, [page]);
  // The pad comes in from the right and the QR back from the left; with
  // reduced motion they only fade.
  useTypingKeys(amount.press, commitTyped, TYPED && page === 0 && !editing);
  const turn = useReducedMotion() ? 0 : editing ? 1 : -1;
  // The figure rolls the way it moves (interior's ValueFlash) as it is typed
  // and taken; being typed, it has a blinking caret after it. A large one
  // shrinks to the width of the top section (less the button's padding).
  const figure = useFit(44, (el) => el.closest("button").parentElement, 24);
  const top = (
    <div className={`flex h-full items-center justify-center pb-4 ${XDC ? "px-10" : ""}`}>
      <PressDepth
        depth={0}
        tilt={3}
        onClick={TYPED ? () => amount.set(0) : toggle}
        aria-label={editing ? "Take this amount" : "Change the amount"}
        className="h-auto! flex-col! gap-1! border-0! px-3! py-1!"
      >
        <span ref={figure} className="inline-flex whitespace-nowrap text-[44px]">
          <span ref={amount.scope} className="flex items-center text-[1em] font-semibold leading-none tracking-tight tabular-nums">
            <Swap id={editing && amount.inUsd ? "usd" : "btc"}>
              {editing && amount.inUsd ? (
                <>
                  <Typed text={formatCurrencyCentsInput(amount.amountStr)} />
                  <span className="ml-1 inline-flex">
                    <TextCaret />
                  </span>
                </>
              ) : (
                <>
                  {/* As wide as the arrow's slot on the right, as on Activity, so the digits are centred. */}
                  <span aria-hidden className="w-[calc(1em+0.375rem)] pr-[0.2em] text-right">
                    {SIGN}
                  </span>
                  <ValueFlash
                    value={asked}
                    format={formatDigits}
                    label={`Requested in ${SIGN}`}
                    trailing={editing || (TYPED && page === 0) ? <TextCaret /> : undefined}
                    className="px-0! py-0! text-[1em]! leading-none! font-semibold! tracking-tight"
                  />
                </>
              )}
            </Swap>
          </span>
        </span>
        <span className="h-5 whitespace-nowrap text-[14px] font-normal">
          <Swap id={editing ? "editing" : asked ? "asked" : "any"}>
            {editing
              ? amount.inUsd
                ? formatBtc(amount.sats)
                : formatUsd(amount.sats, price) || (XDC ? "" : "$0.00")
              : asked
                ? formatUsd(asked, price) || ""
                : "Any amount"}
          </Swap>
        </span>
      </PressDepth>
    </div>
  );
  return (
    <>
    {header && createPortal(top, header)}
    {/* Above the tab bar: with the QR, its message, its courier and the
        requests; with the requests, Import and the QR. Nothing while the pad
        is open: the amount is taken or left first. */}
    {foot &&
      createPortal(
        <AnimatePresence initial={false} mode="popLayout">
          {editing ? null : page ? (
            <motion.span key="requests" {...FADE} className="flex w-full items-center justify-between">
              <ImportProof asText />
              <TextAction icon={QR_ICON} onClick={() => setPage(0)}>
                QR
              </TextAction>
            </motion.span>
          ) : (
            <motion.span key="qr" {...FADE} className="flex w-full min-w-0 items-center justify-between gap-1">
              <MessagePart
                value={saying ?? shown?.memo ?? ""}
                onDone={(memo) => {
                  setSaying(memo);
                  return ask(taking ?? shown?.amount ?? null, memo).finally(() => setSaying(null));
                }}
              />
              {XDC ? null : (
                <CourierMenu
                  courier={courier}
                  label={via(shown) ? hostOf(via(shown)) : "No courier"}
                  onPick={(url) => {
                    wallet.setCourier(url);
                    setCourierState(wallet.courier());
                    made.current = undefined;
                    setShown(null);
                    onCourier();
                  }}
                />
              )}
              <TextAction icon={LIST_ICON} onClick={() => setPage(1)}>
                History
              </TextAction>
            </motion.span>
          )}
        </AnimatePresence>,
        foot,
      )}
    <Pager page={page}>
      <div ref={qrPage} className="flex min-h-0 flex-1 flex-col">
      <AnimatePresence initial={false} mode="popLayout" custom={turn}>
        {editing ? (
          <Slide key="pad" dir={turn} className="mt-auto flex flex-col gap-2">
            {price ? (
              <div className="flex justify-end">
                <SegmentedControl
                  label="Currency"
                  options={[
                    { value: "btc", label: SIGN },
                    { value: "usd", label: XDC ? "US$" : "$" },
                  ]}
                  value={amount.inUsd ? "usd" : "btc"}
                  onValueChange={(value) => amount.setCurrency(value === "usd")}
                  className="w-24"
                />
              </div>
            ) : null}
            {TYPED ? null : <Keypad onPress={amount.press} onDone={toggle} />}
          </Slide>
        ) : (
        XDC ? (
        // The mini-app has no scanner on the other side, so no QR: the request
        // reaches a payer by Ask (Contacts, top right) or by Share into a chat.
        <Slide key="qr" dir={turn} className="flex flex-1 flex-col items-center justify-center gap-3 px-4 text-center">
          <p className="text-[13.5px]">Ask a contact from the top right, or share this request into a chat: whoever forwards it to their Shielded Wallet can pay it.</p>
          <PressDepth onClick={() => uri && share()} disabled={!current && !link} className="gap-2">
            <Icon path={SHARE_ICON} className="size-[14px]" />
            Share to a chat
          </PressDepth>
          {note && <p className="text-[13px] font-semibold">{note}</p>}
        </Slide>
        ) : (
        <Slide key="qr" dir={turn} className="flex flex-col items-center gap-2.5">
          {/* Uppercase fits QR's denser alphanumeric mode; bech32m reads either case. */}
          {/* While a new amount or message becomes a request, the placeholder,
              never the request it replaces. */}
          <QrCanvas
            text={taking !== null || saying !== null ? "" : current ? `scsv:${preview(current)}`.toUpperCase() : link}
            onClick={() => uri && copy(uri)}
            label="Copy payment request"
            size={qrSize}
          />
          <div className="flex items-center whitespace-nowrap text-[12.5px]">
            <Swap id={note ? "note" : "actions"} className="flex items-center gap-1">
              {note ? (
                <span className="px-1.5 font-semibold">{note}</span>
              ) : (
                <>
                  {canShare && (current || link) ? (
                    <TextAction icon={status === "copied" ? CHECK_ICON : SHARE_ICON} onClick={() => uri && share()}>
                      {status === "copied" ? "Copied" : "Share"}
                    </TextAction>
                  ) : (
                    <TextAction icon={status === "copied" ? CHECK_ICON : COPY_ICON} onClick={() => uri && copy(uri)} disabled={!current && !link}>
                      {status === "copied" ? "Copied" : "Copy"}
                    </TextAction>
                  )}
                </>
              )}
            </Swap>
          </div>
        </Slide>
        ))}
      </AnimatePresence>
      </div>
        <div className="flex min-h-0 flex-1 flex-col gap-3">
          <RequestList
            requests={requests}
            inbox={inbox}
            onPay={onPayAsk}
            onPick={(entry) => {
              made.current = undefined;
              setShown(entry);
              setPage(0);
            }}
          />
        </div>
    </Pager>
    </>
  );
}

// Two pages, one on show: the second slides in from the right and the first
// back from the left; with reduced motion they only fade.
// Request (mini-app), shaped like Send: the person button at the top right
// picks whom to ask, the pane names them, the amount goes on the pad, and
// the Ask button sends the request to their wallet (a button of its own
// size, not Send's slider: asking spends nothing). Message adds a line to
// the request; History lists requests both ways.
function AskFlow({ price, header, foot, chatContacts, requests, inbox, onAsk, onPayAsk, onDone }) {
  const [contact, setContact] = useState(null);
  const [memo, setMemo] = useState("");
  const [writing, setWriting] = useState(false);
  const [status, setStatus] = useState("");
  const [asking, setAsking] = useState(false);
  const [page, setPage] = useState(0);
  const amount = useAmount({ price });
  useTypingKeys(amount.press, undefined, TYPED && page === 0);
  const reduced = useReducedMotion();
  const side = reduced ? 0 : 1;
  const confirm = () => {
    if (!contact) {
      setStatus("Select a contact");
      return false;
    }
    if (asking) return false;
    setAsking(true);
    onAsk(contact, amount.sats || null, memo || null)
      .then(() => {
        setStatus(`Asked ${contact.name} for ${amount.sats ? formatBtc(amount.sats) : "any amount"}`);
        onDone();
      })
      .catch((e) => setStatus(uiError(e, "Could not ask")))
      .finally(() => setAsking(false));
    return true;
  };
  const top = (
    <Slide key="ask" dir={side} className="absolute inset-0 flex items-start justify-end">
      <PayContact contacts={chatContacts} onPick={setContact} label="Ask a contact" />
    </Slide>
  );
  return (
    <>
      {header && createPortal(<AnimatePresence initial={false} custom={side}>{top}</AnimatePresence>, header)}
      {foot &&
        createPortal(
          <>
            <TextAction icon={MESSAGE_ICON} onClick={() => setWriting(true)}>
              Message
            </TextAction>
            <TextAction icon={LIST_ICON} onClick={() => setPage((p) => (p ? 0 : 1))}>
              {page ? "Back" : "History"}
            </TextAction>
          </>,
          foot,
        )}
      <Pager page={page}>
        <div className="flex min-h-0 flex-1 flex-col justify-end">
          <div className="flex min-h-0 flex-1 flex-col justify-center overflow-hidden">
            {contact ? (
              <div className="flex max-w-full flex-col items-start gap-0.5 text-[13px]">
                <span className="font-medium">{contact.name}</span>
                {memo && <span className="max-w-full truncate">“{memo}”</span>}
              </div>
            ) : (
              <p className="text-[13px]">{status || "Pick a contact at the top right to ask them."}</p>
            )}
          </div>
          <AmountLine amount={amount} price={price} sub={<span className="truncate">{amount.sats ? "" : "Any amount"}</span>} />
          {TYPED ? null : <Keypad onPress={amount.press} />}
          <div className="mt-2 flex justify-end">
            <PressDepth onClick={confirm} disabled={asking} className="h-11! px-6! text-[15px]!">
              {asking ? "Asking…" : contact ? `Ask ${contact.name}` : "Ask"}
            </PressDepth>
          </div>
        </div>
        <div className="flex min-h-0 flex-1 flex-col gap-3">
          <RequestList requests={requests} inbox={inbox} onPay={onPayAsk} onPick={() => setPage(0)} />
        </div>
      </Pager>
      <Modal
        open={writing}
        onClose={() => setWriting(false)}
        title="Message"
        description="A line that goes with the request."
        footer={<PressDepth onClick={() => setWriting(false)}>Done</PressDepth>}
      >
        <FloatingLabelInput label="Message" value={memo} onChange={setMemo} maxLength={80} autoComplete="off" />
      </Modal>
    </>
  );
}

function Pager({ page, children }) {
  const dir = useReducedMotion() ? 0 : page ? 1 : -1;
  return (
    <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
      <AnimatePresence initial={false} mode="popLayout" custom={dir}>
        <Slide key={page} dir={dir} className="relative flex min-h-0 flex-1 flex-col">
          {children[page]}
        </Slide>
      </AnimatePresence>
    </div>
  );
}

// An action as text with its icon.
function TextAction({ icon, onClick, disabled, children, label }) {
  return (
    <PressDepth depth={0} onClick={onClick} disabled={disabled} aria-label={label} wrapperClassName="shrink-0" className={TEXT_ACTION}>
      <Swap id={icon}>
        <Icon path={icon} className="size-[14px]" />
      </Swap>
      <Swap id={String(children)}>{children}</Swap>
    </PressDepth>
  );
}

// A part under the request QR is a small PressDepth with a caret, so it
// reads as something to change.
// A part's trigger: a text action with its icon, its text giving way first.
function PartAction({ icon, label, id, text }) {
  return (
    <PressDepth depth={0} aria-label={label} wrapperClassName="min-w-0 max-w-full" className={`${TEXT_ACTION} min-w-0 max-w-full`}>
      <Icon path={icon} className="size-[14px] shrink-0" />
      <Swap id={id} className="min-w-0 max-w-full">
        <span className="min-w-0 truncate">{text}</span>
      </Swap>
    </PressDepth>
  );
}

// A part of the request above the tab bar, a text action with its icon,
// that opens its popover upward: the same Popover as the courier's. Closing
// it, by a tap beside it, the part again or Escape, takes what it holds
// (`onClose`).
function LinePart({ label, icon, text, id, open, onOpen, onClose, className = "", initialFocus, children }) {
  return (
    <Popover
      initialFocus={initialFocus}
      label={label}
      open={open}
      onOpenChange={(next) => (next ? onOpen() : onClose())}
      side="top"
      align="start"
      triggerClassName={className}
      className="w-[300px] p-2.5!"
      trigger={<PartAction icon={icon} label={label} id={id} text={text} />}
    >
      {children}
    </Popover>
  );
}

// The message the payer sees with the request; Enter closes it too.
// Opening it focuses the field, keyboard and all: iOS raises the keyboard
// only for a focus within the tap, so the popover is rendered at once
// (flushSync) and its field focused in the same tap, the field the popover
// then keeps the focus on (`initialFocus`).
function MessagePart({ value, onDone }) {
  const [open, setOpen] = useState(false);
  const [memo, setMemo] = useState(value);
  const input = useRef(null);
  const shut = useRef(false);
  // Once per opening, whichever way it closes; the field's own text, which
  // holds a word iOS was still predicting when its keyboard closed.
  const close = () => {
    if (shut.current) return;
    shut.current = true;
    setOpen(false);
    const text = (input.current?.value ?? memo).trim();
    if (text !== value) onDone(text).catch(() => {});
  };
  return (
    <LinePart
      label="Message"
      icon={MESSAGE_ICON}
      id={value || "none"}
      text={value ? `“${value}”` : "Message"}
      className="min-w-0 max-w-[40%]"
      initialFocus={input}
      open={open}
      onOpen={() => {
        shut.current = false;
        flushSync(() => {
          setMemo(value);
          setOpen(true);
        });
        input.current?.focus({ preventScroll: true });
      }}
      onClose={close}
    >
      {/* The keyboard's Done (iOS's check) takes the focus away to nothing: that closes it too,
          unlike leaving the page (another app, a call), which takes the page's focus with it. */}
      <form
        onSubmit={(event) => {
          event.preventDefault();
          close();
        }}
        onBlur={(event) => {
          if (!event.relatedTarget && document.hasFocus()) close();
        }}
        className="flex flex-col gap-1.5"
      >
        <FloatingLabelInput label="Message" value={memo} onChange={setMemo} maxLength={60} autoComplete="off" inputRef={input} />
      </form>
    </LinePart>
  );
}

// Which courier this wallet's requests name, as a dropdown under the QR:
// this network's, any other added here, or none, when each payer hands the
// proof over as a file, for Import. Add a courier checks that it answers
// before it is taken.
function CourierMenu({ courier, label, onPick }) {
  const [open, setOpen] = useState(false);
  const [adding, setAdding] = useState(false);
  const [url, setUrl] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const pick = async (choice) => {
    setBusy(true);
    setError("");
    try {
      if (choice && choice !== courier.standard) await wallet.checkCourier(choice);
      await onPick(choice);
      setOpen(false);
      setAdding(false);
      setUrl("");
    } catch (e) {
      // A fetch that never got an answer is a TypeError, or timed out.
      setError(e instanceof TypeError || e?.name === "TimeoutError" ? "That courier did not answer" : uiError(e, "That courier did not answer"));
    }
    setBusy(false);
  };
  const others = courier.known.filter((c) => c !== courier.standard);
  const Option = ({ value, title }) => (
    <PressDepth onClick={() => pick(value)} disabled={busy} wrapperClassName="w-full" className="h-auto! w-full justify-start! py-2! text-left">
      <span className="flex w-full items-center justify-between gap-2">
        <span className="truncate text-[13.5px] font-medium">{title}</span>
        {courier.current === value && <Icon path={CHECK_ICON} className="size-[15px] shrink-0" />}
      </span>
    </PressDepth>
  );
  return (
    <Popover
      label="Courier for your requests"
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (!next) {
          setAdding(false);
          setError("");
        }
      }}
      side="top"
      align="center"
      triggerClassName="min-w-0 max-w-[40%]"
      className="w-[270px] p-2!"
      trigger={
        // A long host gives way, so History stays in view.
        <PartAction icon={COURIER_ICON} label={`Courier: ${label}`} id={label} text={label} />
      }
    >
      <div className="flex flex-col gap-1.5">
        {courier.standard && <Option value={courier.standard} title={hostOf(courier.standard)} />}
        {others.map((c) => (
          <Option key={c} value={c} title={hostOf(c)} />
        ))}
        <Option value={null} title="No courier" />
        <AnimatePresence initial={false} mode="popLayout">
          {adding ? (
            <motion.form
              key="add"
              {...FADE}
              onSubmit={(event) => {
                event.preventDefault();
                if (url.trim()) pick(url.trim());
              }}
              className="flex items-start gap-1.5"
            >
              <FloatingLabelInput
                label="Courier URL"
                value={url}
                onChange={(value) => {
                  setUrl(value);
                  setError("");
                }}
                type="url"
                autoComplete="off"
                hint={error}
                invalid={!!error}
                className="min-w-0 flex-1"
              />
              <div className="pt-[20px]">
                <PressDepth type="submit" disabled={busy || !url.trim()}>
                  Add
                </PressDepth>
              </div>
            </motion.form>
          ) : (
            <motion.div key="more" {...FADE} className="grid">
              <PressDepth onClick={() => setAdding(true)} className="w-full">
                <Icon path={ADD_ICON} className="size-[14px]" />
                Add a courier
              </PressDepth>
            </motion.div>
          )}
        </AnimatePresence>
      </div>
    </Popover>
  );
}

function hostOf(url) {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

// The requests asked with an amount, newest first; tapping one shows its QR.
// Request's history: the requests this wallet issued or sent a contact
// (a tap shows one again), and in the mini-app the ones other wallets sent
// it, with Pay; both by time, newest first.
function RequestList({ requests, inbox = [], onPick, onPay }) {
  const at = (e) => Date.parse(e.created) || 0;
  const rows = [...requests.map((e) => ({ out: e, created: e.created })), ...inbox.map((e) => ({ ask: e, created: e.created }))].sort((a, b) => at(b) - at(a));
  return (
    <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
      {rows.length ? (
        <ul className="relative">
          <AnimatePresence initial={false} mode="popLayout">
            {rows.map(({ out: entry, ask }) =>
              ask ? (
                <motion.li key={`ask-${ask.id}`} layout="position" {...FADE} transition={SPRING} className="flex items-start justify-between gap-3 border-b border-black px-3.5 py-3 dark:border-white">
                  <div className="min-w-0">
                    <div className="text-[14px] font-medium">{`${ask.untrusted ? "Unverified: " : ""}From ${ask.from || "someone"}`}</div>
                    <div className="text-[13px] tabular-nums">{ask.amount ? formatBtc(ask.amount) : "Any amount"}</div>
                    {ask.memo && <div className="truncate text-[12px]">{ask.memo}</div>}
                    <div className="text-[12px]">{ask.created ? timeAgo(ask.created) : ""}</div>
                  </div>
                  {!ask.untrusted && (
                    <PressDepth onClick={() => onPay?.(ask)} className="h-8! shrink-0">
                      Pay
                    </PressDepth>
                  )}
                </motion.li>
              ) : (
                <motion.li key={entry.request} layout="position" {...FADE} transition={SPRING} className="border-b border-black dark:border-white">
                  <PressDepth
                    depth={0}
                    tilt={2}
                    onClick={() => onPick(entry)}
                    wrapperClassName="w-full"
                    className="h-auto! w-full items-start! justify-between! gap-3! rounded-none! border-0! px-3.5! py-3! text-left font-normal!"
                  >
                    <div className="min-w-0">
                      <div className="text-[14px] font-medium tabular-nums">{entry.to ? `To ${entry.to}: ` : ""}{entry.amount ? formatBtc(entry.amount) : "Any amount"}</div>
                      {entry.memo && <div className="truncate text-[12px]">{entry.memo}</div>}
                      <div className="text-[12px]">{timeAgo(entry.created)}</div>
                    </div>
                    <div className="shrink-0 text-[13px] font-medium">
                      <Swap id={requestState(entry)}>{requestState(entry)}</Swap>
                    </div>
                  </PressDepth>
                </motion.li>
              ),
            )}
          </AnimatePresence>
        </ul>
      ) : (
        <p className="py-10 text-center text-[13px]">No requests yet</p>
      )}
    </div>
  );
}

// The sender's side of onboarding: the QR carries a secret made here, so it
// shows at once, and the friend's request comes back through the courier.
function InviteQr({ onBack, onReceiverReady }) {
  const copier = useCopyToClipboard();
  const [link, setLink] = useState("");
  const [status, setStatus] = useState("");
  const ready = useRef(onReceiverReady);
  ready.current = onReceiverReady;

  useLayoutEffect(() => {
    const secret = randomToken(18);
    setLink(`${location.origin}/?invite#${encodeURIComponent(secret)}`);
    setStatus("");
    const stop = new AbortController();
    rendezvous.watch(
      secret,
      "payer",
      (msg) => {
        if (msg.type !== "request") return;
        stop.abort();
        ready.current(msg.request, secret);
      },
      stop.signal,
      (e) => setStatus(uiError(e, "Could not reach the courier")),
    );
    return () => stop.abort();
  }, []);

  return (
    <div className="flex flex-col items-center gap-3">
      <QrCanvas text={link} onClick={() => copier.copy(link)} label="Copy invite link" size={fittedQr} />
      {status && <p className="text-center text-[12.5px] text-black dark:text-white">{status}</p>}
      <div className="flex gap-2">
        <PressDepth onClick={onBack}>Back</PressDepth>
        <CopyPress value={link} label="Copy link" disabled={!link} copier={copier} />
        {link && <ShareButton data={{ url: link }} onError={setStatus} />}
      </div>
    </div>
  );
}

// The receiver's side of onboarding, opened from the sender's QR: the wallet
// screen shows at once while the wallet is made behind it, and its request
// goes back to the sender through the courier. Returns the banner text, or
// null.
function useInvite() {
  const [notice, setNotice] = useState(invite ? { title: "Someone is sending you coins" } : null);

  useEffect(() => {
    if (!invite) return;
    history.replaceState(null, "", location.pathname);
    const stop = new AbortController();
    (async () => {
      try {
        if (freshInvite) {
          const making = wallet.createWallet();
          making.then(invited.resolve, invited.reject);
          await making;
        } else {
          await opened;
        }
        const invoice = wallet.takeIssuedRequest() ?? (await wallet.createLightningInvoice()).encoded_invoice;
        await rendezvous.post(invite.secret, "payer", { type: "request", request: invoice });
      } catch (e) {
        setNotice({ title: "Onboarding failed", description: uiError(e, "Could not reach the sender") });
        return;
      }
      rendezvous.watch(
        invite.secret,
        "payee",
        (msg) => {
          if (msg.type !== "paid") return;
          stop.abort();
          // Sent, not yet credited: the coin lands once the payment confirms
          // and this wallet next pulls its courier.
          setNotice({ title: "Payment sent" });
        },
        stop.signal,
      );
    })();
    return () => stop.abort();
  }, []);

  return [notice, setNotice];
}

// What the host does with a message an app sends: a phone drafts it into
// Saved Messages, where it is sent with a tap; a computer asks which chat.
const SAVED_NOTE = "If it waits as a draft, tap send; on a computer, pick the chat in the main Delta Chat window.";

// The wallet's 12 words, read from its keyfile, in the same grid, and the
// wallet file: the words alone do not restore a balance yet (it lives in
// the file), and this browser's storage can be cleared.
// The words stay in the grid while the modal closes, so it does not
// collapse as it fades.
// `intro`: a wallet just made shows its words unasked, once, to be copied
// and kept somewhere safe before anything else; `onIntroDone` when closed.
function BackupWords({ intro = false, onIntroDone, onRestore, compact = false, onHint }) {
  const [words, setWords] = useState(null);
  const [open, setOpen] = useState(false);
  // Focus starts on the words, not on × with a ring around it.
  const shown = useRef(null);
  const show = async () => {
    await opened;
    setWords((await wallet.storedMnemonic()).split(" "));
    setOpen(true);
  };
  useEffect(() => {
    if (intro) show().catch(() => onIntroDone?.());
  }, [intro]);
  const close = () => {
    setOpen(false);
    if (intro) onIntroDone?.();
  };
  const [note, setNote] = useState("");
  const say = (promise, done) =>
    promise.then(
      () => setNote(done),
      (e) => setNote(uiError(e, "That did not work")),
    );
  // Inside a chat the sandbox has no working clipboard (the call succeeds
  // and copies nothing), so the words go out through the host instead, to
  // Saved Messages: a phone drafts them there, a computer asks which chat.
  const sendWords = () =>
    say(
      globalThis.webxdc.sendToChat({ text: `Shielded Wallet backup words. Keep them to yourself: anyone with them can spend.\n\n${words.join(" ")}` }),
      `The words are in Saved Messages. ${SAVED_NOTE}`,
    );
  // Bridge variant: the backup is a file encrypted under the words that the
  // host sends to Saved Messages the same way, and Restore picks it back
  // from there with the words.
  const [restoring, setRestoring] = useState(false);
  // Telegram: Delete wallet, behind a hold.
  const [deleting, setDeleting] = useState(false);
  return (
    <>
      <BackupWordsButton onClick={show} compact={compact} onAbort={onHint} />
      {TG && (
        <Modal
          open={deleting}
          onClose={() => setDeleting(false)}
          title="Delete this wallet?"
          description={
            wallet.walletDisplaced?.()
              ? "Your account's wallet is another one now, so this one goes from this device only, with its contacts and history. Its coins go with it for good: the 12 words alone don't hold the balance."
              : "It goes from this device and from Telegram's cloud, with its contacts and history. Its coins go with it for good: the 12 words alone don't hold the balance. Another device where you opened it is told, and offers to remove it there too."
          }
          footer={
            <>
              <PressDepth onClick={() => setDeleting(false)}>Cancel</PressDepth>
              <HoldToConfirm onConfirm={() => void wallet.deleteWallet().catch((e) => setNote(uiError(e, "Could not delete the wallet")))} duration={2000} confirmLabel="Deleting…">
                Hold to delete
              </HoldToConfirm>
            </>
          }
        >
          {note && <p className="text-[13px] text-red-600 dark:text-red-400">{note}</p>}
        </Modal>
      )}
      <Modal
        open={open}
        onClose={close}
        initialFocusRef={shown}
        title={intro ? "Save your 12 words" : "Your 12 backup words"}
        description={
          TG
            ? "They open this wallet on any device of your Telegram account: Telegram's cloud keeps a copy of it, encrypted under them. Write them down and keep them to yourself: anyone with them can spend from it."
            : intro
            ? XDC
              ? "They are the only way back into this wallet. Write them down, or send them to your Saved Messages, and keep them to yourself: anyone with them can spend from it. Backup shows them again any time."
              : "They are the only way back into this wallet. Copy them now and keep them somewhere safe. Anyone with them can spend from it. Backup shows them again any time."
            : BRIDGE
              ? "Save wallet backup sends the wallet, encrypted under these words, to your Saved Messages, where Restore from backup picks it up with the words. The words alone don't restore the balance. Anyone with the file and the words can spend it."
              : "Save the wallet file too: the words alone don't restore the balance. Anyone with either can spend it."
        }
        footer={
          intro ? (
            <>
              {XDC && !TG && globalThis.webxdc?.sendToChat ? (
                <PressDepth onClick={sendWords} disabled={!words}>
                  Send to Saved Messages
                </PressDepth>
              ) : (
                <CopyPress value={words?.join(" ") ?? ""} label="Copy words" disabled={!words} />
              )}
              <PressDepth onClick={close}>I saved them</PressDepth>
            </>
          ) : TG ? (
            <>
              <PressDepth
                onClick={() => {
                  // The words leave the screen first.
                  close();
                  setDeleting(true);
                }}
              >
                Delete wallet
              </PressDepth>
              <PressDepth onClick={close}>Done</PressDepth>
            </>
          ) : BRIDGE ? (
            <>
              <PressDepth onClick={() => say(wallet.saveBackup(), `The backup is in Saved Messages. ${SAVED_NOTE}`)}>Save wallet backup</PressDepth>
              <PressDepth onClick={() => setRestoring(true)}>Restore from backup</PressDepth>
            </>
          ) : (
            <>
              <PressDepth onClick={() => wallet.saveKeyfile().catch(() => {})}>Save wallet file</PressDepth>
              <PressDepth onClick={close}>Done</PressDepth>
            </>
          )
        }
      >
        <div ref={shown} tabIndex={-1} className="outline-none">
          {words && <MnemonicInput words={words} onChange={() => {}} readOnly />}
          {note && <p className="pt-3 text-[13px]">{note}</p>}
        </div>
      </Modal>
      {BRIDGE && !TG && (
        <RestoreBackup
          open={restoring}
          onClose={() => setRestoring(false)}
          onRestore={onRestore}
          onRestored={() => {
            setRestoring(false);
            setOpen(false);
          }}
        />
      )}
    </>
  );
}

// Restore (bridge variant): the words of the backup, then the file is
// picked from Saved Messages and opened with them; the restored wallet
// replaces this one in place (`onRestore`), with no page reload, which a
// chat's app sandbox may not come back from.
function RestoreBackup({ open, onClose, onRestore, onRestored }) {
  const [words, setWords] = useState(() => Array.from({ length: WORD_COUNT }, () => ""));
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const restore = async () => {
    setBusy(true);
    setError("");
    try {
      await onRestore(words.join(" "));
      onRestored();
    } catch (e) {
      setError(uiError(e, "Could not restore"));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal
      open={open}
      onClose={onClose}
      title="Restore a backup"
      description="Enter the backup's 12 words, then pick the backup file. First save it out of your Saved Messages (open the file there and save it), so the picker can find it. The wallet in this app is replaced."
      footer={
        <>
          <PressDepth onClick={restore} disabled={busy}>
            Restore
          </PressDepth>
          <PressDepth onClick={onClose}>Cancel</PressDepth>
        </>
      }
    >
      <MnemonicInput words={words} onChange={setWords} />
      {error && <p className="pt-3 text-[13px] text-red-600 dark:text-red-400">{error}</p>}
    </Modal>
  );
}

// A queued payment's row button: a menu to send it again or remove it, so a
// stray tap does neither. While the last payment is landing the wallet
// cannot sign another, so Send is greyed and says why.
function QueuedButton({ landing, onResend, onRemove }) {
  const [open, setOpen] = useState(false);
  const choose = (action) => () => {
    setOpen(false);
    action();
  };
  return (
    <Popover
      label="Queued payment"
      open={open}
      onOpenChange={setOpen}
      side="left"
      className="p-2!"
      trigger={
        <PressDepth aria-label="Queued payment" className="h-8! w-8! px-0!">
          <Icon path={RESEND_ICON} className="size-[14px]" />
        </PressDepth>
      }
    >
      <div className="flex gap-2">
        <span className={`inline-flex ${landing ? "opacity-40" : ""}`}>
          <PressDepth onClick={choose(onResend)} disabled={landing} className="whitespace-nowrap">
            <Icon path={RESEND_ICON} className="size-[14px]" />
            Send
          </PressDepth>
        </span>
        <PressDepth onClick={choose(onRemove)} className="whitespace-nowrap">
          <Icon path={DELETE_ICON} className="size-[14px]" />
          Remove
        </PressDepth>
      </div>
      {landing && <p className="mt-2 w-0 min-w-full text-[12px] leading-snug">The last payment is still landing</p>}
    </Popover>
  );
}

// A row's label, which names its counterparty: tapping it gives the address
// a name, and a payee whose request is remembered can be paid again from here.
function ContactLabel({ tx, contacts, onName, onPay }) {
  const contact = contacts[tx.counterparty] ?? {};
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const label = historyLabel(tx, contacts);
  const save = () => {
    onName(tx.counterparty, { name: name.trim() || undefined });
    setOpen(false);
  };
  return (
    <Popover
      label={tx.direction === "INCOMING" ? "Name who you gave this address" : "Name this payee"}
      open={open}
      onOpenChange={(next) => {
        if (next) setName(contact.name ?? "");
        setOpen(next);
      }}
      side="bottom"
      align="start"
      // Below the row's other lines (its description and time), not over them.
      offset={8 + 18 * (historyDescription(tx) ? 2 : 1)}
      className="w-[248px] p-2.5!"
      trigger={
        <PressDepth depth={0} className="h-auto! justify-start! border-0! px-0! text-[14px]!">
          <Swap id={label}>{label}</Swap>
        </PressDepth>
      }
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          save();
        }}
        className="flex flex-col gap-2"
      >
        <FloatingLabelInput
          label={tx.direction === "INCOMING" ? "Who you gave this address" : "Name"}
          value={name}
          onChange={setName}
          maxLength={40}
          autoComplete="off"
        />
        <div className="flex gap-2">
          <PressDepth type="submit">Save</PressDepth>
          {!XDC && tx.direction === "OUTGOING" && tx.nullifier && (
            <PressDepth onClick={() => location.assign(`/explorer#${tx.nullifier}`)} aria-label="This payment's sigil in the explorer">
              Sigil
            </PressDepth>
          )}
          {tx.direction === "OUTGOING" && contact.request && (
            <PressDepth
              onClick={() => {
                setOpen(false);
                onPay(contact.request);
              }}
              className="whitespace-nowrap"
            >
              Pay again
            </PressDepth>
          )}
        </div>
      </form>
    </Popover>
  );
}

// Queued payments first, newest first, then the wallet's history.
// Activity (and Send's own list of sends): payments sent and received,
// queued ones first, and in the mini-app also what was asked, each way:
// a request another wallet sent this one (`inbox`), with Pay and Decline
// on its row, and a request this wallet issued or sent a contact
// (`requests`), with how much of it was paid. All by time, newest first.
function History({ transfers, queued = [], requests = [], inbox = [], price, contacts, onName, onPay, onResend, onRemove, onPayAsk, onDecline }) {
  const waiting = [...queued].reverse().map((q) => ({
    id: q.id,
    direction: "OUTGOING",
    amount: q.amount,
    status: "QUEUED",
    created: q.created,
    queued: q,
  }));
  const asks = inbox.map((e) => ({ id: `ask-${e.id}`, kind: "ask", ask: e, amount: e.amount, created: e.created }));
  const asked = requests.map((e) => ({ id: `req-${e.request}`, kind: "request", req: e, amount: e.amount, created: e.created }));
  const at = (row) => Date.parse(row.created) || 0;
  const rows = [...waiting, ...[...transfers, ...asks, ...asked].sort((a, b) => at(b) - at(a))];
  const landing = transfers.some((t) => t.direction === "OUTGOING" && t.status === "PENDING");
  return (
    <section>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {rows.map((tx) => {
            if (tx.kind) return <RequestRow key={tx.id} row={tx} price={price} onPay={onPayAsk} onDecline={onDecline} />;
            const incoming = tx.direction === "INCOMING";
            const desc = historyDescription(tx);
            return (
              <motion.li
                key={tx.id}
                layout="position"
                initial={{ opacity: 0, y: -6 }}
                animate={{ opacity: 1, y: 0, transition: IN }}
                exit={FADE.exit}
                transition={SPRING}
                className="flex items-start justify-between gap-3 border-b border-black px-3.5 py-3 dark:border-white"
              >
                <div className="min-w-0">
                  <div className="text-[14px] font-medium">
                    {/* The mini-app names rows itself, from the addresses it
                        handed out and the requests it paid; the browser
                        wallet's popup names an address by hand. */}
                    {tx.counterparty && !XDC ? (
                      <ContactLabel tx={tx} contacts={contacts} onName={onName} onPay={onPay} />
                    ) : (
                      <Swap id={historyLabel(tx, contacts)}>{historyLabel(tx, contacts)}</Swap>
                    )}
                  </div>
                  {desc && <div className="truncate text-[12px] text-black dark:text-white">{desc}</div>}
                  <div className="text-[12px] text-black dark:text-white">{tx.created ? timeAgo(tx.created) : ""}</div>
                </div>
                <div className="flex shrink-0 items-center gap-3">
                  {/* Only the payer hands a proof on. */}
                  {tx.queued ? (
                    <QueuedButton landing={landing} onResend={() => onResend(tx.queued)} onRemove={() => onRemove(tx.queued)} />
                  ) : (
                    !incoming && <ProofButton id={tx.id} ready={tx.status === "COMPLETED"} handOver={tx.courier === null} />
                  )}
                  <div className="text-right tabular-nums">
                    <div className={`text-[14px] font-medium ${tx.queued ? "" : incoming ? "text-green-700 dark:text-[#4caf50]" : "text-red-600 dark:text-[#f44336]"}`}>
                      {incoming ? "+" : "-"}
                      {formatBtc(tx.amount)}
                    </div>
                    <div className="text-[12px] text-black dark:text-white">{formatUsd(tx.amount, price)}</div>
                  </div>
                </div>
              </motion.li>
            );
          })}
        </AnimatePresence>
      </ul>
    </section>
  );
}

// A request's row in Activity: one that came in (`ask`), with Pay and
// Decline, or one that went out (`request`), with its state.
function RequestRow({ row, price, onPay, onDecline }) {
  const ask = row.ask;
  const req = row.req;
  const label = ask ? `${ask.untrusted ? "Unverified: " : ""}${ask.from || "Someone"} asks` : req.to ? `Asked ${req.to}` : "Requested";
  const memo = ask ? [ask.memo, ask.untrusted ? "Not signed by a contact you know" : ""].filter(Boolean).join(" · ") : req.memo || "";
  return (
    <motion.li
      layout="position"
      initial={{ opacity: 0, y: -6 }}
      animate={{ opacity: 1, y: 0, transition: IN }}
      exit={FADE.exit}
      transition={SPRING}
      className="flex items-start justify-between gap-3 border-b border-black px-3.5 py-3 dark:border-white"
    >
      <div className="min-w-0">
        <div className="text-[14px] font-medium">{label}</div>
        {memo && <div className="truncate text-[12px] text-black dark:text-white">{memo}</div>}
        <div className="text-[12px] text-black dark:text-white">{row.created ? timeAgo(row.created) : ""}</div>
      </div>
      <div className="flex shrink-0 items-center gap-2">
        {ask && !ask.untrusted && (
          <PressDepth onClick={() => onPay?.(ask)} className="h-8!">
            Pay
          </PressDepth>
        )}
        {ask && (
          <PressDepth aria-label="Decline" onClick={() => onDecline?.(ask)} className="h-8! w-8! px-0!">
            <Icon path={CLOSE_ICON} className="size-[12px]" />
          </PressDepth>
        )}
        <div className="text-right tabular-nums">
          <div className="text-[14px] font-medium">{row.amount ? formatBtc(row.amount) : "Any amount"}</div>
          <div className="text-[12px] text-black dark:text-white">{req ? requestState(req) : formatUsd(row.amount, price)}</div>
        </div>
      </div>
    </motion.li>
  );
}

// Whether this chat's wallet is at work on another device (mini-app):
// read from the update stream as it replays, so the first screen can leave
// Create out.
function useWalletElsewhere() {
  const [elsewhere, setElsewhere] = useState(() => !!wallet.walletElsewhere?.());
  useEffect(() => wallet.onWalletElsewhere?.(() => setElsewhere(!!wallet.walletElsewhere?.())), []);
  return elsewhere;
}

// Whether this chat's wallet is in its stream and not on this device
// (mini-app): the first screen asks for the 12 words instead of Create.
function useWalletSynced() {
  const [synced, setSynced] = useState(() => !!wallet.walletSynced?.());
  useEffect(() => wallet.onWalletSynced?.(() => setSynced(!!wallet.walletSynced?.())), []);
  return synced;
}

// Which part this device plays for a wallet on several devices (mini-app):
// `follower` while another device holds it, `claiming` while this one takes
// it over, `displaced` (Telegram) when the account has another wallet or
// deleted this one elsewhere.
function useSyncMode() {
  const [mode, setMode] = useState(() => wallet.walletSyncMode?.() ?? "active");
  useEffect(() => wallet.subscribeEvents((e) => e.type === "sync_mode" && setMode(e.mode)), []);
  return mode;
}

// Telegram: a wallet that is not the account's any more (another wallet
// holds it, or this one was deleted on another device): it stepped aside,
// and offers to go from this device (and, for another wallet, Use here).
function DisplacedActions({ why }) {
  const [removing, setRemoving] = useState(false);
  const [note, setNote] = useState("");
  return (
    <>
      <span className="flex flex-wrap gap-1.5">
        {why === "other" && <PressDepth onClick={() => wallet.useWalletHere().catch(() => {})}>Use here</PressDepth>}
        <PressDepth onClick={() => setRemoving(true)}>Remove from this device</PressDepth>
      </span>
      <Modal
        open={removing}
        onClose={() => setRemoving(false)}
        title="Remove this wallet from this device?"
        description={
          why === "deleted"
            ? "It was deleted on another device, so it goes from here too. Your account's cloud and its other wallet stay as they are."
            : "It goes from this device only; your account's wallet in Telegram's cloud stays as it is. Its coins go with it for good: the 12 words alone don't hold the balance (Use here keeps it instead). Its contacts are told it is gone."
        }
        footer={
          <>
            <PressDepth onClick={() => setRemoving(false)}>Cancel</PressDepth>
            <HoldToConfirm onConfirm={() => void wallet.deleteWallet().catch((e) => setNote(uiError(e, "Could not remove the wallet")))} duration={2000} confirmLabel="Removing…">
              Hold to remove
            </HoldToConfirm>
          </>
        }
      >
        {note && <p className="text-[13px] text-red-600 dark:text-red-400">{note}</p>}
      </Modal>
    </>
  );
}

// Whether the wallet's last copy was too large for an update (mini-app):
// the chat's copy is behind until the wallet shrinks, and a backup file is
// then the only way to move it.
function useSyncTooLarge() {
  const [tooLarge, setTooLarge] = useState(false);
  useEffect(() => wallet.subscribeEvents((e) => e.type === "sync_too_large" && setTooLarge(true)), []);
  return [tooLarge, setTooLarge];
}

function App() {
  const [screen, setScreen] = useState(initialScreen);
  const walletElsewhere = useWalletElsewhere();
  const walletSynced = useWalletSynced();
  const syncMode = useSyncMode();
  const [syncTooLarge, setSyncTooLarge] = useSyncTooLarge();
  // A wallet made just now shows its 12 words first (a tap on the
  // prerendered Create too).
  const [firstWords, setFirstWords] = useState(earlyCreate);
  const [loginError, setLoginError] = useState("");
  const [balance, setBalance] = useState(cache.balance ?? null);
  const [transfers, setTransfers] = useState(cache.transfers ?? []);
  // Bridge variant: how far the last backup is behind (`{ never, behind }`),
  // and the word after a backup saved from the Activity banner.
  const [backupAge, setBackupAge] = useState(null);
  const [backupNote, setBackupNote] = useState("");
  // The mini-app has no network for the price: no fiat line, no toggle.
  const [price, setPrice] = useState(XDC ? 0 : (cache.price ?? 0));
  // `dir` is the side the pane comes in from: 1 from the right, -1 from the left.
  const [{ tab, dir }, setView] = useState({ tab: "activity", dir: 1 });
  // Reduced motion: panes only fade.
  const shift = useReducedMotion() ? 0 : dir;
  const [sendStart, setSendStart] = useState({ address: "", room: null, key: 0 });
  const [queued, setQueued] = useState(() => readJson(QUEUED_KEY, []));
  const updateQueued = (change) =>
    setQueued((list) => {
      const next = change(list);
      writeJson(QUEUED_KEY, next);
      return next;
    });
  const [request, setRequest] = useState("");
  // The request Request's page shows (its amount and message), for the
  // corner menu's Ask there; null for the any-amount one.
  const [shownRequest, setShownRequest] = useState(null);
  // A payment came in since the request was taken: it may have paid it.
  const requestUsed = useRef(false);
  const [requestLink, setRequestLink] = useState("");
  // The top section above the tab bar, where Send puts its payment request field.
  const [sendTop, setSendTop] = useState(null);
  // Request's top section: the amount it asks, which Request puts there.
  const [requestTop, setRequestTop] = useState(null);
  // Request's foot above the tab bar: its import and history, which Request puts there.
  const [requestFoot, setRequestFoot] = useState(null);
  // Send's foot in the mini-app: its History, which Send puts there.
  const [sendFoot, setSendFoot] = useState(null);
  const [failure, setFailure] = useState(null);
  const [inviteNotice, setInviteNotice] = useInvite();
  const [contacts, updateContact] = useContacts();
  const [requests, setRequests] = useState(() => readJson(REQUESTS_KEY, []));
  useStoredBy(REQUESTS_KEY, setRequests, []);
  useStoredBy(QUEUED_KEY, setQueued, []);
  const updateRequests = (change) =>
    setRequests((list) => {
      const next = change(list);
      writeJson(REQUESTS_KEY, next);
      return next;
    });
  // What each request has received, kept with it: the history the wallet
  // hands out is the latest twenty transfers, and a request stays paid.
  useEffect(() => {
    updateRequests((list) => {
      const paid = list.map((entry) => Math.max(entry.paid ?? 0, requestPaid(entry, transfers)));
      return paid.every((p, i) => p === (list[i].paid ?? 0)) ? list : list.map((entry, i) => ({ ...entry, paid: paid[i] }));
    });
  }, [transfers]);
  // An ask sent to a contact (mini-app): their wallet gets the request, and
  // it is kept as one of this wallet's requests, paid as payments to its
  // address arrive.
  const askContact = async (contact, amount, memo) => {
    const request = await wallet.requestFrom(contact.id, amount || null, memo || null);
    const { address } = await wallet.parseRequest(request);
    const entry = { request, address, amount: amount || null, memo: memo || null, to: contact.name, created: new Date().toISOString(), paid: 0 };
    updateRequests((list) => [entry, ...list].slice(0, 50));
    return request;
  };
  const declineAsk = (entry) => {
    setInbox((list) => list.filter((e) => e.id !== entry.id));
    wallet.declineRequest(entry.id).catch(() => {});
  };
  // `replaces`: the request on show it was asked from, which leaves the list
  // unless it has been paid (a payment to it still arrives).
  const createRequest = async (amount, memo, replaces) => {
    await opened;
    const request = await wallet.createRequest(amount, memo);
    const { address } = await wallet.parseRequest(request);
    const entry = { request, address, amount, memo, courier: wallet.courier().current, created: new Date().toISOString(), paid: 0 };
    updateRequests((list) => [entry, ...list.filter((e) => e.request !== replaces || e.paid)].slice(0, 50));
    return entry;
  };
  const seen = useRef(null);
  // The balance shown from the cache is replaced by the wallet's first
  // reading without rolling to it: a change while the page was closed is
  // not news. Later changes roll.
  const [balanceRead, setBalanceRead] = useState(false);
  const live = useRef({});
  live.current = { tab };
  // From the chat bot's snapshot (mini-app only): the bots this one is
  // paired with, `[{ id, name }]`, and the requests they sent this owner,
  // `[{ id, from, amount, memo, request }]`, newest last.
  const [chatContacts, setChatContacts] = useState([]);
  const [inbox, setInbox] = useState([]);
  // Payments relayed to this wallet (bridge variant) not credited yet.
  const [proofs, setProofs] = useState([]);
  // The Contacts screen, over Activity: opened from its right corner, closed
  // by Back or by any tab.
  // A word from Contacts (an ask sent), shown under the balance for a moment.
  const [contactsNote, setContactsNote] = useState("");
  const noteTimer = useRef(null);
  const noteFromContacts = (text) => {
    setContactsNote(text);
    clearTimeout(noteTimer.current);
    noteTimer.current = setTimeout(() => setContactsNote(""), 4000);
  };
  // A contact deleted their wallet, or paired again with a new one.
  useEffect(
    () =>
      wallet.subscribeEvents((e) => {
        if (e.type === "contact_gone") noteFromContacts(`${e.name} deleted their wallet`);
        else if (e.type === "contact_renewed") noteFromContacts(`${e.name} has a new wallet`);
        else if (e.type === "contact_added") noteFromContacts(`${e.name} is now a contact`);
        else if (e.type === "contact_pairing") noteFromContacts(`Adding ${e.name || "them"}: they appear once their wallet answers`);
      }),
    [],
  );

  useEffect(() => {
    if (XDC) return;
    const fetchPrice = async () => {
      try {
        const res = await fetch("https://mempool.space/api/v1/prices");
        const { USD } = await res.json();
        if (USD) {
          setPrice(USD);
          writeCache({ price: USD });
        }
      } catch {}
    };
    fetchPrice();
    const timer = setInterval(fetchPrice, PRICE_POLL_MS);
    return () => clearInterval(timer);
  }, []);

  const refresh = useCallback(async () => {
    try {
      await opened;
      const { available } = await wallet.getBalance();
      const history = (await wallet.getHistory(20)).transfers;
      setBalance(available);
      setBalanceRead(true);
      // Unchanged history keeps its array, so the rows do not render again.
      setTransfers((prev) => (JSON.stringify(prev) === JSON.stringify(history) ? prev : history));
      writeCache({ balance: available, transfers: history });
      if (BRIDGE) setBackupAge(await wallet.backupAge());
      {
        // Contacts and their requests: the chat wallet's, and the browser
        // wallet's courier contacts.
        const same = (next) => (prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next);
        setChatContacts(same(wallet.contacts()));
        setInbox(same(wallet.inbox()));
        if (BRIDGE) setProofs(same(wallet.proofs()));
      }
      // A payment being sent again has gone once nothing sent is pending.
      if (!history.some((t) => t.direction === "OUTGOING" && t.status === "PENDING")) setFailure((f) => (f?.resending ? null : f));
      // A payment to the request on screen: show it arriving in Activity.
      const fresh = trackReceivedTransfers(history, seen);
      if (fresh) {
        setInviteNotice(null);
        requestUsed.current = true;
      }
      // Not while the owner is typing (the mini-app's amount field): nothing
      // moves the screen under their hands until they confirm.
      const typing = XDC && /^(INPUT|TEXTAREA)$/.test(document.activeElement?.tagName || "");
      if (fresh && live.current.tab === "request" && !typing) showTab("activity");
    } catch {}
  }, []);

  useEffect(() => {
    if (screen !== "wallet") return;
    let cancelled = false;
    let timer = null;
    opened.then(
      () => !cancelled && refresh(),
      (e) => {
        if (cancelled) return;
        // A wallet stored here stays on screen with the reason and Retry:
        // the login's Create would replace it. One this app cannot read
        // goes to the login, where a new wallet or a saved file replaces it.
        if (wallet.hasStoredWallet() && !wallet.storedIsUnreadable()) {
          setFailure({
            key: Date.now(),
            title: "Could not open this wallet",
            detail: uiError(e, "Could not unlock wallet"),
            actionLabel: "Retry",
            action: () => location.reload(),
          });
          return;
        }
        setLoginError(uiError(e, "Could not unlock wallet"));
        setScreen("login");
      },
    );
    const unsubscribe = wallet.subscribeEvents((event) => {
      if (event.type.startsWith("stream_") || timer) return;
      timer = setTimeout(() => {
        timer = null;
        refresh();
      }, WALLET_EVENT_REFRESH_DELAY_MS);
    });
    const poll = setInterval(refresh, WALLET_FALLBACK_POLL_MS);
    return () => {
      cancelled = true;
      unsubscribe();
      clearInterval(poll);
      clearTimeout(timer);
    };
  }, [screen, refresh]);

  // Panes slide in from the side of the tab they belong to.
  const showTab = useCallback((next) => {
    const order = (value) => TABS.findIndex((t) => t.value === value);
    setView((prev) => ({ tab: next, dir: order(next) < order(prev.tab) ? -1 : 1 }));
  }, []);

  // `amount` and `queued` (its id) when a queued payment is sent again.
  // `contact` (mini-app): `{ id, name }` to pay through the bots, with no
  // request in hand.
  const openSend = useCallback((address = "", room = null, amount = 0, queued = null, contact = null) => {
    setSendStart((prev) => ({ address, room, amount, queued, contact, key: prev.key + 1 }));
    showTab("send");
  }, [showTab]);

  useEffect(() => {
    if (screen !== "wallet" || !pendingProtocolPayment) return;
    const payment = normalizeScannedPayment(pendingProtocolPayment);
    pendingProtocolPayment = null;
    clearProtocolPayload();
    if (payment) openSend(payment);
  }, [screen, openSend]);

  const openRequest = () => {
    // The request shown last time stays until a payment comes in: each
    // address issued is one more for every sync to look up.
    if (request && !requestUsed.current) return showTab("request");
    requestUsed.current = false;
    // The request issued ahead shows in the first frame; without one (the
    // wallet cannot issue one yet) a payment link shows instead.
    const issued = wallet.takeIssuedRequest();
    setRequest(issued || "");
    setRequestLink(issued ? "" : offerPaymentLink());
    showTab("request");
  };

  // Remembered so the payee, once named, can be paid again.
  const remember = (request) =>
    wallet.parseRequest(request).then((parsed) => updateContact(parsed.address, { request }), () => {});

  // `batch`: several payees, `[{ address, amount }]`, paid on one sigil.
  // `contact` (mini-app): the bot asks the contact's wallet for a request
  // and pays it (`payTo`), which takes a few seconds; its error is shown.
  const send = async ({ address: to, amount, room, queued: resent, batch, contact }) => {
    setFailure(null);
    if (batch) return sendBatch(batch);
    let address = typeof to === "string" ? to : "";
    let before = null;
    try {
      address = await to;
      await opened;
      before = await wallet.transferCount();
      if (contact) {
        await wallet.payTo(contact.id, amount, null);
      } else {
        await wallet.payLightningInvoice({
          invoice: address,
          max_fee_sats: LIGHTNING_MAX_FEE_SATS,
          amount_sats: amount,
          prefer_spark: !!room,
        });
      }
      if (room) rendezvous.post(room, "payee", { type: "paid" }).catch(() => {});
      if (resent) updateQueued((list) => list.filter((q) => q.id !== resent));
      if (address) remember(address);
      // The payee hears of it once the pending row is on screen.
      refresh().then(() => wallet.announce());
      return;
    } catch (e) {
      // The wallet's own wording (glass-wallet's PublicationPending) is for
      // the CLI; here it is a wait, not a fault.
      const landing = /not in the ledger yet/.test(e?.message);
      // Made but not confirmed published (the publisher's answer was lost):
      // the background cycle sends it again, and Retry would pay twice.
      if (!landing && before !== null && (await wallet.transferCount().catch(() => before)) > before) {
        if (resent) updateQueued((list) => list.filter((q) => q.id !== resent));
        if (address) remember(address);
        setFailure({
          key: Date.now(),
          landing: true,
          resending: true,
          title: `Sending ${formatBtc(amount)}`,
        });
        refresh();
        return;
      }
      // A payment link's payee waits on this payment, so it is retried
      // rather than queued; a queued payment stays queued.
      const queueable = landing && !room && !resent && !contact;
      const retry = () => {
        setFailure(null);
        openSend(address, room, amount, resent, contact);
      };
      const queue = () => {
        setFailure(null);
        updateQueued((list) => [...list, { id: randomToken(8), address, amount, created: new Date().toISOString() }]);
      };
      setFailure({
        key: Date.now(),
        landing,
        title: landing ? "Last payment still landing" : `Sending ${formatBtc(amount)} failed`,
        detail: landing ? "" : uiError(e, "Could not send payment"),
        actionLabel: queueable ? "Queue" : "Retry",
        action: queueable ? queue : retry,
      });
    }
    refresh();
  };

  // While the last payment lands, the payees can be queued, one row each;
  // any other failure only says what went wrong.
  const sendBatch = async (batch) => {
    const total = batch.reduce((sum, b) => sum + b.amount, 0);
    let before = null;
    try {
      await opened;
      before = await wallet.transferCount();
      await wallet.payMany(batch.map((b) => ({ to: b.address, amount: b.amount })));
      batch.forEach((b) => remember(b.address));
      refresh().then(() => wallet.announce());
      return;
    } catch (e) {
      const landing = /not in the ledger yet/.test(e?.message);
      // As for one payment: made but not confirmed published, it is sent again.
      if (!landing && before !== null && (await wallet.transferCount().catch(() => before)) > before) {
        batch.forEach((b) => remember(b.address));
        setFailure({
          key: Date.now(),
          landing: true,
          resending: true,
          title: `Sending ${formatBtc(total)} to ${batch.length} payees`,
        });
        refresh();
        return;
      }
      const created = new Date().toISOString();
      // Either way the payees are kept: queued, each to send on its own later.
      setFailure({
        key: Date.now(),
        landing,
        title: landing ? "Last payment still landing" : `Sending ${formatBtc(total)} to ${batch.length} payees failed`,
        detail: landing ? "" : uiError(e, "Could not send payment"),
        actionLabel: "Queue",
        action: () => {
          setFailure(null);
          updateQueued((list) => [
            ...list,
            ...batch.map((b) => ({ id: randomToken(8), address: b.address, amount: b.amount, created })),
          ]);
        },
      });
    }
    refresh();
  };

  // Taps on the prerendered screens before the app took over (index.html).
  useEffect(() => {
    const early = TABS.find((t) => t.label === globalThis.__earlyTab);
    if (early) selectTab(early.value);
  }, []);

  // Another wallet takes this one's place: what was on screen was the old
  // one's (balance, history, queue, requests), and the new one is read.
  const replaceWith = async (restoring) => {
    opened = restoring;
    await opened;
    wallet.crumb("clearing the old wallet's screen");
    seen.current = null;
    setBalance(null);
    setTransfers([]);
    updateQueued(() => []);
    updateRequests(() => []);
    setRequest("");
    wallet.crumb("drawing the restored wallet");
    setScreen("wallet");
    refresh();
    // The screen may have been the wallet's already (Restore in Backup).
    setTimeout(() => wallet.crumb("done"), 500);
  };

  // Where the last run stopped, if a restore never got to a drawn wallet
  // (the host killed the page): said once, on the next open.
  const [stopped, setStopped] = useState(() => wallet.lastStop());
  useEffect(() => {
    if (screen !== "wallet") return;
    let gone = false;
    opened.then(() => {
      if (gone) return;
      // A moment after the wallet is on screen: this run got through.
      setTimeout(() => !gone && wallet.crumb("done"), 500);
    });
    return () => {
      gone = true;
    };
  }, [screen]);

  // A contact link the page was opened with: asked about once the wallet
  // is open (after Create, on a first visit).
  useEffect(() => {
    if (screen !== "wallet") return;
    let gone = false;
    opened.then(() => {
      if (gone) return;
      let link = null;
      try {
        link = sessionStorage.getItem(CONTACT_LINK_OPENED);
        sessionStorage.removeItem(CONTACT_LINK_OPENED);
      } catch {}
      if (link) showContactLink({ mode: "accept", link });
    }, () => {});
    return () => {
      gone = true;
    };
  }, [screen]);

  const create = () => {
    opened = prepared ?? wallet.createWallet();
    prepared = null;
    seen.current = null;
    setBalance(wallet.DEMO_STARTING_BALANCE);
    setTransfers([]);
    writeCache({ balance: wallet.DEMO_STARTING_BALANCE, transfers: [] });
    updateQueued(() => []);
    updateRequests(() => []);
    setRequest("");
    setFirstWords(true);
    setScreen("wallet");
  };

  const selectTab = (next) => {
    if (next === "request") openRequest();
    else if (next === "send") openSend();
    else showTab(next);
  };

  // The chat keeps the wallet's copy current; a backup file is for losing
  // the chat itself, so it is asked for once, not after every payment.
  // Not in Telegram: its wallet copies itself to Telegram's cloud.
  const backupBehind = BRIDGE && !TG && backupAge && transfers.length > 0 && backupAge.never;
  const saveBackupNow = () =>
    wallet.saveBackup().then(
      () => setBackupNote(`The backup is in Saved Messages. ${SAVED_NOTE}`),
      (e) => setBackupNote(uiError(e, "That did not work")),
    );
  const banners = [
    // Bridge variant: the wallet is held on another device of the profile;
    // this one shows it as that one keeps it, until Use here (or anything
    // that changes the wallet) takes it over.
    BRIDGE && syncMode === "follower" && (
      <CollapsibleBanner
        key="sync-follower"
        title="In use on your other device"
        description="This device shows the wallet as your other device keeps it."
        icon={<Icon path={HOURGLASS_ICON} className="size-[14px]" />}
        action={<PressDepth onClick={() => wallet.takeOver().catch(() => {})}>Use here</PressDepth>}
        dismissible={false}
      />
    ),
    BRIDGE && syncTooLarge && (
      <CollapsibleBanner
        key="sync-too-large"
        title="The wallet's copy in the chat is behind"
        description="The wallet grew too large to copy into the chat, so your other devices may show an older state. Save wallet backup keeps a full copy."
        icon={<Icon path={KEY_ICON} className="size-[14px]" />}
        onDismiss={() => setSyncTooLarge(false)}
      />
    ),
    TG && syncMode === "displaced" && (
      <CollapsibleBanner
        key="sync-displaced"
        title={wallet.walletDisplaced() === "deleted" ? "This wallet was deleted on another device" : "Your Telegram account uses another wallet now"}
        description={
          wallet.walletDisplaced() === "deleted"
            ? "It no longer gets payments or messages here. Remove it from this device, then create a wallet or open your account's with its 12 words."
            : "It was opened on another device after this one. This wallet no longer gets payments or messages here, and its coins stay in it."
        }
        icon={<Icon path={KEY_ICON} className="size-[14px]" />}
        action={<DisplacedActions why={wallet.walletDisplaced()} />}
        dismissible={false}
      />
    ),
    BRIDGE && syncMode === "claiming" && (
      <CollapsibleBanner key="sync-claiming" title="Taking the wallet over from your other device" icon={<Icon path={HOURGLASS_ICON} className="size-[14px]" />} dismissible={false} />
    ),
    contactsNote && <CollapsibleBanner key="contacts-note" title={contactsNote} icon={<Icon path={PERSON_ICON} className="size-[14px]" />} dismissible={false} />,
    // Bridge variant: a backup behind the wallet, saved with one tap; the
    // word after, until dismissed.
    backupNote ? (
      <CollapsibleBanner key="backup-note" title={backupNote} icon={<Icon path={KEY_ICON} className="size-[14px]" />} onDismiss={() => setBackupNote("")} />
    ) : (
      backupBehind && (
        <CollapsibleBanner
          key="backup"
          title={backupAge.never ? "No backup of this wallet yet" : `Backup is ${backupAge.behind} ${backupAge.behind === 1 ? "payment" : "payments"} old`}
          description="Save wallet backup sends it, encrypted under the 12 words, to your Saved Messages."
          icon={<Icon path={KEY_ICON} className="size-[14px]" />}
          action={<PressDepth onClick={saveBackupNow}>Save wallet backup</PressDepth>}
          dismissible={false}
        />
      )
    ),
    stopped && (
      <CollapsibleBanner
        key="stopped"
        title="The app stopped last time"
        description={`It got as far as ${stopped}. Closing and opening the app again brings the wallet back.`}
        icon={<Icon path={HOURGLASS_ICON} className="size-[14px]" />}
        onDismiss={() => setStopped(null)}
      />
    ),
    // A payment that reached this wallet but is not credited yet (bridge
    // variant): its coin's publication may not have landed, or the node was
    // out of reach. The wallet keeps trying; the last refusal is shown after
    // the first, so a payment that stays stuck says why.
    // A payment just sent (bridge variant), until its proof has reached the
    // payee's wallet: the app chases it, and must stay open meanwhile.
    ...(BRIDGE ? transfers.filter((t) => t.direction === "OUTGOING" && !t.handed) : []).map((t) => (
      <CollapsibleBanner
        key={`sending-${t.id}`}
        title={`Paying ${t.payee || "your contact"}`}
        description="Keep the app open a moment: the payment is handed over once the ledger has it."
        icon={<Icon path={HOURGLASS_ICON} className="size-[14px]" />}
        dismissible={false}
      />
    )),
    ...(BRIDGE ? proofs : []).map((entry) => (
      <CollapsibleBanner
        key={`proof-${entry.id}`}
        title={`${entry.name || "Someone"}'s payment is on its way`}
        description={entry.tries > 1 && entry.error ? `Not credited yet: ${entry.error}` : "Crediting it as soon as the ledger has it."}
        icon={<Icon path={HOURGLASS_ICON} className="size-[14px]" />}
        dismissible={false}
      />
    )),
    inviteNotice && (
      <CollapsibleBanner
        key="invite"
        title={inviteNotice.title}
        description={inviteNotice.description}
        icon={<Icon path={QR_ICON} className="size-[14px]" />}
        onDismiss={() => setInviteNotice(null)}
        dismissLabel="Dismiss"
      />
    ),
    failure && (
      <CollapsibleBanner
        key={failure.key}
        title={failure.title}
        description={failure.detail}
        icon={
          failure.landing ? (
            <Icon path={HOURGLASS_ICON} className="size-[14px]" />
          ) : (
            <span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>
          )
        }
        action={
          failure.action && (
            <PressDepth onClick={failure.action} className="h-8!">
              {failure.actionLabel}
            </PressDepth>
          )
        }
        onDismiss={() => setFailure(null)}
        dismissLabel="Dismiss"
      />
    ),
  ].filter(Boolean);

  // The login and the wallet cross-fade, as do the top sections; a pane
  // slides in from its tab's side while the one it replaces fades out toward
  // the other (popLayout takes the leaving one out of the layout at once).
  return (
    <div className="relative">
      <AnimatePresence initial={false} mode="popLayout">
        {screen === "login" ? (
          <motion.div key="login" {...FADE}>
            <Login
              error={loginError || (stopped ? `The app stopped last time, while ${stopped}.` : "")}
              restoring={earlyTap === "I already have a wallet"}
              elsewhere={walletElsewhere ? "This wallet is on another device. Use it there, or restore it here from its backup and 12 words." : ""}
              synced={walletSynced}
              invitedBy={invitedBy}
              inTelegram={invitedInTelegram}
              onUnlockSynced={async (words) => {
                try {
                  await replaceWith(wallet.unlockSynced(words));
                } catch (e) {
                  throw new Error(uiError(e, "Could not open the wallet"));
                }
              }}
              onCreate={create}
              onRestoreFile={async (file, words) => {
            try {
              // A chat backup (`.enc`) opens with the words; a wallet file as is.
              await replaceWith(BRIDGE ? wallet.restoreBackupFile(file, words) : wallet.restoreKeyfile(file));
            } catch (e) {
              throw new Error(uiError(e, "This file is not a wallet"));
            }
          }}
          onRestore={async (words) => {
                try {
                  // The chat wallet's backup is a file in Saved Messages,
                  // picked here with the words; elsewhere the words alone
                  // start the account afresh.
                  // Telegram: the words open the copy in Telegram's cloud.
                  await replaceWith(TG ? wallet.unlockSynced(words) : BRIDGE ? wallet.restoreBackup(words) : wallet.initialize(words));
                } catch (e) {
                  throw new Error(uiError(e, "Could not unlock wallet"));
                }
              }}
            />
          </motion.div>
        ) : (
          <motion.div key="wallet" {...FADE}>
            <ContactLinkHost onNote={noteFromContacts} />
            <WalletFrame
              tab={tab}
              dir={shift}
              onSelect={selectTab}
              cornerLeft={
                // Not on Telegram's Send, whose request field takes the row.
                XDC && !(TG && tab === "send") ? (
                  <BackupWords
                    compact
                    intro={firstWords}
                    onIntroDone={() => setFirstWords(false)}
                    onRestore={(words) => replaceWith(wallet.restoreBackup(words))}
                    onHint={() => noteFromContacts("Hold the key for a second to open Backup")}
                  />
                ) : null
              }
              corner={
                tab === "activity" ? (
                  <ContactsMenu
                    contacts={chatContacts}
                    onPay={(c) => openSend("", null, 0, null, c)}
                    onAsk={askContact}
                    onAsked={noteFromContacts}
                    // On Request, Ask starts from what the page shows.
                    askStart={tab === "request" ? shownRequest : null}
                    askNow={tab === "request"}
                  />
                ) : null
              }
              foot={
                tab === "activity" ? (
                  XDC ? null : <WalletCorners backup={<BackupWords intro={firstWords} onIntroDone={() => setFirstWords(false)} onRestore={(words) => replaceWith(wallet.restoreBackup(words))} />} />
                ) : tab === "request" ? (
                  <div ref={(el) => el && setRequestFoot(el)} className="contents" />
                ) : tab === "send" && XDC ? (
                  <div ref={(el) => el && setSendFoot(el)} className="contents" />
                ) : null
              }
              top={
                <AnimatePresence initial={false} custom={shift}>
                  <Slide
                    key={tab === "send" ? `send-${sendStart.key}` : tab === "request" ? "request" : "balance"}
                    ref={tab === "send" ? (el) => el && setSendTop(el) : tab === "request" ? (el) => el && setRequestTop(el) : undefined}
                    dir={shift}
                    className="absolute inset-0"
                  >
                    {tab === "activity" && <Balance key={balanceRead} balance={balance} usd={formatUsd(balance, price)} />}
                  </Slide>
                </AnimatePresence>
              }
            >
              <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
                <AnimatePresence initial={false} mode="popLayout" custom={shift}>
                  <Pane key={tab === "send" ? `send-${sendStart.key}` : tab} dir={shift}>
                    {tab === "activity" && (
                      <ActivityLayout
                        top={
                          <AnimatePresence initial={false}>
                            {banners.map((banner) => (
                              <Collapse key={banner.key}>
                                <div className="pb-3">{banner}</div>
                              </Collapse>
                            ))}
                          </AnimatePresence>
                        }
                        history={
                          <AnimatePresence initial={false} mode="wait">
                            <motion.div key={transfers.length || queued.length || (XDC && requests.length) || inbox.length ? "history" : "empty"} {...FADE}>
                              {transfers.length || queued.length || (XDC && requests.length) || inbox.length ? (
                                <History
                                  transfers={transfers}
                                  queued={queued}
                                  requests={XDC ? requests : []}
                                  inbox={inbox}
                                  price={price}
                                  contacts={contacts}
                                  onName={updateContact}
                                  onPay={(request) => openSend(request)}
                                  onResend={(q) => openSend(q.address, null, q.amount, q.id)}
                                  onRemove={(q) => updateQueued((list) => list.filter((item) => item.id !== q.id))}
                                  onPayAsk={(e) => openSend(e.request, null, Number(e.amount) || 0)}
                                  onDecline={declineAsk}
                                />
                              ) : (
                                <NoTransactions />
                              )}
                            </motion.div>
                          </AnimatePresence>
                        }
                      />
                    )}
                    {tab === "request" && XDC && (
                      <AskFlow
                        price={price}
                        header={requestTop}
                        foot={requestFoot}
                        chatContacts={chatContacts}
                        requests={requests}
                        inbox={inbox}
                        onAsk={askContact}
                        onPayAsk={(e) => openSend(e.request, null, Number(e.amount) || 0)}
                        onDone={() => showTab("activity")}
                      />
                    )}
                    {tab === "request" && !XDC && (
                      <RequestPanel
                        request={request}
                        link={requestLink}
                        requests={requests}
                        inbox={XDC ? inbox : []}
                        price={price}
                        header={requestTop}
                        foot={requestFoot}
                        onCreate={createRequest}
                        askable={XDC ? chatContacts : []}
                        onAsk={askContact}
                        onPayAsk={(e) => openSend(e.request, null, Number(e.amount) || 0)}
                        onShown={setShownRequest}
                        onCourier={() => setRequest((shown) => shown && wallet.withCourier(shown))}
                      />
                    )}
                    {tab === "send" && (
                      <SendFlow
                        start={sendStart}
                        header={sendTop}
                        foot={XDC ? sendFoot : null}
                        contacts={contacts}
                        chatContacts={chatContacts}
                        transfers={XDC ? transfers : []}
                        balance={balance}
                        price={price}
                        onSend={send}
                        onDone={() => showTab("activity")}
                      />
                    )}
                  </Pane>
                </AnimatePresence>
              </div>
            </WalletFrame>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

// A crash in rendering says so, with the reason and a way on, instead of
// leaving a white page (the wallet itself is safe in storage).
class Crashed extends Component {
  state = { error: null };
  static getDerivedStateFromError(error) {
    return { error };
  }
  render() {
    if (!this.state.error) return this.props.children;
    return (
      <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
        <h1 className="text-center text-[18px] font-semibold">Something went wrong</h1>
        <p className="text-center text-[13px]">{uiError(this.state.error, "The screen could not be drawn")}</p>
        <p className="text-center text-[12.5px]">Your wallet is kept. Restart the app to carry on.</p>
        <PressDepth onClick={() => location.reload()} className="h-11! w-full text-[15px]!">
          Restart
        </PressDepth>
      </main>
    );
  }
}

// Reduced motion keeps the fades and drops the movement.
createRoot(document.getElementById("root")).render(
  <Crashed>
    <MotionConfig reducedMotion="user">
      <App />
    </MotionConfig>
  </Crashed>,
);
