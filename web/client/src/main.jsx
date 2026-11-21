// The wallet app over the browser wallet in client-wallet.js, built from the
// interior.dev components in components/interior. One screen, no overlays:
// the balance on top, and a segmented control switching the pane below it
// between the activity, a request QR, and sending.
//
// Little on screen waits for the wasm: a stored wallet renders at once with
// the balance and history it last showed (kept in localStorage next to the
// keyfile), the onboarding QR carries a secret made here, and a payment
// shows as its pending row in Activity while the screen moves on. The wasm
// loads underneath; calls that need it wait on `opened`. The Request screen
// is the exception: it shows a request the wallet issued ahead, without
// waiting on the wallet's queue, but only once the wasm has read the stored
// keyfile as the wallet that issued it (`openRequest`).

import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal, flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useAnimate, useIsPresent, useReducedMotion } from "motion/react";
import * as wallet from "./client-wallet.js";
import * as rendezvous from "./rendezvous.js";
import { createRequestActions, createRequestHistory } from "./request-history.js";
import { useRequestPayments } from "./use-request-payments.js";
import { useKeypadKeyboard } from "./use-keypad-keyboard.js";
import { FAUCET_WELCOME_KEY, removeSavedRequest } from "./wallet-metadata.js";
import { createGivenGiftStore } from "./given-gifts.js";
import { milestone } from "./metrics.js";
import { QR_QUIET, drawQr, drawn, qrShield } from "./qr-draw.js";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { FloatingLabelInput } from "./components/interior/floating-label";
import { CollapsibleBanner } from "./components/interior/collapsible-banner";
import { Modal } from "./components/interior/modal";
import { Popover } from "./components/interior/popover";
import { PRESS, PressDepth, usePressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { SlideToConfirm } from "./components/interior/slide-to-confirm";
import { MnemonicInput } from "./mnemonic-input.jsx";
import { Login } from "./login.jsx";
import { GATED, WELCOME_RETRY, askCreate, solve } from "./captcha.js";
import { faucetLine, faucetPays, useFaucetOffers, useFaucetStalled } from "./faucet.jsx";
import { createFaucetHistory } from "./faucet-history.js";
import { faucetAskStalled, sameFaucetAsk } from "./faucet-asks.js";
import { useFaucetAsks } from "./use-faucet-asks.js";
import { useFaucetTab } from "./use-faucet-tab.js";
import { timeAgo } from "./time-ago.js";
import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { Collapse, FADE, Fade, IN, OUT, Pane, SPRING, Slide, Swap } from "./motion.jsx";
import { claimWithdrawals, createWithdrawalTokens, invoiceForLightningAddress, isLightningInvoice, isPostAddress, lightningAddress, lightningAddressRange, lightningAddressRefusal, resolveLightningAddress, WITHDRAW_PROMPT, postIntent, settleTokens, tokenLocks, withdrawWithTokens, withdrawalCheckDue, withdrawalLabel, withdrawalMemo, withdrawalRefusal } from "./withdraw.js";
import { ActivityLayout, BackupWordsButton, Balance, ExplorerLink, NoTransactions, TABS, TEXT_ACTION, WalletCorners, WalletFrame, WithdrawButton, formatBtc, pickFile, useFit } from "./shell.jsx";

const metadata = wallet.metadata;

const CACHE_KEY = "glass_app_cache";
const SEEN_INCOMING_TRANSFERS_KEY = "seen_incoming_transfers";
// Requests made with an amount, newest first:
// `[{ request, address, amount, memo, created, paid, payments }]`, where
// `payments` is what each transfer to it brought, by transfer id, and `paid`
// their sum.
const REQUESTS_KEY = "glass_requests";
// The request Request shows, kept across tabs and reloads (its `request`).
const SHOWN_REQUEST_KEY = "glass_shown_request";
// Requests sent to this wallet, newest first:
// `[{ request, address, signer, amount, memo, created, paid }]`.
const REQUESTED_KEY = "glass_requested";
// Requests sent to this wallet that the user dismissed (their `request`),
// newest first.
const DISMISSED_KEY = "glass_dismissed";
// Names for addresses: `{ [address hex]: { name?, request? } }`.
const CONTACTS_KEY = "glass_contacts";
// This wallet's contact card: `{ request, name }`.
const CARD_KEY = "glass_contact_card";
// Payments to send again later: `[{ id, address, amount, created }]`.
const QUEUED_KEY = "glass_queued";
// Each giver gift and its status have independent storage entries, so no
// tab writes another gift's secret from its cached Activity state.
const givenGiftStore = createGivenGiftStore(localStorage);
const GIFT_KEPT_MS = 7 * 24 * 3600 * 1000;
function readGifts() {
  return givenGiftStore.list().filter((g) => Date.now() - Date.parse(g.created) < GIFT_KEPT_MS);
}
const GIFT_CHECK_MS = 20000;
const WALLET_EVENT_REFRESH_DELAY_MS = 300;
const WALLET_FALLBACK_POLL_MS = 60000;
const PRICE_POLL_MS = 60000;
const MAX_SATS_DIGITS = 10;
const MAX_USD_CENTS_DIGITS = 9;
const QR_SIZE = 220;

// Storage

function readJson(key, fallback) {
  try {
    return JSON.parse((metadata.owns(key) ? metadata : localStorage).getItem(key)) ?? fallback;
  } catch {
    return fallback;
  }
}

function writeJson(key, value) {
  try {
    if (metadata.owns(key)) {
      metadata.bind().transact((view) => view.setItem(key, JSON.stringify(value))).catch(() => {});
    } else localStorage.setItem(key, JSON.stringify(value));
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

function uiError(error, fallback = "Something went wrong") {
  const raw = typeof error === "string" ? error : error?.message;
  const text = String(raw || fallback || "Something went wrong");
  if (/amountSats|amountMSats|maxFeeSats|feeSats|satoshis?|\bsats\b/i.test(text)) {
    return fallback;
  }
  return text;
}

function shortAddress(address) {
  return `${address.slice(0, 10)}…${address.slice(-10)}`;
}

function isCrypticPaymentString(value) {
  const text = String(value || "").trim().toLowerCase();
  return text.length > 80 || text.startsWith("lnbc") || text.startsWith("lntb") || text.startsWith("lno1") || text.startsWith("spark");
}

// Contacts: names for the addresses this wallet pays and is paid on, kept in
// this browser only. Counterparties keep sharing one long-lived address, so
// an address stands for a person. A payee's request is remembered when it is
// paid, so a named payee can be paid again; naming one of this wallet's own
// addresses names whoever it was given to. A patch of null forgets the address.
function useContacts() {
  const [contacts, setContacts] = useState(() => readJson(CONTACTS_KEY, {}));
  const update = useCallback(
    (address, patch) =>
      setContacts((all) => {
        const { [address]: old, ...rest } = all;
        const next = patch === null ? rest : { ...all, [address]: { ...old, ...patch } };
        writeJson(CONTACTS_KEY, next);
        return next;
      }),
    [],
  );
  useStoredBy(CONTACTS_KEY, setContacts, {});
  const retainFaucetContacts = useCallback((addresses, current) => setContacts((all) => {
    if (!current()) return all;
    const next = Object.fromEntries(Object.entries(all).filter(([address, contact]) =>
      !contact.faucet || contact.name !== "Faucet" || contact.request || addresses.has(address)));
    if (Object.keys(next).length === Object.keys(all).length) return all;
    writeJson(CONTACTS_KEY, next);
    return next;
  }), []);
  return [contacts, update, retainFaucetContacts];
}

// Keep state kept in `localStorage` under `key` up to date with what the
// wallet's other tabs write there.
function useStoredBy(key, set, fallback) {
  useEffect(() => {
    const owned = metadata.owns(key);
    const sync = () => set(readJson(key, fallback));
    const stored = (event) => (owned ? metadata.handlesStorageEvent(event, key) : event.key === key) && sync();
    addEventListener("storage", stored);
    const unsubscribe = owned ? metadata.subscribe(sync) : () => {};
    // Identity may have become available before this effect subscribed.
    if (owned) sync();
    return () => { removeEventListener("storage", stored); unsubscribe(); };
  }, []);
}

// A display fallback after a failed read is not an empty saved list. Read
// the bound namespace before every mutation and persist outside React's
// updater, which may be evaluated more than once in development mode.
async function updateWalletList(set, key, change, failed) {
  const owner = metadata.identity;
  if (!metadata.isCurrent(owner)) return false;
  const storage = metadata.bind();
  const read = (view) => {
    const list = JSON.parse(view.getItem(key) ?? "[]");
    if (!Array.isArray(list)) throw new Error("Saved wallet list could not be read");
    return list;
  };
  const publish = (list) => set((previous) => JSON.stringify(previous) === JSON.stringify(list) ? previous : list);
  try {
    // Background refreshes can hydrate unchanged data without joining the
    // network queue. User intents still run in order: a queued removal may
    // depend on an addition that has not reached storage yet.
    if (key === REQUESTED_KEY) {
      const list = read(storage);
      if (JSON.stringify(change(list)) === JSON.stringify(list)) {
        publish(list);
        return true;
      }
    }
    await storage.transact((view) => {
      const list = read(view);
      const next = change(list);
      if (JSON.stringify(next) !== JSON.stringify(list)) view.setItem(key, JSON.stringify(next));
      publish(next);
    });
    return true;
  } catch (error) {
    failed(error);
    return false;
  }
}

// Payment links

function normalizeScannedPayment(value) {
  const raw = String(value || "").trim();
  if (!raw) return "";
  // A payment or contact link, from this site or another serving the app.
  if (/^https?:\/\//i.test(raw)) {
    try {
      const pay = linkParam(new URL(raw), "pay") ?? contactFromLink(raw)?.request;
      if (pay) return normalizeScannedPayment(pay);
    } catch {}
  }
  if (/^(web\+)?scsv:/i.test(raw)) return raw.replace(/^(web\+)?scsv:/i, "").trim();
  if (raw.toLowerCase().startsWith("lightning:")) return raw.replace(/^lightning:/i, "").trim();
  if (!raw.toLowerCase().startsWith("bitcoin:")) return raw;
  const [address, query = ""] = raw.replace(/^bitcoin:/i, "").split("?");
  for (const [key, paramValue] of new URLSearchParams(query).entries()) {
    if (key.toLowerCase() === "lightning" && paramValue) return paramValue.trim();
  }
  return address.trim();
}

// Lists accept ordinary request links, request strings and Glass addresses.
function ordinaryListRequest(value) {
  if (/^https?:\/\//i.test(value)) {
    try {
      const url = new URL(value);
      if (url.searchParams.has("pay-link") || giftFromLink(value) || contactFromLink(value)) return "";
      value = linkParam(url, "pay")?.trim() ?? "";
    } catch {
      return "";
    }
  }
  return value.replace(/^(web\+)?scsv:/i, "").trim();
}

// How a BOLT11 invoice is written: its prefix and amount, the separator,
// then bech32 data far longer than a contact name. The checksum, lifetime
// and network are the parser's to judge.
const BOLT11_FORM = /^ln(?:bc|tb)[a-z0-9]*1[qpzry9x8gf2tvdw0s3jn54khce6mua7l]{80,}$/i;

// A single-line entry whose own commas are not separators: a `bitcoin:`
// URI (its label may hold one), or a contact link (`request,name`) whose
// name, as it reads, is within the 40 characters names run to. Whether a
// piece after one of those commas is a recipient in its own right is for
// the wallet's parsers to say, when the entry is submitted.
function standaloneEntry(text) {
  const raw = text.trim();
  if (!raw || /[\r\n]/.test(raw)) return false;
  if (/^bitcoin:/i.test(raw)) return true;
  if (!contactFromLink(raw)) return false;
  return linkParam(new URL(raw), "contact").split(",").slice(1).join(",").trim().length <= 40;
}

// A list editor's text as its entries: those finished by a line break or a
// comma (`done`), and the one still being typed (`draft`).
function listParts(text) {
  const raw = String(text ?? "");
  if (standaloneEntry(raw)) return { done: [], draft: raw };
  const parts = raw.split(/\r\n?|\n|,/);
  const draft = parts.pop().trimStart();
  return { done: parts.map((part) => part.trim()).filter(Boolean), draft };
}

// A link's `key`: in its fragment (`#pay=…`), which never reaches a server,
// or in its query, as links handed out before carry it.
function linkParam(url, key) {
  return new URLSearchParams(url.hash.slice(1)).get(key) ?? url.searchParams.get(key);
}

function protocolPayload() {
  if (payLinkRoom(location.href)) return location.href;
  const payload = linkParam(new URL(location.href), "pay");
  if (!payload) return null;
  try {
    return decodeURIComponent(payload);
  } catch {
    return payload;
  }
}

// The link Request hands out for `request`: it opens this app's Send with it
// filled in, in any browser and from a phone's camera.
function payUrl(request) {
  return `${location.origin}${location.pathname}#pay=${request}`;
}

// A contact link, /#contact=<request>,<name>: a name and a payment request
// of theirs for any amount, which names an address and its courier, enough
// to pay them and to send them requests. `{ request, name }`, or null.
function contactFromLink(value) {
  try {
    const card = linkParam(new URL(String(value || "").trim()), "contact");
    if (!card) return null;
    const [request, ...name] = card.split(",");
    return { request, name: name.join(",").trim().slice(0, 40) };
  } catch {
    return null;
  }
}

// The link a contact card hands out: it opens this app, which offers to
// save the contact, in any browser and from a phone's camera.
function contactUrl(request, name) {
  return `${location.origin}${location.pathname}#contact=${request},${encodeURIComponent(name.trim())}`;
}

// Take a link's payload out of the address bar, and so out of the history,
// once it has been read: a gift's or payment link's secret, a request or
// a contact card.
function clearProtocolPayload() {
  const url = new URL(location.href);
  const keys = ["pay", "pay-link", "contact", "gift"];
  const fragment = new URLSearchParams(url.hash.slice(1));
  const inFragment = keys.some((key) => fragment.has(key));
  if (!inFragment && !keys.some((key) => url.searchParams.has(key))) return;
  // A gift's or payment link's fragment is its secret.
  if (inFragment || url.searchParams.has("pay-link")) url.hash = "";
  for (const key of keys) url.searchParams.delete(key);
  history.replaceState(null, "", `${url.pathname}${url.search}${url.hash}`);
}

function registerProtocolHandler() {
  if (!navigator.registerProtocolHandler || location.protocol !== "https:") return;
  try {
    navigator.registerProtocolHandler("web+scsv", `${location.origin}${location.pathname}?pay=%s`);
  } catch {}
}

// History

// The withdrawal tokens this browser holds (withdraw.js).
const withdrawalTokens = createWithdrawalTokens({ storage: localStorage });
// One tab at a time takes a token, so no two are handed the same one.
const { lock: tokenLock, hold: tokenHold, held: tokenHeld } = tokenLocks(typeof navigator === "undefined" ? undefined : navigator.locks);
// The kept tokens of `gate`, brought in line with what the wallet knows.
const settleWithdrawalTokens = (owner, gate) => settleTokens({ tokens: withdrawalTokens, owner, gate, used: (token) => wallet.withdrawals.used(owner, token), lock: tokenLock, held: tokenHeld });

function historyDescription(tx) {
  // The bridge will not take this claim's token and none is kept to try:
  // the row says what finishes it, and offers it.
  if (tx.withdrawal?.needsToken) return "A post on X is needed to finish this";
  // Until the withdrawal's own payment is published there is nothing for
  // the bridge to act on: the row says that, not that a payout is asked for.
  if (tx.withdrawal?.state === "unclaimed" && tx.status === "PENDING") return "Publishing the withdrawal";
  if (tx.withdrawal) return withdrawalMemo(tx.withdrawal);
  if (tx.memo && !isCrypticPaymentString(tx.memo)) return tx.memo;
  return "";
}

function historyLabel(tx, contacts) {
  if (tx.status === "QUEUED") return "Queued";
  if (tx.status === "GIFT") return tx.gift.status === "claimed" ? "Gift received" : tx.giftHere === false ? "Gift from before a restart" : tx.gift.status === "not_ready" ? "Gift on its way" : "Gift link";
  if (tx.withdrawal) return withdrawalLabel(tx.withdrawal);
  const recipient = contacts?.[tx.counterparty]?.name;
  if (tx.status === "PRECONFIRMED") return recipient ? `Preconfirmed from ${recipient}` : "Preconfirmed";
  if (tx.status === "PENDING") return "Pending";
  if (recipient) return tx.direction === "INCOMING" ? `Received from ${recipient}` : `Paid ${recipient}`;
  return tx.direction === "INCOMING" ? "Received" : "Sent";
}

function receiveTransferId(tx) {
  return tx.id || [tx.type, tx.created, tx.amount, tx.txid].filter(Boolean).join(":");
}

function isReceiveCelebrationCandidate(tx) {
  return tx.direction === "INCOMING" && tx.status !== "PENDING" && Number(tx.amount) > 0;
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
  if (!fresh) return null;
  for (const tx of candidates) seen.current.add(receiveTransferId(tx));
  writeJson(SEEN_INCOMING_TRANSFERS_KEY, [...seen.current].slice(-80));
  return fresh;
}

// Onboarding

function randomToken(bytes) {
  const raw = String.fromCharCode(...crypto.getRandomValues(new Uint8Array(bytes)));
  return btoa(raw).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

// The link that hands out a gift.
function giftUrl(secret) {
  return `${location.origin}${location.pathname}#gift=${secret}`;
}

// The secret in a gift link, from any site serving the app or a bare
// `#gift=<secret>`; null for anything else. Opening a link, pasting it into
// Send and a hash change all read it here.
function giftFromLink(value) {
  try {
    const secret = new URLSearchParams(new URL(String(value || "").trim(), location.href).hash.slice(1)).get("gift");
    return wallet.isGiftSecret(secret) ? secret.toLowerCase() : null;
  } catch {
    return null;
  }
}

// Whether this page is probably open in a messenger's or social app's own
// browser, whose storage is not the phone browser's. Best effort: user
// agents are no contract, so a webview can match none of this and a real
// browser can match it.
function inAppBrowser() {
  const ua = navigator.userAgent;
  if (/FBAN|FBAV|Instagram|\bLine\/|Twitter|TikTok|musical_ly|Snapchat|Telegram/i.test(ua)) return true;
  if (/Android/i.test(ua) && /; wv\b/.test(ua)) return true;
  return /iPhone|iPad|iPod/.test(ua) && /Mobile\//.test(ua) && !/Safari\//.test(ua);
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

// Links offered whose request is not posted yet.
const pendingLinks = new Map();
// The request each link has posted, or may have (a post with no answer), and
// the wallet that issued it, by link: Request checks it is still held while
// the link shows (`recheckShown`).
const postedLinks = new Map();
const PAY_LINK_RETRY_MS = 3000;
const PAY_LINK_RETRY_MAX_MS = 30_000;
// How long one post to the courier may take before it is tried again.
const PAY_LINK_POST_MS = 20_000;

// A link is worth nothing until its request is posted, and whoever opens it
// waits on that (`PAY_LINK_WAIT_MS`). So a request that cannot be made or
// posted now (the wallet not open yet, its storage or the courier failing)
// is tried again, at growing intervals, for as long as a payer who opened
// the link at once would wait. The link may have been copied already, so
// leaving Request, or opening it again, does not end the tries. Each post is
// cut short at `PAY_LINK_POST_MS`, and at the end of that wait: a courier
// that never answers holds up neither the next try nor the end.
//
// Each try checks the stored wallet first, and posts only a request that
// wallet issued and its keyfile holds: one made for an earlier try is
// dropped if another wallet is here by now, or an older file of it was
// restored, since a payment to it would never be received. A request issued
// ahead that cannot be taken (its cache could not be written) is passed over
// for one made under the wallet's lock. But once a post may have reached the
// courier (it failed with no answer from it, or a 5xx), the link is bound to
// that request: the payer takes the first one in the mailbox, so posting
// another wallet's after it would not stop the first being paid. A bound
// link only posts that request again, while its wallet still holds it; when
// it does not, the link ends there.
//
// `onExpired(link)` hears of a link that ends with nothing known posted, at
// once: its payer's wait is up, or it is bound to a wallet no longer here.
// A payer opening it now would wait for a request that never comes, or pay
// one that is never received.
function offerPaymentLink(onExpired = () => {}) {
  const secret = randomToken(18);
  const link = `${location.origin}/?pay-link#${encodeURIComponent(secret)}`;
  const offer = { live: true, expired: false, posted: false, wake: null, abort: null };
  pendingLinks.set(link, offer);
  // The link ends: the try under way, or the wait before the next, ends now,
  // and the link is no longer offered. Whatever the try under way is waiting
  // on (the unlock, the check, a request made under the wallet's lock), the
  // screen does not wait for it.
  const end = () => {
    if (offer.expired) return;
    offer.expired = true;
    offer.wake?.();
    offer.abort?.abort();
    if (!offer.posted && offer.live) onExpired(link);
  };
  const deadline = setTimeout(end, PAY_LINK_WAIT_MS);
  const going = () => offer.live && !offer.expired;
  (async () => {
    let invoice = null;
    let owner = null;
    // A post of `invoice` may have reached the courier.
    let bound = false;
    for (let wait = PAY_LINK_RETRY_MS; going(); wait = Math.min(wait * 2, PAY_LINK_RETRY_MAX_MS)) {
      try {
        await walletOpened();
        const check = await wallet.checkStored();
        if (!going()) break;
        if (typeof check.owner !== "string") throw new Error("The wallet stored here could not be verified");
        if (owner !== check.owner || (invoice !== null && !check.holds(invoice))) {
          if (bound) {
            end();
            break;
          }
          invoice = null;
        }
        if (invoice === null) {
          let taken = null;
          try {
            taken = check.take();
          } catch {}
          const made = taken ?? (await wallet.createLightningInvoice());
          invoice = typeof made === "string" ? made : made.encoded_invoice;
          owner = typeof made === "string" ? check.owner : made.owner;
          // Made under the lock by a wallet newer than the one checked:
          // kept, and posted once a check has found that wallet.
          if (owner !== check.owner) throw new Error("The wallet stored here changed");
        }
        if (!going()) break;
        const abort = new AbortController();
        const timer = setTimeout(() => abort.abort(), PAY_LINK_POST_MS);
        offer.abort = abort;
        let dispatching = false;
        try {
          postedLinks.set(link, { invoice, owner });
          await rendezvous.post(secret, "payer", { type: "request", request: invoice }, {
            signal: abort.signal,
            // Check under the same lock that starts the prepared fetch.
            // The wallet can change while issuance or encryption waits.
            dispatch: (send) => wallet.dispatchForRequest(owner, invoice, () => {
              abort.signal.throwIfAborted();
              dispatching = true;
              return send();
            }),
          });
        } catch (e) {
          if (dispatching && !(e?.status >= 400 && e.status < 500)) bound = true;
          if (!bound) postedLinks.delete(link);
          throw e;
        } finally {
          clearTimeout(timer);
          offer.abort = null;
        }
        offer.posted = true;
        break;
      } catch {}
      if (!going()) break;
      await new Promise((resolve) => {
        const timer = setTimeout(resolve, wait);
        offer.wake = () => {
          clearTimeout(timer);
          resolve();
        };
      });
      offer.wake = null;
    }
    clearTimeout(deadline);
    pendingLinks.delete(link);
  })();
  return link;
}

// Stop a link whose destination changed, or whose page is going.
function stopPaymentLink(link) {
  const offer = pendingLinks.get(link);
  if (!offer) return;
  offer.live = false;
  offer.wake?.();
  offer.abort?.abort();
}

function stopPaymentLinks() {
  for (const link of pendingLinks.keys()) stopPaymentLink(link);
}

// The request behind a payment link, once its payee has posted it. Its
// `stop()` ends the watch, for a link given up on: that one never settles.
const PAY_LINK_WAIT_MS = 10 * 60 * 1000;
function awaitPaymentLink({ secret }) {
  const stop = new AbortController();
  let timer;
  const arriving = new Promise((resolve, reject) => {
    timer = setTimeout(() => {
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
  arriving.stop = () => {
    clearTimeout(timer);
    stop.abort();
  };
  return arriving;
}

// Boot, before the first render: a stored wallet starts opening now.

registerProtocolHandler();
const linkedGiftSecret = giftFromLink(location.href);
const giftLink = linkedGiftSecret ? { secret: linkedGiftSecret } : null;
let pendingProtocolPayment = protocolPayload();
let pendingContact = contactFromLink(location.href);
// Kept here until a wallet is open to take them.
clearProtocolPayload();
// A link to this page that differs only in its fragment (`#pay=…`,
// `#contact=…`, `#gift=…`) does not load it again by itself: it is read as it loads.
addEventListener("hashchange", () => {
  if (protocolPayload() || contactFromLink(location.href) || giftFromLink(location.href)) location.reload();
});
const earlyTap = globalThis.__earlyTap ?? null;
// Create tapped on the prerendered login: its wallet is on screen already,
// unless the wallet server may have to let it be made first (`GATED`,
// captcha.js). Then the login takes the tap.
const earlyCreate = earlyTap === "Create new wallet" && !GATED;
// A gift makes a new wallet here, unless there is one already: then the gift
// is swept into that wallet, which is never replaced. With none, the gift
// landing asks first (GiftLanding). Where Create waits for the server, a
// gift's new wallet is not minted coins: the gift is what it gets.
const freshGift = giftLink && !wallet.hasStoredWallet();
const initialScreen = freshGift ? "gift" : giftLink || earlyCreate || wallet.hasStoredWallet() ? "wallet" : "login";
// A new wallet's balance is known before it exists.
const cache = freshGift || earlyCreate ? { balance: GATED && freshGift ? 0 : wallet.DEMO_STARTING_BALANCE, transfers: [] } : readJson(CACHE_KEY, {});

// The opened wallet; every call into it waits on this.
let opened = null;
let gifted = null;
if (freshGift) opened = new Promise((resolve, reject) => (gifted = { resolve, reject }));
else if (earlyCreate) opened = wallet.createWallet().then(() => wallet.takeWallet());
else if (wallet.hasStoredWallet()) opened = wallet.unlockStored();

// `opened`, for a call that can wait and try again: when the stored wallet
// did not unlock only because the copy shared between tabs could not be read
// then (`WalletUnreconciled`), it is unlocked again, once per failure, and
// every call waiting on `opened` from then on waits on that.
function walletOpened() {
  const current = opened;
  if (!current) return Promise.resolve();
  return current.catch((e) => {
    if (e?.code !== "WalletUnreconciled" || !wallet.hasStoredWallet()) throw e;
    if (opened === current) {
      opened = wallet.unlockStored();
      opened.catch(() => {});
    }
    return opened;
  });
}
// Whether `opened` has settled with the wallet open, asked without waiting.
// Told at the next microtask at the earliest: ask, pause, then read. An
// unlock that found no wallet to open (`unlocked: false`: another tab
// removed it meanwhile) opened nothing.
const openedDone = new WeakSet();
const openedAsked = new WeakSet();
function walletIsOpen() {
  const current = opened;
  if (!current) return false;
  if (!openedAsked.has(current)) {
    openedAsked.add(current);
    current.then((result) => result?.unlocked !== false && openedDone.add(current), () => {});
  }
  return openedDone.has(current);
}
// No wallet here yet: one is made in the background as soon as the wasm is
// in, so Create shows it at once, funded and with a request issued. Where
// Create waits for the server, it makes the wallet once the server lets it,
// so that no coins are minted before.
let prepared = initialScreen === "login" && !GATED ? wallet.createWallet({ ahead: true }) : null;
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
const CHEVRON_LEFT_ICON = "M560-240 320-480l240-240 56 56-184 184 184 184-56 56Z";
const CHEVRON_RIGHT_ICON = "M504-480 320-664l56-56 240 240-240 240-56-56 184-184Z";
const CLOSE_ICON = "m256-200-56-56 224-224-224-224 56-56 224 224 224-224 56 56-224 224 224 224-56 56-224-224-224 224Z";
const EDIT_ICON = "M200-200h57l391-391-57-57-391 391v57Zm-80 80v-170l528-527q12-11 26.5-17t30.5-6q16 0 31 6t26 18l55 56q12 11 17.5 26t5.5 30q0 16-5.5 30.5T817-647L290-120H120Zm640-584-56-56 56 56Zm-141 85-28-29 57 57-29-28Z";
const SETTINGS_ICON =
  "m370-80-16-128q-13-5-24.5-12T307-235l-119 50L78-375l103-78q-1-7-1-13.5v-27q0-6.5 1-13.5L78-585l110-190 119 50q11-8 23-15t24-12l16-128h220l16 128q13 5 24.5 12t22.5 15l119-50 110 190-103 78q1 7 1 13.5v27q0 6.5-2 13.5l103 78-110 190-118-50q-11 8-23 15t-24 12L590-80H370Zm70-80h79l14-106q31-8 57.5-23.5T639-327l99 41 39-68-86-65q5-14 7-29.5t2-31.5q0-16-2-31.5t-7-29.5l86-65-39-68-99 42q-22-23-48.5-38.5T533-694l-13-106h-79l-14 106q-31 8-57.5 23.5T321-633l-99-41-39 68 86 64q-5 15-7 30t-2 32q0 16 2 31t7 30l-86 65 39 68 99-42q22 23 48.5 38.5T427-266l13 106Zm42-180q58 0 99-41t41-99q0-58-41-99t-99-41q-59 0-99.5 41T342-480q0 58 40.5 99t99.5 41Zm-2-140Z";
const BACKSPACE_ICON = "m456-320 104-104 104 104 56-56-104-104 104-104-56-56-104 104-104-104-56 56 104 104-104 104 56 56Zm-96 160q-19 0-36-8.5T296-192L80-480l216-288q11-15 28-23.5t36-8.5h440q33 0 56.5 23.5T880-720v480q0 33-23.5 56.5T800-160H360ZM180-480l180 240h440v-480H360L180-480Zm400 0Z";

// Pieces

// Whether a view may still hand out `value`, a receiving address it shows
// as verified: asked as Copy or Share is pressed, and again before a copy's
// second try (`useCopyToClipboard`). The count of wallet changes is noted
// when the view first renders the value, and moves as the wallet's event
// arrives, before any view has rendered what the event changes: a press
// in between, on a button still holding the old address, hands out nothing.
// Nor does one from an earlier render, once the view offers something else.
let walletChanges = 0;
wallet.subscribeEvents((event) => {
  if (event.type === "wallet_changed" || event.type === "wallet_reloaded") walletChanges += 1;
});
// `check`: what verified the value, where the view is given one; the same
// value verified again after a change of wallet is offered again.
//
// That much is what this tab has heard. `handOut` asks the stored wallet
// itself, at the press: `start` (the copy, or the share) is begun under the
// wallet's lock only if the keyfile stored then holds the address `request`
// pays (`handOutRequest`), and the view still offers what was pressed.
// Otherwise nothing is handed out, and the wallet's event has the views
// check again. `request`: the request, or a function giving it at each
// step, for what can come to have one after it is put on screen: a payment
// link carries no address until its request is posted (`postedLinks`), and
// from then on leads its payer to that one. With none there is nothing to
// ask.
function handOut(request, offered, start) {
  if (!offered()) return;
  // `checked`: for a step `start` takes later (a copy's second try), which
  // is checked the same way again.
  const checked = (step) => {
    const now = typeof request === "function" ? request() : request;
    return now ? wallet.handOutRequest(now, () => offered() && step()) : Promise.resolve(offered() && step());
  };
  checked(() => start(checked)).catch(() => {});
}
// Not once the view has gone, either, or has stopped offering the value
// for a while (the QR left for the contacts, and come back to): a press
// that waited for the wallet's lock is dropped, whatever shows by then.
function useOffered(value, check = null) {
  const held = useRef({ value: "", check: null, at: walletChanges });
  if (held.current.value !== value || held.current.check !== check) held.current = { value, check, at: walletChanges };
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => void (mounted.current = false);
  }, []);
  const mine = held.current;
  return () => mounted.current && held.current === mine && walletChanges === mine.at;
}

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

// Small, inside an empty field: one tap pastes the clipboard. Just the icon
// where the field is narrowed (`compact`).
function PasteButton({ onPaste, compact, label = "Paste payment request" }) {
  const paste = async () => {
    try {
      onPaste(await navigator.clipboard.readText());
    } catch {}
  };
  return (
    <PressDepth onClick={paste} depth={2} aria-label={label} className="h-6! gap-1! px-2! text-[11px]!">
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
const QR_MIN = QR_SIZE * 0.75;
// The card's frame around the QR: its padding, border and depth, each way.
const QR_FRAME = 22;

// The side of a QR that fills the room the page leaves it, and the props of
// the box to put it in. `room` is the page it sits in (its width bounds the
// QR); the box takes the height left once everything above and below it is
// laid out, so what the page puts around the QR needs no allowance here. It
// is no shorter than the smallest QR and its frame: the page scrolls from
// there. From the last size fitted, so coming back finds that QR already
// drawn.
function useQrSize(room) {
  const [size, setSize] = useState(() => fittedQr);
  const [slot, setSlot] = useState(null);
  useLayoutEffect(() => {
    if (!slot) return;
    const fit = () => {
      const height = slot.getBoundingClientRect().height;
      const { width } = room.current.getBoundingClientRect();
      // In steps of 8: an animated resize redraws it a few times, not each frame.
      fittedQr = Math.max(QR_MIN, Math.floor(Math.min(width - QR_FRAME, height - QR_FRAME, 340) / 8) * 8);
      setSize(fittedQr);
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(slot);
    observer.observe(room.current);
    return () => observer.disconnect();
  }, [slot, room]);
  const slotProps = {
    ref: setSlot,
    className: "flex min-h-0 flex-1 items-center",
    style: { minHeight: QR_MIN + QR_FRAME },
  };
  return [size, slotProps];
}

// `size`: its side in CSS pixels. A QR drawn before shows at once. Any other
// shows the placeholder, white with the shield, in the same frame (never the
// QR it replaces), while it is drawn off the page's thread, and then comes in
// from each corner. One that only changes size keeps showing, scaled, until
// it is drawn at the new size. A canvas let go of is emptied at once: Safari
// counts it against its canvas memory until then.
function QrImage({ text, size: side = QR_SIZE, className = "" }) {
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
      ctx.fillStyle = "#000";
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
  return <canvas ref={ref} className={`block rounded-[5px] ${className}`} style={{ width: side, height: side }} />;
}

// The code on a card of its own, a PressDepth: this wallet's contact card
// and a gift's link.
function QrCanvas({ text, onClick, label, size = QR_SIZE }) {
  return (
    <PressDepth depth={3} tilt={4} onClick={onClick} aria-label={label} className="h-auto! bg-white! p-2! dark:border-white!">
      <QrImage text={text} size={size} />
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

// A payer's proof file, picked from the device, as a row of Request's
// settings; like Copy, the row says how it went.
function ImportProof() {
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
    <PressDepth depth={0} onClick={pick} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3! py-2! text-left font-normal!">
      <span className="flex w-full items-center justify-between gap-2 text-[14px] font-semibold">
        <span className="flex items-center gap-2">
          <Icon path={status === "Imported" ? CHECK_ICON : UPLOAD_ICON} className="size-[16px]" />
          Import a proof file
        </span>
        <Swap id={status}>{status && <span className="text-[12.5px] font-normal">{status}</span>}</Swap>
      </span>
      <span className="w-full truncate text-[11.5px]">A payer with no courier hands their proof over as a file</span>
    </PressDepth>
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
            // Once: the scanner stays mounted while it slides away.
            if (value && !stopped) {
              stopped = true;
              clearInterval(timer);
              stream.getTracks().forEach((t) => t.stop());
              result.current(value);
            }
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

// The named contacts, by name, each with the address it is kept under.
function namedContacts(contacts) {
  return Object.entries(contacts)
    .filter(([, c]) => c.name)
    .map(([address, c]) => ({ ...c, address }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

// An earlier wallet's Faucet contact is kept as a label for Activity, not as
// a contact of this wallet: only the Faucet contact at `faucetAddress` stays,
// with any whose address is in `shown`.
function withoutRetiredFaucets(contacts, faucetAddress, shown) {
  return Object.fromEntries(Object.entries(contacts).filter(([address, contact]) =>
    !contact.faucet || address === faucetAddress || !!shown?.has(address)));
}

// The contacts whose names are taken, in Send and Activity. A retired Faucet
// label reserves its name only where it is on screen (`shown`, the addresses
// Activity lists), so no two addresses there read alike. Every stored name
// is kept until the current faucet address loads.
function contactsForNaming(contacts, faucetAddress, shown) {
  if (wallet.FAUCET && !faucetAddress) return contacts;
  return withoutRetiredFaucets(contacts, faucetAddress, shown);
}

// A contact's name and the payment request it is paid by, read as Send
// reads one; the request decides the address the contact is kept under,
// which must not be another contact's, nor may the name (a link could
// otherwise bring in a second "Alice" paying someone else).
function ContactForm({ contact, contacts, nameContacts = contacts, nameField, onSave, onDelete, onBack }) {
  const [name, setName] = useState(contact.name ?? "");
  const [request, setRequest] = useState(contact.request ?? "");
  const [nameError, setNameError] = useState("");
  const [requestError, setRequestError] = useState("");
  const [busy, setBusy] = useState(false);
  // A contact link brings its name too, unless one is typed already.
  const take = (value) => {
    const card = contactFromLink(value);
    if (card?.name && !name.trim()) setName(card.name);
    setRequest(card ? card.request : value);
    setRequestError("");
  };
  // Whether another contact than the one at `address` has this name.
  const taken = (address) =>
    Object.entries(nameContacts).some(
      ([other, c]) => other !== address && other !== contact.address && c.name?.trim().toLowerCase() === name.trim().toLowerCase(),
    );
  const save = async () => {
    const text = normalizeScannedPayment(request);
    if (!name.trim()) return setNameError("Give the contact a name");
    const clash = () => setNameError(`Another contact is called ${name.trim()}`);
    // A contact kept with no request: one of this wallet's own addresses,
    // named in Activity, or a payee whose request was cleared.
    if (!text && contact.address) {
      if (taken(contact.address)) return clash();
      return onSave(contact.address, { name: name.trim(), request: undefined });
    }
    setBusy(true);
    let parsed;
    try {
      parsed = await wallet.parseRequest(text);
    } catch {
      setRequestError("Not a payment request");
    }
    setBusy(false);
    if (!parsed) return;
    const other = parsed.address !== contact.address && contacts[parsed.address]?.name;
    if (other) return setRequestError(`This is ${other}'s request`);
    if (taken(parsed.address)) return clash();
    onSave(parsed.address, { name: name.trim(), request: text });
  };
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        save();
      }}
      className="flex flex-col gap-1"
    >
      <FloatingLabelInput
        label="Name"
        value={name}
        inputRef={nameField}
        onChange={(value) => {
          setName(value);
          setNameError("");
        }}
        maxLength={40}
        autoComplete="off"
        hint={nameError}
        invalid={!!nameError}
      />
      <FloatingLabelInput
        label="Contact link or payment request"
        value={request}
        onChange={take}
        autoComplete="off"
        autoCapitalize="off"
        autoCorrect="off"
        spellCheck={false}
        hint={requestError}
        invalid={!!requestError}
        trailing={
          request ? (
            <PressDepth depth={2} aria-label="Clear payment request" onClick={() => setRequest("")} className="h-6! w-6! px-0!">
              <Icon path={CLOSE_ICON} className="size-[12px]" />
            </PressDepth>
          ) : (
            navigator.clipboard?.readText && (
              <PasteButton onPaste={(text) => take(contactFromLink(text) ? text : normalizeScannedPayment(text))} />
            )
          )
        }
      />
      <div className="flex gap-2 pt-1">
        <PressDepth type="submit" disabled={busy}>
          Save
        </PressDepth>
        {contact.address && <PressDepth onClick={onDelete}>Delete</PressDepth>}
        <PressDepth onClick={onBack} wrapperClassName="ml-auto">
          Back
        </PressDepth>
      </div>
    </form>
  );
}

// This wallet's contact card as a link to this app, for any messenger, and
// its QR: the name given here and a request for any amount, on an address
// of its own that this wallet keeps pulling. The card is kept in this
// browser (`CARD_KEY`), so a link forwarded on keeps reaching this wallet.
function MyContact({ onBack }) {
  const initialOwner = useRef(metadata.identity).current;
  const storage = useRef(null);
  const card = useRef(null);
  const issued = useRef(null);
  const issuing = useRef(null);
  const [name, setName] = useState("");
  const currentName = useRef("");
  const editedName = useRef(false);
  const mounted = useRef(true);
  const [load, setLoad] = useState({ retry: false });
  const loadVersion = useRef(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  // The card as handed out, with its courier and contact key.
  const [shared, setShared] = useState("");
  const link = shared && contactUrl(shared, name);
  // By the card, not the link: a new name is the same card.
  const offered = useOffered(shared);
  const copier = useCopyToClipboard();
  const { status } = copier;
  const copy = (text) => handOut(card.current?.request, offered, (checked) => copier.copy(text, offered, checked));
  const canShare = !!navigator.share && matchMedia("(pointer: coarse)").matches;
  const reload = (retry = false) => {
    loadVersion.current++;
    setShared("");
    setLoad({ retry });
  };
  useEffect(() => wallet.subscribeEvents((event) => {
    if (event.type === "wallet_changed" || event.type === "wallet_reloaded") reload();
  }), []);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    let live = true;
    const version = loadVersion.current;
    const current = () => live && version === loadVersion.current;
    setBusy(true);
    setError(null);
    (async () => {
      await opened;
      // Retry activation under the SDK lock too, so a recovered browser
      // store does not depend on a background refresh to become usable.
      if (load.retry) await wallet.cleanupMetadata();
      if (!current()) return;
      const owner = initialOwner ?? metadata.identity;
      if (!metadata.isCurrent(owner)) return;
      const bound = metadata.bind(owner);
      // Initial loading is not a wallet replacement. Read its actual saved
      // card before issuing an address, including when mounted before WASM.
      let saved = JSON.parse(bound.getItem(CARD_KEY) ?? "null");
      const check = await wallet.checkStored();
      if (!current()) return;
      if (check.owner !== owner) throw new Error("Your contact card changed; please retry");
      const stale = saved && !check.holds(saved.request) ? saved.request : null;
      if (!saved || stale !== null) {
        // Retain an issued address if its first save fails, so retrying the
        // card does not consume another address unless the wallet lost it.
        if (issued.current && !check.holds(issued.current.request)) issued.current = null;
        if (!issued.current) {
          issuing.current ??= wallet.createRequest(0, "").then((request) => {
            issued.current = { request };
          }).finally(() => { issuing.current = null; });
          await issuing.current;
        }
        if (!current()) return;
      }
      // Recheck and install under the wallet lock: another tab may have
      // saved a card while issuance waited. An unreadable card is never
      // treated as a missing card, either here or on an explicit retry.
      saved = await bound.transact((view) => {
        const existing = JSON.parse(view.getItem(CARD_KEY) ?? "null");
        const next = existing && existing.request !== stale ? existing : issued.current && { ...existing, ...issued.current };
        if (!next) throw new Error("Your contact card changed; please retry");
        const updated = editedName.current ? { ...next, name: currentName.current.trim() } : next;
        if (!existing || JSON.stringify(updated) !== JSON.stringify(existing)) view.setItem(CARD_KEY, JSON.stringify(updated));
        return updated;
      });
      if (!current()) return;
      storage.current = bound;
      card.current = saved;
      issued.current = null;
      if (!editedName.current) {
        currentName.current = saved.name ?? "";
        setName(currentName.current);
      }
      const request = await wallet.contactRequest(saved.request);
      if (!request) throw new Error("Your contact card changed; please retry");
      bound.getItem(CARD_KEY); // A replaced wallet invalidates this binding.
      if (current()) setShared(request);
    })().catch((failure) => {
      if (current()) setError({ stage: "load", message: uiError(failure, "Your contact card could not be loaded") });
    }).finally(() => { if (current()) setBusy(false); });
    return () => void (live = false);
  }, [load]);
  const changeName = (value) => {
    editedName.current = true;
    currentName.current = value;
    setName(value);
    if (!card.current) return;
    const request = card.current.request;
    storage.current.transact((view) => {
      const saved = JSON.parse(view.getItem(CARD_KEY) ?? "null");
      if (saved?.request !== request) throw new Error("Your contact card changed; please retry");
      view.setItem(CARD_KEY, JSON.stringify({ ...saved, name: currentName.current.trim() }));
    }).then(() => {
      if (mounted.current) setError((previous) => previous?.stage === "save" ? null : previous);
    }).catch((failure) => {
      if (mounted.current) setError({ stage: "save", message: uiError(failure, "Your name could not be saved") });
    });
  };
  return (
    <div className="flex flex-col gap-2">
      <FloatingLabelInput
        label="Your name"
        value={name}
        onChange={changeName}
        maxLength={40}
        autoComplete="off"
      />
      {error && (
        <div role="alert" className="flex flex-col gap-2 text-[12.5px] leading-snug">
          <p>{error.stage === "save" ? "Contact name not saved." : "Contact card unavailable."} {error.message}</p>
          <PressDepth onClick={() => reload(true)} disabled={busy}>Retry contact card</PressDepth>
        </div>
      )}
      <div className="flex flex-col items-center gap-2.5 pt-1">
        <QrCanvas text={link} onClick={() => link && copy(link)} label="Copy contact link" size={200} />
        <div className="flex items-center whitespace-nowrap text-[12.5px]">
          {canShare ? (
            <TextAction
              icon={SHARE_ICON}
              disabled={!link}
              onClick={() => handOut(card.current?.request, offered, () => navigator.share({ url: link }).catch(() => {}))}
            >
              Share
            </TextAction>
          ) : (
            <TextAction icon={status === "copied" ? CHECK_ICON : COPY_ICON} onClick={() => link && copy(link)} disabled={!link}>
              {status === "copied" ? "Copied" : "Copy"}
            </TextAction>
          )}
        </div>
      </div>
      <PressDepth onClick={onBack} wrapperClassName="self-end">
        Back
      </PressDepth>
    </div>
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

// A mode's place in Send, so a change of mode slides forward (from the
// right) or back.
const SEND_ORDER = { to: 0, pad: 1, scan: 2, gift: 2, unlock: 2, link: 3 };

// Filtering a draft keeps its selected survivor, or the next surviving
// payment when that selection was removed. An empty draft starts afresh.
function filterSendDraft(saved, keep) {
  if (!saved) return null;
  const list = saved.list.filter(keep);
  if (!list.some((p) => p.address)) return null;
  if (list.length === saved.list.length) return saved;
  const selected = list.findIndex((p) => p.id === saved.list[saved.at].id);
  const next = saved.list.slice(0, saved.at).filter(keep).length;
  return { ...saved, list, at: selected < 0 ? Math.min(next, list.length - 1) : selected };
}

// Send, in two steps: first who to pay (a payment request pasted or
// scanned, or a contact), then the amount on the number pad, and slide to
// send. + beside 0 keeps that payment and begins again for another; the
// payments kept are listed over the pad, every one paid by the slide. Or,
// for a gift, the amount alone, and the link it makes. The contacts' two
// actions go in the row above the tab bar (`foot`, which `onFoot` asks for).
// The payments scheduled when Send last closed (`draft`, a ref the App
// keeps) come back, unless Send opens with a request of its own.
function SendFlow({ start, draft, balance, price, header, foot, onFoot, contacts, faucetAddress, onContact, onSend, onGift, onGiftLink, onDone, onUnlocked }) {
  const reduced = useReducedMotion();
  const [restored] = useState(() => (!start.address && !start.withdraw && !start.unlock && draft.current) || null);
  // "to" (the first step), "pad" (the second), "scan", "gift" (the pad
  // making a gift), "link" (the gift made) or "unlock" (the post that
  // unlocks withdrawals), and the side the view it brought came in from.
  const [view, setView] = useState({ mode: start.unlock ? "unlock" : start.address || restored?.list[restored.at].address ? "pad" : "to", side: 1 });
  const { mode, side } = view;
  // The withdrawal waiting on the post step, as an attempt of its own
  // (each slide that opens the step makes a new one): claimed,
  // synchronously, by the first check of that attempt to answer, and
  // dropped by any navigation or by Send leaving, so no later answer, and
  // no answer from an earlier attempt, can send it.
  const awaitingPost = useRef(start.unlock ? {} : null);
  const move = (next) => setView((v) => ({ mode: next, side: reduced ? 0 : SEND_ORDER[next] < SEND_ORDER[v.mode] ? -1 : 1 }));
  // Navigation abandons the read that belonged to the previous view.
  const cancelRead = () => {
    reads.current += 1;
    dropPending();
    setReading(false);
  };
  const go = (next) => {
    cancelRead();
    awaitingPost.current = null;
    if (mode === "gift" || next === "gift") {
      amount.set(0);
      setAddress("");
      setRecipient(null);
      setRequested(null);
      setStatus("");
    }
    setSendError("");
    move(next);
  };
  // What the bridge pays, with this wallet's identity as `owner`, once a
  // Bitcoin address is on the pad; null until it answers.
  const [bridge, setBridge] = useState(null);
  // The gift link being made, a promise.
  const [gift, setGift] = useState(null);
  const [address, setAddress] = useState(start.address || restored?.list[restored.at].address || "");
  // Payment links retain `link` after their request arrives; `waiting`
  // means confirmation must hand the in-flight request to the sender.
  const [recipient, setRecipient] = useState(null);
  const [recipientError, setRecipientError] = useState("");
  // A contact link opened, scanned or pasted, offered to the contacts to save.
  const [offer, setOffer] = useState(start.contact ?? null);
  const [contactOpen, setContactOpen] = useState(false);
  // The contact being edited, {} for a new one, or null for the card.
  const [editing, setEditing] = useState(null);
  const nameField = useRef(null);
  const typedField = useRef(null);
  // Older wallet addresses retain their Activity labels, but only this
  // wallet's Faucet belongs among its contacts.
  const listedContacts = withoutRetiredFaucets(contacts, faucetAddress);
  const named = namedContacts(listedContacts);
  const contactView = editing ? (editing.address ? "edit" : "add") : "card";
  // A request or list entered manually, or a pasted list being corrected.
  const [typing, setTyping] = useState(false);
  const [typed, setTyped] = useState("");
  // Null means the editor is accepting either a single request or a list.
  const [listErrors, setListErrors] = useState(null);
  // A payment link's request, while it is on its way; one given up on, or
  // left behind when Send closes, stops being watched for.
  const pending = useRef(null);
  const attempt = useRef(null);
  const dropPending = () => {
    pending.current?.stop();
    pending.current = null;
  };
  const reads = useRef(0);
  // The read that may still land as a list. A list is built from the draft
  // as it stood when its read began, so removing a payment abandons it.
  const listRead = useRef(null);
  const [reading, setReading] = useState(false);
  useEffect(() => () => {
    if (attempt.current) attempt.current.closed = true;
    reads.current += 1;
    dropPending();
  }, []);
  // The pad's spacer, and the payments list over the top section down to it.
  const room = useRef(null);
  const frame = useRef(null);
  const [listHeight, setListHeight] = useState(undefined);
  const [status, setStatus] = useState("");
  const [requested, setRequested] = useState(null);
  const [submitting, setSubmitting] = useState(false);
  const [sendError, setSendError] = useState("");
  const [confirmation, setConfirmation] = useState(0);
  // The slide control now on screen. A pointer drag outlives the control
  // it began on, and its release still calls that control's `confirm`.
  const control = useRef(confirmation);
  control.current = confirmation;
  // Every payment the slide makes, all on one sigil: `[{ id, address,
  // amount, recipient, queued? }]`, with a queue ID on a payment opened
  // from Activity. The one at `at` is on the pad (or being chosen on the
  // first step); its entry is updated when the pad moves on.
  const ids = useRef(restored ? Math.max(...restored.list.map((p) => p.id)) + 1 : 1);
  const fresh = () => ({ id: ids.current++, intent: {}, address: "", amount: 0, recipient: null, kept: false });
  const [payments, setPayments] = useState(() => restored?.list ?? [{ ...fresh(), queued: start.queued }]);
  const [at, setAt] = useState(restored?.at ?? 0);
  const many = payments.length > 1;
  const others = payments.reduce((sum, p, i) => (i === at ? sum : sum + p.amount), 0);
  const present = useIsPresent();
  useEffect(() => {
    if (!present) {
      if (attempt.current) attempt.current.closed = true;
      awaitingPost.current = null;
      cancelRead();
    }
  }, [present]);
  useEffect(() => () => { awaitingPost.current = null; }, []);

  // Accepting the handoff starts the short transition to Activity. The
  // wallet operation and a payment link's wait continue in App, rather
  // than holding this pad until the network answers.
  useEffect(() => {
    if (!submitting || !present) return;
    const current = attempt.current;
    const timer = setTimeout(() => {
      current.closed = true;
      onDone();
    }, 450);
    return () => clearTimeout(timer);
  }, [submitting, present]);

  const exceeds = (value) => balance !== null && value + others > balance;
  // A request that names its amount fixes the pad.
  const amount = useAmount({ price, initial: start.amount, limit: exceeds, fixed: requested !== null });
  const { sats, shake } = amount;

  // A terminal read failure gives recipient selection back its controls.
  // Clearing the wait invalidates every local callback attached to it. A
  // payment link that expired or read badly is unusable (`clear`), so its
  // address and amount go; any other payee keeps them, since the same read
  // may succeed next time (a bridge that could not be reached).
  const failRead = (message, read, { clear = false } = {}) => {
    if (read !== reads.current) return false;
    dropPending();
    setReading(false);
    setRecipient(null);
    setRequested(null);
    if (clear) {
      setAddress("");
      amount.set(0);
    }
    setStatus("");
    setSendError("");
    setRecipientError(message);
    move("to");
    return false;
  };

  // The view owns a link only before handoff, or after an established
  // no-payment rejection returns it for retry. Reattaching to the same
  // promise also handles a request that arrived during that handoff.
  const watchLink = (arriving, read, fail, linkSource) => {
    pending.current = arriving;
    arriving.then(async (invoice) => {
      if (read !== reads.current || pending.current !== arriving) return;
      try {
        const request = await wallet.parseRequest(invoice);
        if (read !== reads.current || pending.current !== arriving) return;
        setAddress(invoice);
        setRecipient({ ...request, link: true, linkSource });
        if (request.amount) {
          setRequested(Number(request.amount));
          amount.set(Number(request.amount));
          // The request has set the amount under a slide that may already
          // be under way. A fresh control ends a key hold, and `confirm`
          // refuses a drag released on the old one, so nothing is sent
          // except by a slide begun on the amount now shown.
          setConfirmation((value) => value + 1);
        }
      } catch {
        fail("Not a payment request");
      }
    }, (e) => {
      if (read === reads.current && pending.current === arriving) fail(uiError(e, "This payment link has expired"));
    });
  };

  // Read what was typed, pasted or scanned: a payment link or a request.
  // One that reads moves on to the pad (true); one that does not stays on
  // the first step with the reason (false).
  const resolve = async (value, { preserve = false, singleLink = false, linkSource, read = ++reads.current } = {}) => {
    dropPending();
    setReading(true);
    setRecipientError("");
    setRequested(null);
    setStatus("");
    setSendError("");
    if (!preserve) {
      amount.set(0);
      setPayments((list) => list.map((p, i) => i === at ? { ...p, intent: {}, queued: undefined, kept: false, pasted: false } : p));
    }
    const fail = (message) => failRead(message, read);
    // A gift link is swept into this wallet, as when it is opened.
    const gift = giftFromLink(value);
    if (gift) {
      setAddress("");
      setRecipient(null);
      setReading(false);
      onGiftLink(gift);
      onDone();
      return true;
    }
    const link = payLinkRoom(value);
    if (link) {
      const source = String(value).trim();
      setAddress(source);
      setRecipient({ link: true, waiting: true, linkSource: source });
      setReading(false);
      move("pad");
      const arriving = awaitPaymentLink(link);
      watchLink(arriving, read, (message) => failRead(message, read, { clear: true }), source);
      return true;
    }
    const card = contactFromLink(value);
    if (card) setOffer(card);
    const normalized = normalizeScannedPayment(value);
    setAddress(normalized);
    setRecipient(null);
    if (!normalized) return fail(start.withdraw ? WITHDRAW_PROMPT : "Enter a payment request");
    // Bitcoin addresses, BOLT11 invoices and Lightning addresses withdraw
    // through the bridge. An address is resolved to what its service takes
    // now, and asked for an invoice only once the amount is confirmed.
    const named = wallet.withdrawals.available ? lightningAddress(normalized) : null;
    const lightning = !!named || isLightningInvoice(normalized);
    if (wallet.withdrawals.available && (lightning || (await wallet.withdrawals.isAddress(normalized).catch(() => false)))) {
      if (read !== reads.current) return;
      let invoice = null;
      if (named) {
        try {
          invoice = await resolveLightningAddress(named, { bridge: wallet.withdrawals.bridge });
        } catch (e) {
          if (read !== reads.current) return;
          return fail(uiError(e, `Could not reach ${named}`));
        }
        if (read !== reads.current) return;
      } else if (lightning) {
        try {
          invoice = await wallet.withdrawals.invoice(normalized);
        } catch (e) {
          if (read !== reads.current) return;
          return fail(uiError(e, "Use an unexpired Lightning invoice"));
        }
        if (read !== reads.current) return;
        // An invoice naming its amount fixes it, as a request does. The
        // bridge pays whole sats.
        if (invoice.amount_msat != null) {
          if (invoice.amount_msat % 1000) return fail("Use a Lightning invoice for whole sats, or one with no amount");
          setRequested(invoice.amount_msat / 1000);
          amount.set(invoice.amount_msat / 1000);
        }
      }
      setRecipient({ withdraw: invoice?.invoice ?? invoice?.address ?? normalized, lightning: invoice });
      // Details read again (a Lightning address's, after they changed)
      // replace the slide control, so a slide begun before they arrived
      // cannot confirm details its holder has not seen.
      setConfirmation((value) => value + 1);
      setStatus("From a demo pool, while it lasts");
      setBridge(null);
      setReading(false);
      move("pad");
      wallet.withdrawals.status().then(
        async (status) => {
          if (read !== reads.current) return;
          if (lightning && !status.lightning) {
            return fail("This bridge does not support Lightning withdrawals");
          }
          if (lightning && !named) {
            try {
              const checked = await wallet.withdrawals.invoice(invoice.invoice, status.lightning.network);
              if (read !== reads.current) return;
              setRecipient({ withdraw: checked.invoice, lightning: checked });
            } catch (e) {
              if (read !== reads.current) return;
              return fail(uiError(e, "This Lightning invoice is for another network"));
            }
          }
          // The wallet that answered: everything after is asked of it, and
          // refused if another has been installed since.
          const owner = status.owner;
          // What the wallet knows of the kept tokens is known here before
          // the next one is chosen: those its withdrawals used, and one an
          // earlier withdrawal reserved and never used.
          if (status.gate) await settleWithdrawalTokens(owner, status.gate).catch(() => {});
          if (read === reads.current) setBridge(status);
        },
        (e) => {
          if (read !== reads.current) return;
          fail(uiError(e, "The bridge cannot be reached"));
        },
      );
      return true;
    }
    if (read !== reads.current) return;
    // Opened for a withdrawal: only a supported payout destination passes.
    if (start.withdraw) {
      return fail(WITHDRAW_PROMPT);
    }
    try {
      const request = await wallet.parseRequest(normalized);
      if (read !== reads.current) return;
      // A request naming its amount fixes it; the slide still confirms.
      const fixed = request.amount ? Number(request.amount) : null;
      if (fixed) {
        setRequested(fixed);
        amount.set(fixed);
      }
      setRecipientError("");
      setRecipient(singleLink ? { ...request, link: true, linkSource } : request);
      setReading(false);
      move("pad");
      return true;
    } catch (e) {
      if (read !== reads.current) return;
      return fail("Not a payment request");
    }
  };

  const loadUnlock = async () => {
    const read = ++reads.current;
    setReading(true);
    setRecipientError("");
    try {
      const status = await wallet.withdrawals.status();
      if (read !== reads.current) return;
      if (!status.gate) return onDone();
      await settleWithdrawalTokens(status.owner, status.gate).catch(() => {});
      if (read === reads.current) setBridge(status);
    } catch (e) {
      if (read === reads.current) setRecipientError(uiError(e, "The bridge cannot be reached"));
    } finally {
      if (read === reads.current) setReading(false);
    }
  };

  useEffect(() => {
    if (start.address) resolve(start.address, { preserve: true, singleLink: !!start.link, linkSource: start.link ?? undefined });
    else if (restored) show(restored.at, restored.list);
    // Opened to unlock a waiting withdrawal: the post step at once, for the
    // wallet that answers.
    if (start.unlock) {
      loadUnlock();
    }
  }, []);

  useEffect(() => {
    if (!offer) return;
    setEditing(offer);
    setContactOpen(true);
    setOffer(null);
  }, [offer]);

  useEffect(() => {
    onFoot(mode === "to" && !start.withdraw);
  }, [mode]);

  // The list's height: from the top of the top section to 8px above the
  // amount line, which the spacer's bottom is.
  useLayoutEffect(() => {
    if (mode !== "pad") return;
    const measure = () => {
      const pane = room.current?.getBoundingClientRect();
      const top = frame.current?.getBoundingClientRect();
      if (pane && top) setListHeight(Math.round(pane.bottom - top.top - 8));
    };
    measure();
    const watch = new ResizeObserver(measure);
    if (room.current) watch.observe(room.current);
    if (frame.current) watch.observe(frame.current);
    return () => watch.disconnect();
  }, [mode, header]);

  // The form's name field focused in the tap that opens it, keyboard and
  // all: iOS raises the keyboard only for a focus within the tap.
  const edit = (contact) => {
    cancelRead();
    flushSync(() => {
      setEditing(contact);
      setContactOpen(true);
    });
    nameField.current?.focus({ preventScroll: true });
  };

  // Focus in the tap so iOS brings up the keyboard and its paste menu.
  const paste = () => {
    cancelRead();
    flushSync(() => {
      setRecipientError("");
      setSendError("");
      setTyped("");
      setListErrors(null);
      setTyping(true);
    });
    typedField.current?.focus({ preventScroll: true });
  };

  // Check the payee on the pad: false, with the reason shown, when it
  // cannot be paid (`together`: with others on one sigil).
  const ready = (together = many) => {
    if (reading) {
      shake();
      return false;
    }
    if (recipient?.link && together) {
      setStatus("A payment link is paid on its own");
      shake();
      return false;
    }
    if (recipient?.withdraw && together) {
      setStatus("A withdrawal is made on its own");
      shake();
      return false;
    }
    if (!recipient) {
      if (!recipientError) setRecipientError("Enter a payment request");
      go("to");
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
    if (recipient.withdraw) {
      if (recipient.lightning && Number(recipient.lightning.expires_at) <= Date.now() / 1000) {
        failRead("This Lightning invoice has expired. Paste a new one", reads.current);
        return false;
      }
      // The bridge's limits are checked before any coin is made: a coin it
      // will not pay is spent all the same.
      const refusal = bridge ? withdrawalRefusal(bridge, sats, formatBtc) || lightningAddressRefusal(recipient.lightning, sats, formatBtc) : "Checking the bridge";
      if (refusal) {
        setStatus(refusal);
        shake();
        return false;
      }
    }
    return true;
  };

  // The payments with the pad's own taken in.
  const withPad = (kept = false) => payments.map((p, i) => (i === at ? { ...p, address, amount: sats, recipient, kept } : p));

  // What Send leaves behind for next time: the payments as they stand,
  // unless they were sent or none has a payee yet. Kept current after every
  // render, since a Send opened again while this one slides away reads it
  // during its first render, before this one is gone.
  useEffect(() => {
    if (!present) return;
    const leaving = submitting ? null : { list: withPad(), at };
    draft.current = leaving?.list.some((p) => p.address) ? leaving : null;
  });

  // The payments as they stand, for the list: the pad's own as it is, and
  // on the first step the one being chosen as it was kept, if it was.
  const standing = withPad();
  const listed = standing.map((p, i) => ({ ...p, i })).filter((p) => p.address && (p.recipient || p.kept));

  // Put payment `i` on the pad. Pasted requests have already been parsed
  // for this network. Other entries follow the usual recipient read.
  const show = (i, list) => {
    setPayments(list);
    setAt(i);
    reads.current += 1;
    dropPending();
    setRecipientError("");
    setStatus("");
    setSendError("");
    setRequested(null);
    setRecipient(null);
    const payment = list[i];
    setAddress(payment.address);
    amount.set(payment.amount);
    move(payment.address ? "pad" : "to");
    setConfirmation((value) => value + 1);
    if (payment.pasted && payment.recipient) {
      setRecipient(payment.recipient);
      setRequested(payment.recipient.amount == null ? null : Number(payment.recipient.amount));
      setReading(false);
    } else if (payment.address) {
      resolve(payment.address, { preserve: true, singleLink: !!payment.recipient?.link, linkSource: payment.recipient?.linkSource });
    } else {
      setReading(false);
    }
  };

  // Whether text is something Send would take on its own: a link, a Glass
  // request or address, or a withdrawal destination, each by the parser
  // that reads it. Text marked as a request by its scheme counts even when
  // it does not read, so a mistyped one is shown for correction.
  const readsAsRecipient = async (piece) => {
    if (/^(https?:\/\/|(web\+)?scsv:|bitcoin:|lightning:)/i.test(piece)) return true;
    // A gift is recognised by its fragment alone, as the single read does.
    if (giftFromLink(piece)) return true;
    try {
      if ((await wallet.parseRequest(piece))?.address) return true;
    } catch {}
    if (!wallet.withdrawals.available) return false;
    if (lightningAddress(piece)) return true;
    try {
      // The prefix only chooses the parser. The parser also refuses an
      // invoice that has expired or is for another network, which is an
      // invoice all the same and must stay in view: one it refuses still
      // counts when it is written as an invoice is, which no name is.
      if (isLightningInvoice(piece)) return BOLT11_FORM.test(piece) || !!(await wallet.withdrawals.invoice(piece));
      return !!(await wallet.withdrawals.isAddress(piece));
    } catch {
      return false;
    }
  };

  const submitRequests = async (text, { editingList = false } = {}) => {
    const read = ++reads.current;
    // One request to an entry, numbered as the editor lists them.
    const entries = (source) => {
      const { done, draft } = listParts(source);
      return [...done, draft.trim()].filter(Boolean).map((value, n) => ({ value, line: n + 1 }));
    };
    let lines = entries(text);
    // A Bitcoin URI or contact link keeps its own commas, unless a piece
    // after one is a recipient by the parsers Send reads with. Then the
    // text was a list, and is read as one: its pieces become entries, so
    // none is lost in a label or a name.
    if (standaloneEntry(text) && text.includes(",")) {
      const pieces = text.split(",").map((piece) => piece.trim()).filter(Boolean);
      const further = await Promise.all(pieces.slice(1).map(readsAsRecipient));
      if (read !== reads.current) return;
      if (further.some(Boolean)) {
        text = pieces.join("\n");
        lines = entries(text);
      }
    }
    const single = async () => {
      listRead.current = null;
      setListErrors(null);
      setTyping(false);
      // The entry itself: a comma or line break typed after it is no part of it.
      const resolved = await resolve(lines[0]?.value ?? "", { read });
      if (resolved === false && read === reads.current) {
        setListErrors(editingList ? [] : null);
        setTyping(true);
      }
    };
    if (!editingList && lines.length < 2) return single();

    listRead.current = read;
    setReading(true);
    setRecipientError("");
    setSendError("");
    setListErrors([]);
    const existing = payments.filter((p, i) => i !== at && p.recipient);
    const seen = new Set(existing.map((p) => p.recipient.address));
    const unread = (line) => ({ line, error: "Use a Glass payment request", unread: true });
    const row = async (request, line) => {
      try {
        const recipient = request && await wallet.parseRequest(request);
        if (!recipient?.address) return unread(line);
        const fixed = Number(recipient.amount ?? 0);
        if (recipient.amount != null && (!Number.isSafeInteger(fixed) || fixed <= 0)) {
          return { line, error: "Invalid requested amount" };
        }
        return { line, address: request, recipient, amount: fixed };
      } catch {
        return unread(line);
      }
    };
    const parsed = await Promise.all(lines.map(({ value, line }) => row(ordinaryListRequest(value), line)));
    if (read !== reads.current) return;
    // A list corrected down to one line that is no ordinary request is
    // read as a request entered on its own would be.
    if (parsed.length === 1 && parsed[0].unread) {
      // A contact link carries an ordinary request: it joins the draft as
      // a list row, checked for a repeated recipient here and at the
      // slide, and its contact is offered as usual.
      const source = lines[0].value;
      const wrapped = await row(normalizeScannedPayment(source), lines[0].line);
      if (read !== reads.current) return;
      if (wrapped.unread) {
        // A payment link, gift or withdrawal. One that does not read
        // comes back to the field, still as a list being corrected: the
        // next attempt is checked against the draft, and its text is
        // kept if it fails too.
        return single();
      }
      parsed[0] = wrapped;
      const card = !wrapped.error && !seen.has(wrapped.recipient.address) && contactFromLink(source);
      if (card) setOffer(card);
    }
    setReading(false);

    const errors = [];
    for (const row of parsed) {
      if (row.error) errors.push({ entry: row.line, message: row.error });
      else if (seen.has(row.recipient.address)) errors.push({ entry: row.line, message: "Duplicate recipient" });
      else seen.add(row.recipient.address);
    }
    if (errors.length) {
      setTyped(text);
      setListErrors(errors);
      setTyping(true);
      return;
    }

    const imported = parsed.map(({ address, recipient, amount }) => ({
      ...fresh(), address, recipient, amount, kept: amount > 0, pasted: true,
    }));
    const first = imported.findIndex((p) => !p.amount);
    setTyping(false);
    show(existing.length + Math.max(0, first), [...existing, ...imported]);
  };

  // The request editor: each entry finished by a comma or a line break is
  // shown as a bubble that can be removed, with the one being typed after
  // them. `typed` stays the whole text, one entry to a line.
  const { done: entered, draft: entering } = listParts(typed);
  const editEntries = (entries, draft) => {
    cancelRead();
    setTyped([...entries, draft].join("\n"));
    setRecipientError("");
    setListErrors((errors) => errors && []);
  };

  // +: the payment on the pad is kept, and a new one is begun.
  const addAnother = () => {
    if (!ready(true)) return;
    const list = [...withPad(true), fresh()];
    show(list.length - 1, list);
  };

  // A payment listed, tapped: it comes onto the pad to check or change,
  // once the one on the pad can be paid. Pasted rows are already parsed,
  // so they can be reviewed in any order while their amounts are filled in.
  // From recipient selection, choosing another row drops the active draft.
  const pick = (i) => {
    if (mode === "pad") {
      if (i === at) return;
      if (payments[at].pasted && recipient?.address) {
        show(i, withPad(sats > 0));
        return;
      }
      if (!ready(true)) return;
      show(i, withPad(true));
      return;
    }
    if (i === at) return show(i, withPad());
    // The active draft has not passed ready(true). A failed read cannot
    // promote a link, withdrawal or incomplete request into kept payments.
    const list = withPad().filter((_, j) => j !== at);
    show(i > at ? i - 1 : i, list);
  };

  // ×: the payment listed is dropped; the pad's own gives way to the next.
  const drop = (i) => {
    const list = withPad().filter((_, j) => j !== i);
    if (i !== at) {
      // A pending list must not restore a payment removed during its read.
      // A single request being read replaces only the active payment.
      if (mode === "to" && listRead.current === reads.current) cancelRead();
      // A refusal of the batch as it was gives way to its new total, and
      // a slide begun on that batch cannot confirm the one left.
      setStatus("");
      setConfirmation((value) => value + 1);
      setPayments(list);
      if (i < at) setAt(at - 1);
      return;
    }
    if (!list.length) list.push(fresh());
    show(Math.min(at, list.length - 1), list);
  };

  // Pay the gift account; the link shows once the payment is made.
  const makeGift = () => {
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
    setGift(onGift(sats));
    go("link");
    return true;
  };

  // A refusal can retire queue rows while this pad is still open. These
  // survivors already passed the confirmation checks; preserve their
  // amounts and the current pad when its selected payment survives.
  const removeQueuedPayments = (removedQueued) => {
    if (!removedQueued?.length) return;
    const removed = new Set(removedQueued);
    const previous = { list: withPad(), at };
    const saved = filterSendDraft(previous, (p) => !removed.has(p.queued));
    if (saved?.list.length === previous.list.length) return;
    cancelRead();
    setRecipientError("");
    setStatus("");
    const list = saved?.list ?? [fresh()];
    const nextAt = saved?.at ?? 0;
    const next = list[nextAt];
    setPayments(list);
    setAt(nextAt);
    if (next.id !== previous.list[at].id) {
      setAddress(next.address);
      setRecipient(next.recipient);
      setRequested(next.recipient?.amount ? Number(next.recipient.amount) : null);
      amount.set(next.amount);
    }
    move(next.address ? "pad" : "to");
  };

  const dispatch = (payment, handoff = null) => {
    const current = { closed: false };
    attempt.current = current;
    setSendError("");
    const reject = (failure) => {
      if (current.closed || attempt.current !== current) return;
      current.closed = true;
      const { reason, removedQueued, payeeChanged } = typeof failure === "string" ? { reason: failure } : failure ?? {};
      removeQueuedPayments(removedQueued);
      if (handoff && removedQueued?.includes(payment.queued)) {
        // This wait belonged to the retired row, not its fresh replacement.
        handoff.stop();
      } else if (handoff) {
        const read = ++reads.current;
        watchLink(handoff, read, (message) => failRead(message, read, { clear: true }), recipient.linkSource);
      }
      setSubmitting(false);
      // A Lightning address whose payment details changed since the slide
      // is read again here, so the pad shows them as they are now, and
      // the next slide confirms those; until it answers there is nothing
      // to slide for.
      if (payeeChanged && payment.withdraw?.metadata != null) resolve(payment.withdraw.to, { preserve: true });
      setSendError(reason || "Could not send payment");
      setConfirmation((value) => value + 1);
    };
    const result = onSend(payment, reject);
    if (result?.accepted !== true) {
      reject({ ...result, reason: result?.reason || "Payment was not started" });
      return false;
    }
    if (current.closed) return false;
    if (handoff) {
      // App owns this wait now. Invalidate its local callbacks without
      // stopping the promise that the background sender is awaiting.
      reads.current += 1;
      pending.current = null;
    }
    setSubmitting(true);
    return true;
  };

  // A Lightning address's payment details (its description among them) go
  // with it as shown and confirmed here, and its invoice must match them.
  const withdrawal = () => ({ withdraw: { to: recipient.withdraw, amount: sats, gate: bridge.gate ?? null, owner: bridge.owner, ...(recipient.lightning?.address ? { metadata: recipient.lightning.metadata } : {}) } });

  // The post checked. Read through a ref when the check answers, so it
  // sees Send as it is then. Only the first answer while the withdrawal
  // still waits acts: after Back, Send closing, or an earlier answer, it
  // does nothing more (the tokens are kept for the next slide).
  const unlocked = useRef(null);
  const unlockFor = (attempt) => () => unlocked.current(attempt);
  unlocked.current = (attempt) => {
    if (!attempt || awaitingPost.current !== attempt) return;
    awaitingPost.current = null;
    // For a waiting withdrawal there is nothing more to do here: Activity
    // claims it with the new token.
    if (start.unlock) {
      onUnlocked?.();
      return onDone();
    }
    // The withdrawal the slide asked for goes out with the token just
    // earned, with no second slide. From the pad, where a refusal's reason
    // shows; an invoice that expired meanwhile moves on to the first step.
    go("pad");
    if (ready(false)) dispatch(withdrawal());
  };

  const confirm = () => {
    if (submitting) return false;
    // Called by a control since replaced: its payee and amount are stale.
    if (control.current !== confirmation) return false;
    if (!ready()) return false;
    if (!many) {
      if (recipient.withdraw) {
        // A bridge with a post gate takes one token with each withdrawal;
        // with none kept, the post that earns them comes first.
        if (bridge.gate && !withdrawalTokens.left(bridge.owner, bridge.gate)) {
          go("unlock");
          awaitingPost.current = {};
          return false;
        }
        return dispatch(withdrawal());
      }
      // The send waits for a link's request itself, so Send closing no longer stops it.
      const to = recipient.waiting ? pending.current : address;
      return dispatch({ address: to, retryAddress: recipient.linkSource || address, amount: sats, queued: payments[at].queued, intent: payments[at].intent }, recipient.waiting ? pending.current : null);
    }
    const batch = withPad(true);
    if (batch.some((p) => !p.kept || !p.amount || !p.recipient?.address || p.recipient.link || p.recipient.withdraw)) {
      setStatus(batch.some((p) => p.pasted && !p.amount) ? "Choose an amount for each payment" : "Check each payment before sending");
      shake();
      return false;
    }
    // A list refuses a repeated receiving address when it is read; one
    // added to its batch afterwards is refused here.
    const paid = new Set();
    if (batch.some((p) => p.pasted) && batch.some((p) => paid.size === paid.add(p.recipient.address).size)) {
      setStatus("Two payments have the same recipient");
      shake();
      return false;
    }
    return dispatch({ batch });
  };

  // A listed payment's name: its contact's, or the address it pays.
  const label = (p) => {
    if (p.recipient?.link) return "Payment link";
    if (p.recipient?.withdraw) return `${p.recipient.lightning ? "Lightning" : "Bitcoin"} · ${p.recipient.lightning?.address ?? shortAddress(p.recipient.withdraw)}`;
    const to = p.recipient?.address;
    return (to && contacts[to]?.name) || shortAddress(to || p.address);
  };

  // What its request is: the address it pays (its start and end), then the
  // courier its proof goes to and the payee's message.
  const details = (p) => {
    const request = p.recipient;
    if (request?.link && !request.address) return "Waiting for the request";
    // A withdrawal is made on its own, so the bridge is the pad's.
    if (request?.withdraw) {
      if (bridge && request.lightning?.address) {
        const { min, max } = lightningAddressRange(bridge, request.lightning);
        return `${formatBtc(min)} to ${formatBtc(max)} · routing fee covered`;
      }
      return bridge
        ? request.lightning ? "Choose how much to receive · routing fee covered" : `${formatBtc(bridge.min_value)}${bridge.max_value != null ? ` to ${formatBtc(bridge.max_value)}` : " or more"}, less the network fee`
        : "Checking the bridge";
    }
    if (!request?.address) return "";
    const via = request.courier ? hostOf(request.courier) : "No courier";
    return [shortAddress(request.address), via, request.memo && `“${request.memo}”`].filter(Boolean).join(" · ");
  };

  // The payments listed, in Activity's frame.
  const paymentList = (
    <div inert={submitting || undefined} className="no-scrollbar h-full overflow-y-auto rounded-[12px] border border-black dark:border-white">
      <AnimatePresence initial={false} mode="popLayout">
        {listed.map((p) => (
          <motion.div key={p.id} {...FADE} className="flex items-center gap-2 border-b border-black py-2 pl-3 pr-2 dark:border-white">
            <PressDepth
              depth={0}
              aria-label={`Change the payment to ${label(p)}`}
              onClick={() => pick(p.i)}
              wrapperClassName="min-w-0 flex-1"
              className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal!"
            >
              <span className={`w-full truncate text-[14px] ${p.i === at ? "font-bold" : "font-semibold"}`}>{label(p)}</span>
              <span className="w-full truncate text-[11.5px] tabular-nums">{details(p)}</span>
            </PressDepth>
            <div className="text-right tabular-nums">
              {p.pasted && !p.amount ? <div className="text-[12px]">Enter amount</div> : (
                <>
                  <div className={`text-[14px] text-red-600 dark:text-[#f44336] ${p.i === at ? "font-bold" : "font-medium"}`}>-{formatBtc(p.amount)}</div>
                  <div className="text-[12px] text-black dark:text-white">{formatUsd(p.amount, price)}</div>
                </>
              )}
            </div>
            <PressDepth depth={0} aria-label={`Remove the payment to ${label(p)}`} onClick={() => drop(p.i)} className="h-8! w-8! border-0! px-0!">
              <Icon path={CLOSE_ICON} className="size-[12px]" />
            </PressDepth>
          </motion.div>
        ))}
      </AnimatePresence>
    </div>
  );

  const top =
    mode === "pad" ? (
      <Slide key="pad-list" dir={side} className="absolute inset-0">
        <div ref={frame} className="absolute inset-x-0 top-0 z-10" style={{ height: listHeight }}>
          {paymentList}
        </div>
      </Slide>
    ) : mode === "to" ? (
      listed.length ? (
        <Slide key="to-list" dir={side} className="absolute inset-0">
          {paymentList}
        </Slide>
      ) : (
        <Slide key="balance" dir={side} className="absolute inset-0">
          <Balance balance={balance} usd={formatUsd(balance, price)} />
        </Slide>
      )
    ) : (
      // Above the body: on a short screen the steps and Back reach past
      // the header's box, and the pad below would take Back's presses.
      <Slide key={mode} dir={side} className="absolute inset-0 z-10 grid place-items-center pb-4">
        <div className="flex flex-col items-center gap-3">
          <Steps
            items={
              mode === "scan"
                ? ["Point the camera at a payment QR", "Pick the amount and slide to send"]
                : mode === "unlock"
                  ? ["Post on X with your code in it", "Paste the post's link below", start.unlock ? "Your waiting withdrawal is claimed" : "Your withdrawal goes out"]
                  : mode === "gift"
                    ? ["Pick the amount and slide to make a gift", "Send the link or QR to your friend", "Their wallet opens and takes the coins"]
                    : ["Send the link or show the QR", "Their wallet opens and takes the coins", "Treat the link like cash"]
            }
          />
          {mode === "gift" && <PressDepth onClick={() => go("to")}>Back</PressDepth>}
          {mode === "unlock" && <PressDepth onClick={() => {
            if (start.unlock) { cancelRead(); onDone(); }
            else go("pad");
          }}>Back</PressDepth>}
        </div>
      </Slide>
    );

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
          <AnimatePresence initial={false} mode="popLayout">
            {mode === "to" && (
              <motion.span key="contacts" {...FADE} className="flex w-full min-w-0 items-center justify-between gap-1">
                <TextAction
                  icon={SHARE_ICON}
                  onClick={() => {
                    cancelRead();
                    setEditing(null);
                    setContactOpen(true);
                  }}
                >
                  Share my contact
                </TextAction>
                <TextAction icon={ADD_ICON} onClick={() => edit({})}>
                  Add contact
                </TextAction>
              </motion.span>
            )}
          </AnimatePresence>,
          foot,
        )}
      <AnimatePresence initial={false} mode="popLayout" custom={side}>
        {mode === "to" && (
          <Slide key="to" dir={side} className="flex min-h-0 flex-1 flex-col">
            <div className={`grid gap-2 ${listed.length || start.withdraw ? "grid-cols-2" : "grid-cols-3"}`}>
              <PressDepth onClick={() => go("scan")} wrapperClassName="w-full" className="h-[84px]! w-full flex-col! gap-2! text-[13px]!">
                <Icon path={SCAN_ICON} className="size-[26px]" />
                Scan
              </PressDepth>
              <PressDepth onClick={paste} wrapperClassName="w-full" className="h-[84px]! w-full flex-col! gap-2! text-[13px]!">
                <Icon path={PASTE_ICON} className="size-[26px]" />
                Paste
              </PressDepth>
              {/* A gift is made on its own, not among payments kept, and
                  not when Send is opened for a withdrawal. */}
              {!listed.length && !start.withdraw && (
                <PressDepth onClick={() => go("gift")} wrapperClassName="w-full" className="h-[84px]! w-full flex-col! gap-2! text-[13px]!">
                  <Icon path={QR_ICON} className="size-[26px]" />
                  Gift
                </PressDepth>
              )}
            </div>
            {(start.withdraw || reading) && (
              <div className="flex items-center justify-between gap-2 pt-2 text-[12.5px]">
                {start.withdraw && <TextAction icon={EDIT_ICON} onClick={paste}>Enter address or invoice</TextAction>}
                {reading && <span role="status">Reading request…</span>}
              </div>
            )}
            <AnimatePresence initial={false}>
              {(recipientError || sendError) && (
                <Collapse key={recipientError || sendError}>
                  <p role="alert" className="pt-3 text-[12.5px] text-red-600 dark:text-red-400">{recipientError || sendError}</p>
                </Collapse>
              )}
            </AnimatePresence>
            {/* Opened for a withdrawal: an address is pasted or scanned. */}
            {!start.withdraw && (
              <div className="flex min-h-0 flex-1 flex-col pt-3">
                <ContactRows contacts={named} empty={named.length === 0} verb="Pay" onPick={(c) => resolve(c.request)} onEdit={edit} />
              </div>
            )}
          </Slide>
        )}
        {mode === "scan" && (
          <Slide key="scan" dir={side}>
            <Scanner
              onBack={() => go("to")}
              onResult={resolve}
              onCancel={(message) => {
                go("to");
                if (message) setRecipientError(message);
              }}
            />
          </Slide>
        )}
        {mode === "link" && (
          <Slide key="link" dir={side} className="flex flex-1 flex-col">
            <GiftQr gift={gift} onBack={() => go("to")} />
          </Slide>
        )}
        {mode === "unlock" && bridge?.gate && (
          <Slide key="unlock" dir={side} className="flex flex-1 flex-col">
            {/* Its checks answer for the attempt it was opened for. */}
            <UnlockWithdrawals bridge={bridge} onUnlocked={unlockFor(awaitingPost.current)} />
          </Slide>
        )}
        {mode === "unlock" && !bridge?.gate && (
          <Slide key="unlock-loading" dir={side} className="flex flex-1 flex-col items-center justify-center gap-3">
            {recipientError ? (
              <>
                <p role="alert" className="text-[12.5px] text-red-600 dark:text-red-400">{recipientError}</p>
                <PressDepth onClick={loadUnlock}>Retry</PressDepth>
              </>
            ) : <p role="status">Checking the bridge</p>}
          </Slide>
        )}
        {(mode === "pad" || mode === "gift") && (
          <Slide key="pad" dir={side} className="flex min-h-0 flex-1 flex-col justify-end">
            <div ref={room} className="min-h-0 flex-1">{reading && <p role="status">Reading request…</p>}</div>
            {sendError && <p role="alert" className="pb-2 text-[12.5px] text-red-600 dark:text-red-400">{sendError}</p>}
            <div inert={submitting || undefined}>
              {/* What a Lightning address's service says the payment is
                  for, in full: the slide confirms it, and its invoice must
                  carry exactly these details. */}
              {mode === "pad" && recipient?.lightning?.address && recipient.lightning.description && (
                <p aria-label="Payment description" className="mb-2 max-h-[4.5em] overflow-y-auto whitespace-pre-wrap break-words text-[11.5px] leading-snug">
                  “{recipient.lightning.description}”
                </p>
              )}
              {mode === "pad" && recipient?.lightning && !recipient.lightning.address && <p className="pb-2 text-[11px] leading-snug">Use a long-expiry invoice. If it expires before payout, the bridge operator must help recover your unpaid withdrawal.</p>}
              <AmountLine
                amount={amount}
                price={price}
                sub={
                  // With several payments, the total in place of the pad's
                  // other currency.
                  many ? (
                    <span className="truncate">
                      <Swap id={status || "many"}>{status || `${formatBtc(sats + others)} total`}</Swap>
                    </span>
                  ) : (
                    <span className="truncate">
                      {amount.inUsd ? formatBtc(sats) : formatUsd(sats, price) || "$0.00"}
                      {" · "}
                      <Swap id={status || "available"}>{status || (balance !== null ? `${formatBtc(balance)} available` : "")}</Swap>
                    </span>
                  )
                }
              />
              <Keypad onPress={amount.press} onAdd={mode === "pad" ? addAnother : undefined} />
              <div className="mt-2">
                <SlideToConfirm
                  key={confirmation}
                  // Nothing to slide for while the payee is being read.
                  disabled={mode === "pad" && reading}
                  onConfirm={mode === "gift" ? makeGift : confirm}
                  label={mode === "gift" ? "Slide to send a gift" : many ? `Slide to send ${payments.length} payments` : recipient?.withdraw ? "Slide to withdraw" : "Slide to send"}
                  confirmedLabel={mode === "gift" ? "Made" : "Sending"}
                />
              </div>
            </div>
          </Slide>
        )}
      </AnimatePresence>
      {/* Left as it is while it closes, so it fades out whole. */}
      <Modal open={contactOpen} onClose={() => setContactOpen(false)} title={{ edit: "Edit contact", add: "Add contact", card: "Share my contact" }[contactView]}>
        {editing ? (
          <ContactForm
            contact={editing}
            contacts={contacts}
            nameContacts={contactsForNaming(contacts, faucetAddress)}
            nameField={nameField}
            onSave={(address, contact) => {
              if (editing.address && editing.address !== address) onContact(editing.address, null);
              onContact(address, contact);
              setContactOpen(false);
            }}
            onDelete={() => {
              onContact(editing.address, null);
              setContactOpen(false);
            }}
            onBack={() => setContactOpen(false)}
          />
        ) : (
          <MyContact onBack={() => setContactOpen(false)} />
        )}
      </Modal>
      <Modal open={typing} onClose={() => { if (!start.withdraw) cancelRead(); setTyping(false); }} initialFocusRef={typedField} title={start.withdraw ? "Bitcoin or Lightning destination" : "Payment request"}>
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!typed.trim()) {
              setTyping(false);
              setRecipientError(start.withdraw ? WITHDRAW_PROMPT : "Enter a payment request");
            } else if (start.withdraw) {
              setTyping(false);
              resolve(typed.trim());
            } else {
              submitRequests(typed, { editingList: listErrors !== null });
            }
          }}
          className="flex flex-col gap-2"
        >
          {recipientError && <p role="alert" className="text-[12.5px] text-red-600 dark:text-red-400">{recipientError}</p>}
          {listErrors?.length > 0 && (
            <ul id="send-list-errors" role="alert" className="max-h-24 overflow-y-auto text-[12.5px] text-red-600 dark:text-red-400">
              {listErrors.map(({ entry, message }) => <li key={entry}>{`Entry ${entry}: ${message}`}</li>)}
            </ul>
          )}
          {start.withdraw ? (
            <FloatingLabelInput label="Address, invoice or name@domain" value={typed} onChange={(value) => { setTyped(value); setRecipientError(""); }} inputRef={typedField} autoComplete="off" hintRow={false} />
          ) : (
            <>
              {entered.length > 0 && (
                <ul aria-label="Requests entered" className="flex max-h-28 flex-wrap gap-1 overflow-y-auto">
                  {entered.map((value, i) => (
                    <li
                      key={`${i}:${value}`}
                      className={`flex max-w-full items-center gap-1 rounded-full border py-0.5 pl-2.5 pr-1 text-[12px] ${listErrors?.some((error) => error.entry === i + 1) ? "border-red-600 text-red-600 dark:border-red-400 dark:text-red-400" : "border-black dark:border-white"}`}
                    >
                      <span className="max-w-[14rem] truncate">{value}</span>
                      <button
                        type="button"
                        aria-label={`Remove entry ${i + 1}`}
                        onClick={() => editEntries(entered.filter((_, j) => j !== i), entering)}
                        className="grid size-5 shrink-0 place-items-center rounded-full"
                      >
                        <Icon path={CLOSE_ICON} className="size-[9px]" />
                      </button>
                    </li>
                  ))}
                </ul>
              )}
              <textarea
                ref={typedField}
                aria-label={wallet.withdrawals.available ? "Request or address" : "Payment request"}
                aria-invalid={listErrors?.length ? true : undefined}
                aria-describedby={listErrors?.length ? "send-list-help send-list-errors" : "send-list-help"}
                autoComplete="off"
                spellCheck={false}
                rows={2}
                value={entering}
                onKeyDown={(event) => {
                  // Backspace in an empty field brings the last entry back to edit.
                  if (event.key !== "Backspace" || entering || !entered.length) return;
                  event.preventDefault();
                  editEntries(entered.slice(0, -1), entered.at(-1));
                }}
                onChange={(event) => editEntries(entered, event.target.value)}
                className="w-full resize-none rounded-[10px] border-2 border-black bg-white px-3 py-2 text-[13px] dark:border-white dark:bg-black"
              />
              <p id="send-list-help" className="text-[12px]">For multiple recipients, type a comma or a new line after each payment request.</p>
            </>
          )}
          <PressDepth type="submit" disabled={!start.withdraw && reading} wrapperClassName="self-end">
            Done
          </PressDepth>
        </form>
      </Modal>
    </>
  );
}

// The post that unlocks withdrawals at a bridge with a post gate: the words
// to post, with this wallet's code, and the post's link back. The bridge
// reads the post through X and answers with tokens only this wallet can
// finish; it is told the post, not where a withdrawal will go.
function UnlockWithdrawals({ bridge, onUnlocked }) {
  const { gate, post_code: code, owner } = bridge;
  const [link, setLink] = useState(() => withdrawalTokens.post(owner, gate) ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const unlock = async (post) => {
    if (!isPostAddress(post)) {
      setError("Paste the link to your post on X");
      return;
    }
    setBusy(true);
    setError("");
    try {
      const tokens = await wallet.withdrawals.tokens(owner, gate, post.trim());
      withdrawalTokens.save(owner, gate, post.trim(), tokens);
      // A restored wallet knows which of them its withdrawals used.
      await settleWithdrawalTokens(owner, gate);
      // One account earns one batch: with all of it used here, the post
      // has nothing more to give until the bridge's next campaign.
      if (!withdrawalTokens.left(owner, gate)) setError("This post's withdrawals are used up");
      else onUnlocked();
    } catch (e) {
      const said = uiError(e, "The post could not be checked");
      setError(said.charAt(0).toUpperCase() + said.slice(1));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="flex flex-1 flex-col justify-center gap-4 px-1">
      <div className="text-center text-[13.5px]">
        Withdrawals open with one public post. It must contain <span className="font-semibold">{code}</span>
        {gate.require?.length ? <> and {gate.require.join(", ")}</> : null}; the rest is yours to write.
      </div>
      <div className="flex justify-center">
        <PressDepth onClick={() => window.open(postIntent(gate, code, location.origin + location.pathname, wallet.withdrawals.l1), "_blank", "noopener")}>Post on X</PressDepth>
      </div>
      <FloatingLabelInput
        label="Link to your post"
        value={link}
        onChange={(value) => {
          setError("");
          setLink(value);
        }}
        autoComplete="off"
        hint={error}
        invalid={!!error}
        trailing={
          !link && navigator.clipboard?.readText && (
            <PasteButton
              compact
              label="Paste the post's link"
              onPaste={(text) => {
                setLink(text.trim());
                unlock(text.trim());
              }}
            />
          )
        }
      />
      <div className="flex justify-center">
        <PressDepth disabled={busy || !link} onClick={() => unlock(link)}>
          {busy ? "Checking the post" : "Unlock withdrawals"}
        </PressDepth>
      </div>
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
  return { amountStr, inUsd, sats, scope, shake, press, setCurrency, set };
}

// ₿ or $ for the amount being typed (`useAmount`).
function CurrencyToggle({ amount, className = "" }) {
  return (
    <SegmentedControl
      label="Currency"
      options={[
        { value: "btc", label: "₿" },
        { value: "usd", label: "$" },
      ]}
      value={amount.inUsd ? "usd" : "btc"}
      onValueChange={(value) => amount.setCurrency(value === "usd")}
      className={`w-24 ${className}`}
    />
  );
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
        <CurrencyToggle amount={amount} className="shrink-0" />
      ) : null}
    </div>
  );
}

const KEYS = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "", "0", "del"];

// Digits and delete; `onAdd` puts a + key in the corner beside 0, styled
// like delete: Send's next payment.
function Keypad({ onPress, onAdd }) {
  const pad = useRef(null);
  useKeypadKeyboard(pad, onPress);
  return (
    <div ref={pad} className="grid grid-cols-3 gap-2">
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
        ) : onAdd ? (
          <PressDepth key="add" aria-label="Add another payment" onClick={onAdd} className="h-9! w-full">
            <Icon path={ADD_ICON} className="size-6" />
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

function requestState(entry) {
  const paid = entry.paid ?? 0;
  if (!entry.amount) return paid > 0 ? "Paid" : "Open";
  if (paid >= entry.amount) return "Paid";
  return paid > 0 ? `${formatBtc(paid)} paid` : "Open";
}

// Request: two modes, remembered in this browser (`REQUEST_MODE_KEY`). QR
// mode is for whoever is in front of you: one card from the top of the
// frame, the amount it asks and the message in a tag at its top left, the
// mode switch and the settings gear in a notch at its top right, and the
// code below, filling the card; Share (Copy where there is no share sheet)
// alone under it. Contacts mode is for someone elsewhere: the contacts as
// rows in Activity's frame, a field above them that filters the list or
// takes a pasted contact link, Share my contact and Add contact above the
// tab bar. Tapping the card, or picking a contact, opens the pad: the
// message, the amount on Send's number pad, and one button, Show QR or Ask
// Alice. The gear is a page of the same view, not a popover: the courier
// the requests name (a page deeper) and Import, for a payer's proof file.
// Copy, Share and the code give a link that opens Send with the request.
// `shown`: the request asked on show, or null for the any-amount one.
const REQUEST_MODE_KEY = "glass_request_mode";
// The card's padding, and its notch: the two buttons (PressDepth's own
// size, as beside Send's field: 48 px wide, a 36 px face on a depth of 4,
// as tall together as a field's box) and the gap between them, with that
// padding left of and under them.
const CARD_PAD = 8;
const CARD_DEPTH = 4;
const NOTCH = { width: 2 * 48 + 6 + CARD_PAD, height: 36 + CARD_DEPTH + CARD_PAD };

export function RequestPanel({ request, link, shown, checked = null, contacts, price, header, foot, initialMode, onFoot, onCreate, onReveal = async () => {}, onShow, onCourier, onContact, onAsk, faucet }) {
  const setShown = (entry) => onShow(entry?.request ?? null);
  const [mode, setModeState] = useState(() => initialMode ?? (readJson(REQUEST_MODE_KEY, "qr") === "contacts" ? "contacts" : "qr"));
  const page = useRef({ mode, view: "show" });
  const setMode = (next) => {
    page.current.mode = next;
    writeJson(REQUEST_MODE_KEY, next);
    setModeState(next);
  };
  // "show" (the code, or the list), "pad", "settings" or "courier".
  const [view, setViewState] = useState("show");
  const setView = (next) => {
    page.current.view = next;
    setViewState(next);
  };
  // The contact picked in contacts mode, on the pad.
  const [picked, setPicked] = useState(null);
  const [filter, setFilter] = useState("");
  // A contact link pasted into the field, offered to the contacts to save.
  const [offer, setOffer] = useState(null);
  const [courier, setCourierState] = useState(() => wallet.courier());
  const current = shown ? shown.request : request;
  const { copy, status } = useCopyToClipboard();
  const share = async () => {
    try {
      await navigator.share({ url: uri });
    } catch {}
  };
  // The share sheet on phones and tablets; Copy on a desktop, whose share
  // sheet is no shorter a way to hand a request over.
  const canShare = !!navigator.share && matchMedia("(pointer: coarse)").matches;
  // A new amount or message asks a new request with the other kept; with
  // neither, the any-amount request shows again, once checked to be the
  // stored wallet's (`onReveal`). One at a time, each
  // replacing the request the one before made, so edits made in quick
  // succession leave one request, not one each.
  const made = useRef(undefined);
  const asking = useRef(Promise.resolve());
  const showOnly = (entry) => {
    made.current = undefined;
    setShown(entry);
  };
  const ask = (amount, memo) => {
    const replaces = made.current === undefined ? shown?.request : made.current;
    const run = asking.current.then(async () => {
      let entry = null;
      if (amount || memo) entry = await onCreate(amount || null, memo, made.current === undefined ? replaces : made.current);
      else await onReveal();
      made.current = entry?.request ?? null;
      setShown(entry);
    });
    asking.current = run.catch(() => {});
    return run;
  };
  // What the pad holds: the amount typed, and the message.
  const amount = useAmount({ price, initial: shown?.amount ?? 0 });
  const [memo, setMemo] = useState(shown?.memo ?? "");
  // What the code asks while the wallet makes the request for it: shown
  // at once, in the tag, with the placeholder in place of the code.
  const [taking, setTaking] = useState(null);
  const takeVersion = useRef(0);
  const [error, setError] = useState("");
  // Sent to a contact: the button says so for a moment before Activity.
  const [asked, setAsked] = useState(false);
  const present = useIsPresent();
  useEffect(() => {
    if (!asked || !present) return;
    const timer = setTimeout(() => onAsk(null), 450);
    return () => clearTimeout(timer);
  }, [asked, present]);
  // None once the tab starts to leave: this panel fades out with the
  // request it last rendered, and its card and foot, in the frame's header
  // and foot, are outside the pane that takes no taps while it leaves. The
  // code comes off the card and Copy has nothing to copy.
  const uri = !present || taking ? "" : current ? payUrl(current) : link;
  // Offered by the code's own view alone: a press on its Copy that waited
  // for the wallet is dropped once the contacts or the pad show instead.
  const offered = useOffered(view === "show" && mode === "qr" ? uri : "", checked);
  // What Copy and Share ask the stored wallet for: the request, or the one
  // the link has posted, or may have.
  const handed = () => current || postedLinks.get(link)?.invoice || "";
  const askedAmount = taking?.amount ?? shown?.amount ?? 0;
  const askedMemo = taking?.memo ?? shown?.memo ?? "";

  // The pad: for the code, from the request on show; for a contact, empty.
  const openPad = (contact = null) => {
    amount.set(contact ? 0 : askedAmount);
    setMemo(contact ? "" : askedMemo);
    setPicked(contact);
    setError("");
    setView("pad");
  };
  // Show QR: the amount and message typed become the request on show.
  const showCode = () => {
    const text = memo.trim().slice(0, 60);
    setView("show");
    if ((amount.sats || 0) === (askedAmount || 0) && text === askedMemo) return;
    const version = ++takeVersion.current;
    setError("");
    setTaking({ amount: amount.sats, memo: text });
    ask(amount.sats, text)
      .catch((e) => {
        if (takeVersion.current !== version) return;
        setError(uiError(e, "Could not save request"));
        // A failed save must not undo navigation made while it waited.
        if (page.current.view === "show" && page.current.mode === "qr") setView("pad");
      })
      .finally(() => {
        if (takeVersion.current === version) setTaking(null);
      });
  };
  // Ask Alice: a request for the amount and message, sent to the contact.
  const [busy, setBusy] = useState(false);
  const askContact = async () => {
    setBusy(true);
    setError("");
    try {
      await onAsk(picked, amount.sats, memo.trim().slice(0, 60));
      setAsked(true);
    } catch (e) {
      setError(uiError(e, `Could not ask ${picked.name}`));
    }
    setBusy(false);
  };
  const back = () => {
    setPicked(null);
    setError("");
    setView("show");
  };
  // The gear opens the settings over whatever is on show, and closing them
  // goes back to it: the pad keeps what was typed.
  const [under, setUnder] = useState("show");
  const closeSettings = () => setView(under);
  const gear = () => {
    if (view === "settings" || view === "courier") return closeSettings();
    setUnder(view);
    setView("settings");
  };

  // Contact book views, in a modal: adding (`{}` or a link's card), editing
  // a contact, or this wallet's own card.
  const [modal, setModal] = useState(null);
  // Preserve the descriptor while Modal animates out after open becomes false.
  const lastModal = useRef(null);
  if (modal) lastModal.current = modal;
  const modalContent = modal ?? lastModal.current;
  const nameField = useRef(null);
  useEffect(() => {
    if (!offer) return;
    setModal({ edit: offer });
    setOffer(null);
  }, [offer]);
  const edit = (contact) => {
    flushSync(() => setModal({ edit: contact }));
    nameField.current?.focus({ preventScroll: true });
  };
  const takeField = (value) => {
    const card = contactFromLink(value);
    if (card) {
      setFilter("");
      setOffer(card);
      return;
    }
    setFilter(value);
  };
  // Where the network has a faucet it is a row of its own, not the contact
  // kept for the address it pays: first while it has something to pay.
  const nameContacts = Object.fromEntries(Object.entries(contacts).filter(([address, contact]) =>
    !faucet?.address || !contact.faucet || address === faucet.address));
  const named = namedContacts(contacts).filter((contact) => !(faucet && contact.faucet));
  const matches = (name) => !filter.trim() || name.toLowerCase().includes(filter.trim().toLowerCase());
  const listed = named.filter((c) => matches(c.name));
  const welcomedAgo = faucet?.welcomed ? timeAgo(faucet.welcomed) : "";
  const faucetRow = faucet && matches("Faucet") ? { first: faucetPays(faucet), line: faucetLine({ ...faucet, welcomedAgo }) } : null;

  // The foot above the tab bar, by view; none on the pad, so its room goes
  // to the pane as on Send.
  const footContent =
    view === "show" && mode === "qr" ? (
      <div className="flex w-full justify-center">
        {canShare ? (
          <TextAction icon={SHARE_ICON} onClick={() => uri && handOut(handed, offered, () => share())} disabled={!uri}>
            Share
          </TextAction>
        ) : (
          <TextAction icon={status === "copied" ? CHECK_ICON : COPY_ICON} onClick={() => uri && handOut(handed, offered, (checked) => copy(uri, offered, checked))} disabled={!uri}>
            {status === "copied" ? "Copied" : "Copy"}
          </TextAction>
        )}
      </div>
    ) : view === "show" ? (
      <>
        <TextAction icon={SHARE_ICON} onClick={() => setModal({ card: true })}>
          Share my contact
        </TextAction>
        <TextAction icon={ADD_ICON} onClick={() => edit({})}>
          Add contact
        </TextAction>
      </>
    ) : view === "courier" ? (
      <>
        <span />
        <TextAction icon={ADD_ICON} onClick={() => setModal({ courier: true })}>
          Add a courier
        </TextAction>
      </>
    ) : null;
  useEffect(() => onFoot(!!footContent), [!!footContent]);

  // The pad comes in from the right and the code or list back from the
  // left; with reduced motion they only fade.
  const reduced = useReducedMotion();
  const turn = reduced ? 0 : view === "show" ? -1 : 1;
  const buttons = (
    <ModeButtons
      mode={mode}
      gearOn={view === "settings" || view === "courier"}
      onMode={() => {
        setMode(mode === "qr" ? "contacts" : "qr");
        back();
      }}
      onGear={gear}
    />
  );
  const field =
    view === "settings" || view === "courier" ? (
      <FloatingLabelInput
        label="Request"
        value={view === "courier" ? "Courier" : "Settings"}
        readOnly
        hintRow={false}
        trailing={
          <span className="flex items-center gap-1">
            {view === "courier" && (
              <PressDepth depth={2} aria-label="Back to settings" onClick={() => setView("settings")} className="h-6! w-6! px-0!">
                <Icon path={CHEVRON_LEFT_ICON} className="size-[14px]" />
              </PressDepth>
            )}
            <PressDepth depth={2} aria-label="Close settings" onClick={closeSettings} className="h-6! w-6! px-0!">
              <Icon path={CLOSE_ICON} className="size-[12px]" />
            </PressDepth>
          </span>
        }
        className="min-w-0 flex-1"
      />
    ) : picked ? (
      <FloatingLabelInput
        label="Request from"
        value={picked.name}
        readOnly
        hintRow={false}
        trailing={
          <PressDepth depth={2} aria-label="Choose another contact" onClick={back} className="h-6! w-6! px-0!">
            <Icon path={CLOSE_ICON} className="size-[12px]" />
          </PressDepth>
        }
        className="min-w-0 flex-1"
      />
    ) : mode === "contacts" ? (
      <FloatingLabelInput
        label="Request from"
        value={filter}
        onChange={takeField}
        autoComplete="off"
        autoCapitalize="off"
        autoCorrect="off"
        spellCheck={false}
        hintRow={false}
        trailing={
          filter ? (
            <PressDepth depth={2} aria-label="Clear" onClick={() => setFilter("")} className="h-6! w-6! px-0!">
              <Icon path={CLOSE_ICON} className="size-[12px]" />
            </PressDepth>
          ) : (
            navigator.clipboard?.readText && <PasteButton compact label="Paste a contact link" onPaste={(text) => takeField(text.trim())} />
          )
        }
        className="min-w-0 flex-1"
      />
    ) : (
      <span className="min-w-0 flex-1" />
    );
  // Both the top section and the foot fade out with the request they last
  // rendered (`Fade`), which the wallet may no longer hold by then: they
  // take no taps while they leave, and the card drops its code.
  // The top section: the field and the buttons, as on Send; in QR mode the
  // card instead, from the buttons' top down over the pane (`QrCard`).
  const room = useRef(null);
  const top =
    view === "show" && mode === "qr" ? (
      <QrCard
        uri={uri}
        amount={askedAmount}
        memo={askedMemo}
        price={price}
        room={room}
        buttons={buttons}
        onClick={() => openPad()}
      />
    ) : (
      <div className="absolute inset-0">
        <div className="flex items-start gap-2">
          {field}
          <div className="flex gap-1.5 pt-[20px]">{buttons}</div>
        </div>
        {/* The pad's message, right under the field and the buttons: it
            takes the rest of the top section and the head of the pane,
            which the pad, at the pane's foot, leaves free. */}
        <AnimatePresence initial={false}>
          {view === "pad" && !picked?.faucet && (
            <motion.div key="message" {...FADE} className="absolute inset-x-0 top-[66px]">
              <MessageBox value={memo} onChange={setMemo} />
            </motion.div>
          )}
        </AnimatePresence>
      </div>
    );
  return (
    <>
      {header &&
        createPortal(
          <AnimatePresence initial={false} mode="popLayout">
            <Fade key={view === "show" && mode === "qr" ? "card" : "field"} className="absolute inset-0">
              {top}
            </Fade>
          </AnimatePresence>,
          header,
        )}
      {foot &&
        createPortal(
          <AnimatePresence initial={false} mode="popLayout">
            {footContent && (
              <Fade as="span" key={`${view}-${mode}`} className="flex w-full min-w-0 items-center justify-between gap-1">
                {footContent}
              </Fade>
            )}
          </AnimatePresence>,
          foot,
        )}
      <div ref={room} className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden">
        {error && view !== "pad" && <p role="alert" className="shrink-0 px-3 py-2 text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
        <AnimatePresence initial={false} mode="popLayout" custom={turn}>
          {view === "pad" ? (
            <Slide key="pad" dir={turn} className="flex min-h-0 flex-1 flex-col pt-[58px]">
              {/* The message extends 46 px into this pane. Keep its room,
                  and scroll the pad beneath it on short screens. */}
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">
                <div className="flex min-h-full flex-col justify-end">
                  <div className="shrink-0">
                    <AmountLine
                      amount={amount}
                      price={price}
                      sub={
                        <span className="truncate">
                          <Swap id={error || (amount.sats ? "amount" : "any")}>
                            {error ? <span className="text-red-600 dark:text-red-400">{error}</span> : amount.sats ? (amount.inUsd ? formatBtc(amount.sats) : formatUsd(amount.sats, price) || "") : "Any amount"}
                          </Swap>
                        </span>
                      }
                    />
                    <Keypad onPress={amount.press} />
                    <div className="mt-2">
                      {picked ? (
                        <PressDepth onClick={askContact} disabled={busy || asked} wrapperClassName="w-full" className="h-10! w-full">
                          <Swap id={asked ? "asked" : "ask"} className="gap-2">
                            <Icon path={asked ? CHECK_ICON : PERSON_ICON} className="size-[16px]" />
                            {asked ? "Asked" : `Ask ${picked.name}`}
                          </Swap>
                        </PressDepth>
                      ) : (
                        <PressDepth onClick={showCode} wrapperClassName="w-full" className="h-10! w-full">
                          <Icon path={QR_ICON} className="size-[16px]" />
                          Show QR
                        </PressDepth>
                      )}
                    </div>
                  </div>
                </div>
              </div>
            </Slide>
          ) : view === "settings" ? (
            <Slide key="settings" dir={turn} className="flex min-h-0 flex-1 flex-col">
              <SettingsList courier={courier} onCourier={() => setView("courier")} />
            </Slide>
          ) : view === "courier" ? (
            <Slide key="courier" dir={turn} className="flex min-h-0 flex-1 flex-col">
              <CourierList
                courier={courier}
                onPick={async (url) => {
                  const rewritten = wallet.setCourier(url);
                  setCourierState(wallet.courier());
                  showOnly(null);
                  await rewritten.then(onCourier, () => {});
                }}
              />
            </Slide>
          ) : mode === "contacts" ? (
            <Slide key="list" dir={turn} className="flex min-h-0 flex-1 flex-col">
              <ContactRows
                contacts={listed}
                empty={named.length === 0}
                faucet={faucetRow}
                onPick={(c) => openPad(c)}
                onPickFaucet={() => faucet.onOpen()}
                onEdit={edit}
              />
            </Slide>
          ) : (
            // The card is in the top section, over this pane; the pane only
            // measures the room the card may take.
            <Slide key="code" dir={turn} className="flex-1" />
          )}
        </AnimatePresence>
      </div>
      {/* Left as it is while it closes, so it fades out whole. */}
      <Modal
        open={!!modal}
        onClose={() => setModal(null)}
        title={modalContent?.card ? "Share my contact" : modalContent?.courier ? "Add a courier" : modalContent?.edit?.address ? "Edit contact" : "Add contact"}
      >
        {modalContent?.card ? (
          <MyContact onBack={() => setModal(null)} />
        ) : modalContent?.courier ? (
          <AddCourier
            onAdd={async (url) => {
              await wallet.checkCourier(url);
              const rewritten = wallet.setCourier(url);
              setCourierState(wallet.courier());
              showOnly(null);
              rewritten.then(onCourier, () => {});
              setModal(null);
            }}
          />
        ) : modalContent?.edit ? (
          <ContactForm
            contact={modalContent.edit}
            contacts={contacts}
            nameContacts={nameContacts}
            nameField={nameField}
            onSave={(address, contact) => {
              if (modalContent.edit.address && modalContent.edit.address !== address) onContact(modalContent.edit.address, null);
              onContact(address, contact);
              setModal(null);
            }}
            onDelete={() => {
              onContact(modalContent.edit.address, null);
              setModal(null);
            }}
            onBack={() => setModal(null)}
          />
        ) : null}
      </Modal>
    </>
  );
}

// The mode switch (the QR icon in contacts mode, the person in QR mode) and
// the settings gear, lit while its pages show: at the right of the top
// section, in the card's notch in QR mode.
function ModeButtons({ mode, gearOn, onMode, onGear }) {
  return (
    <>
      <PressDepth
        aria-label={mode === "qr" ? "Contacts" : "Show the QR code"}
        onClick={onMode}
      >
        <Swap id={mode}>
          <Icon path={mode === "qr" ? PERSON_ICON : QR_ICON} className="size-[18px]" />
        </Swap>
      </PressDepth>
      <PressDepth
        aria-label={gearOn ? "Close settings" : "Request settings"}
        aria-expanded={gearOn}
        onClick={onGear}
        className={gearOn ? "bg-black! text-white! dark:bg-white! dark:text-black!" : ""}
      >
        <Icon path={SETTINGS_ICON} className="size-[18px]" />
      </PressDepth>
    </>
  );
}

// The card of QR mode: from the buttons' top (20 px into the top section)
// down over the pane (`room`), as wide as the frame; the buttons in a notch
// at its top right, the tag at its top left, and the code under them, as
// large as the card's width or the height left allows (a long message in
// the tag takes its lines from the code). It is a PressDepth in all but its
// outline, which is one path with the notch cut out of it: the same border,
// corners, depth, highlight, press and focus ring as the buttons beside
// it, on a face that stays white for the code. A press opens the pad.
function QrCard({ uri: current, amount, memo, price, room, buttons, onClick }) {
  // A card fading out keeps the request it last rendered: no code to scan.
  const uri = useIsPresent() ? current : "";
  const [box, setBox] = useState({ width: 0, height: 0 });
  const [tagHeight, setTagHeight] = useState(0);
  const tag = useRef(null);
  const card = useRef(null);
  const id = useId();
  // The card's own width (its parent is the top section, as wide as the
  // frame) and the height from its top to the pane's bottom.
  useLayoutEffect(() => {
    const measure = () => {
      const pane = room.current?.getBoundingClientRect();
      const top = card.current?.getBoundingClientRect();
      if (!pane || !top) return;
      setBox({ width: Math.round(top.width), height: Math.round(pane.bottom - top.top) });
      setTagHeight(Math.ceil(tag.current?.getBoundingClientRect().height ?? 0));
    };
    measure();
    const watch = new ResizeObserver(measure);
    if (room.current) watch.observe(room.current);
    if (card.current) watch.observe(card.current);
    if (tag.current) watch.observe(tag.current);
    return () => watch.disconnect();
  }, [room, memo, amount]);
  const depth = CARD_DEPTH;
  const width = box.width;
  // The code starts the card's padding under the notch, or under a taller tag.
  const band = Math.max(NOTCH.height, CARD_PAD + tagHeight);
  const size = Math.max(0, Math.floor(Math.min(width - 2 - 2 * CARD_PAD, box.height - depth - 2 - band - 2 * CARD_PAD) / 4) * 4);
  const ready = width > 0 && size >= 64;
  // The card is as tall as its code needs; room the pane has left over
  // stays under it.
  const height = ready ? band + size + 2 * CARD_PAD + 2 : 0;
  // The tag's left edge is the code's.
  const left = ready ? (width - size) / 2 : 1 + CARD_PAD;
  const { pressed, origin, ref, bind } = usePressDepth();
  const reduced = useReducedMotion();
  const lean = pressed && origin && !reduced ? origin : null;
  const spring = reduced ? { duration: 0 } : PRESS;
  // The outline; the border's line, drawn half its width in from it; and
  // the face inside the border.
  const outline = notchedPath(width, height, NOTCH.width, NOTCH.height, 9, 0);
  const border = notchedPath(width, height, NOTCH.width, NOTCH.height, 9, 0.5);
  const inside = notchedPath(width, height, NOTCH.width, NOTCH.height, 9, 1);
  return (
    <div data-request-card className="absolute inset-x-0 top-[20px] z-10" style={{ height: box.height || undefined }}>
      <button
        ref={(node) => {
          card.current = node;
          ref(node);
        }}
        type="button"
        onClick={onClick}
        aria-label={`Change the amount or message, ${amount ? formatBtc(amount) : "any amount"}${memo ? `, ${memo}` : ""}`}
        style={{ paddingBottom: depth, touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
        className="group relative flex w-full select-none flex-col text-left outline-none"
        {...bind}
      >
        {ready && (
          <svg aria-hidden className="absolute left-0 overflow-visible" style={{ top: depth }} width={width} height={height}>
            <path d={outline} className="fill-black dark:fill-white" />
          </svg>
        )}
        <motion.div
          initial={false}
          animate={{ y: pressed ? depth : 0, rotateX: lean ? -lean.y * 3 : 0, rotateY: lean ? lean.x * 3 : 0 }}
          transition={spring}
          style={{ transformPerspective: 340, height }}
          className="relative w-full"
        >
          {ready && (
            <svg aria-hidden className="absolute left-0 top-0 overflow-visible" width={width} height={height}>
              <mask id={`${id}-top`}>
                <path d={inside} fill="#fff" />
                <path d={inside} transform="translate(0 1.5)" fill="#000" />
              </mask>
              <mask id={`${id}-bottom`}>
                <path d={inside} fill="#fff" />
                <path d={inside} transform="translate(0 -1)" fill="#000" />
              </mask>
              {/* The focus ring, two pixels out from the border. */}
              <path d={outline} fill="none" strokeWidth="4" className="stroke-black opacity-0 group-focus-visible:opacity-100 dark:stroke-white" />
              <path d={border} className="fill-white stroke-black dark:fill-black dark:stroke-white" strokeWidth="1" />
              {/* PressDepth's highlight along the top edges and its shade along the bottom, gone while pressed. */}
              <motion.g initial={false} animate={{ opacity: pressed ? 0 : 1 }} transition={spring}>
                <path d={inside} mask={`url(#${id}-top)`} className="fill-[rgba(255,255,255,0.95)] dark:fill-[rgba(255,255,255,0.09)]" />
                <path d={inside} mask={`url(#${id}-bottom)`} className="fill-[rgba(28,25,23,0.06)] dark:fill-transparent" />
              </motion.g>
            </svg>
          )}
          {/* The tag: one run of text in a box of the opposite colour (as the
              tab bar's selected segment is), as tall as the buttons
              with their depth, the card's padding from the border, from the
              notch and from the code; a long message wraps under the amount
              and the box grows down. */}
          <div
            ref={tag}
            className="absolute flex min-h-10 items-center rounded-[6px] bg-black px-3 py-2 text-[13.5px] leading-[18px] text-white dark:bg-white dark:text-black"
            style={{ left, right: NOTCH.width + 1 + CARD_PAD, top: 1 + CARD_PAD }}
          >
            <span className="min-w-0" style={{ overflowWrap: "anywhere" }}>
              <span className="mr-1.5 whitespace-nowrap text-[17px] leading-[18px] font-semibold">{amount ? formatBtc(amount) : "₿ 0"}</span>
              {memo ? (
                <>
                  <Icon path={MESSAGE_ICON} className="mr-1 inline size-[13px] align-[-2px]" />
                  <span className="font-semibold">{memo}</span>
                </>
              ) : (
                <span>{amount ? formatUsd(amount, price) || "" : "Any amount"}</span>
              )}
            </span>
          </div>
          {ready && (
            <div className="absolute" style={{ left: (width - size) / 2, top: band + CARD_PAD + 1 }}>
              <QrImage text={uri} size={size} />
            </div>
          )}
        </motion.div>
      </button>
      <div className="absolute right-0 top-0 flex gap-1.5">{buttons}</div>
    </div>
  );
}

// The outline of a card `w` by `h` with corners of radius `r` and a notch
// `nw` by `nh` cut out of its top right, `inset` pixels in from it all
// round: one closed path, drawn clockwise from the top left, its concave
// corner at the notch's inner corner.
function notchedPath(w, h, nw, nh, r, inset) {
  const i = inset;
  const out = r - i;
  const wall = w - nw - i;
  const floor = nh + i;
  return (
    `M${r} ${i}H${wall - out}A${out} ${out} 0 0 1 ${wall} ${r}V${nh - r}A${r + i} ${r + i} 0 0 0 ${w - nw + r} ${floor}H${w - r}` +
    `A${out} ${out} 0 0 1 ${w - i} ${floor + out}V${h - r}A${out} ${out} 0 0 1 ${w - r} ${h - i}H${r}A${out} ${out} 0 0 1 ${i} ${h - r}V${r}A${out} ${out} 0 0 1 ${r} ${i}Z`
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

// The message the payer sees with the request, in a box of two lines under
// a floating label (the field's own look), Paste inside it while empty
// and × to clear. Up to 60 characters.
function MessageBox({ value, onChange }) {
  const [focused, setFocused] = useState(false);
  const raised = focused || !!value;
  return (
    <div className="w-full">
      <div className="relative pt-[20px]">
        <div className="relative h-[60px] rounded-[10px] border-2 border-black bg-white dark:border-white dark:bg-black">
          <textarea
            value={value}
            onChange={(event) => onChange(event.target.value.replace(/\n/g, " ").slice(0, 60))}
            onFocus={() => setFocused(true)}
            onBlur={() => setFocused(false)}
            aria-label="Message"
            maxLength={60}
            rows={2}
            autoComplete="off"
            enterKeyHint="done"
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                event.currentTarget.blur();
              }
            }}
            className="absolute inset-0 h-full w-full resize-none rounded-[9px] bg-transparent px-3 py-[9px] pr-20 text-[13px] leading-[20px] text-black outline-none dark:text-white"
          />
          <div className="absolute right-1.5 top-2.5 flex items-center" onMouseDown={(event) => event.preventDefault()}>
            <Swap id={value ? "clear" : "paste"}>
              {value ? (
                <PressDepth depth={2} aria-label="Clear message" onClick={() => onChange("")} className="h-6! w-6! px-0!">
                  <Icon path={CLOSE_ICON} className="size-[12px]" />
                </PressDepth>
              ) : navigator.clipboard?.readText ? (
                <PasteButton compact label="Paste message" onPaste={(text) => onChange(text.trim().replace(/\n/g, " ").slice(0, 60))} />
              ) : null}
            </Swap>
          </div>
        </div>
        <label
          className={`pointer-events-none absolute left-3 block select-none text-[13px] leading-[16px] text-black transition-[top,font-size] duration-150 dark:text-white ${
            raised ? "top-0" : "top-[32px]"
          }`}
        >
          Message
        </label>
      </div>
    </div>
  );
}

// The contacts as rows in Activity's frame, for Request and Send: a tap
// picks one to ask or pay (`verb`; only one with a request can be), its pen
// edits it; one kept without a request is dimmed. `faucet`: the faucet's row, `{ first, line }`,
// first while it has something to pay and last otherwise, with no pen.
function ContactRows({ contacts, empty, verb = "Ask", faucet, onPick, onPickFaucet, onEdit }) {
  const faucetRow = faucet && (
    <div key="faucet" className="flex items-center gap-2 border-b border-black py-2 pl-3 pr-2 dark:border-white">
      <PressDepth
        depth={0}
        onClick={onPickFaucet}
        aria-label="Ask Faucet"
        wrapperClassName="min-w-0 flex-1"
        className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal!"
      >
        <span className="w-full truncate text-[14px] font-semibold">Faucet</span>
        <span className="w-full truncate text-[11.5px]">{faucet.line}</span>
      </PressDepth>
    </div>
  );
  return (
    <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
      {faucet?.first && faucetRow}
      {contacts.map((c) => (
        <div key={c.address} className="flex items-center gap-2 border-b border-black py-2 pl-3 pr-2 dark:border-white">
          <PressDepth
            depth={0}
            onClick={() => (c.request ? onPick(c) : onEdit(c))}
            aria-label={c.request ? `${verb} ${c.name}` : `Edit ${c.name}`}
            wrapperClassName="min-w-0 flex-1"
            className={`h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal! ${c.request ? "" : "opacity-50"}`}
          >
            <span className="w-full truncate text-[14px] font-semibold">{c.name}</span>
            <span className="w-full truncate text-[11.5px] tabular-nums">{c.request ? shortAddress(c.address) : "No payment request"}</span>
          </PressDepth>
          <PressDepth depth={0} aria-label={`Edit ${c.name}`} onClick={() => onEdit(c)} className="h-8! w-8! border-0! px-0!">
            <Icon path={EDIT_ICON} className="size-[16px]" />
          </PressDepth>
        </div>
      ))}
      {faucet && !faucet.first && faucetRow}
      {empty ? (
        <p className="px-6 py-10 text-center text-[13px]">No contacts yet. Add one with their contact link, or share yours and ask them to send theirs back.</p>
      ) : contacts.length === 0 && !faucet ? (
        <p className="px-6 py-10 text-center text-[13px]">No contact by that name</p>
      ) : null}
    </div>
  );
}

// Settings, a page of Request: the courier the requests name (a page
// deeper), and Import, for the proof file a payer with no courier hands over.
function SettingsList({ courier, onCourier }) {
  return (
    <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
      <div className="border-b border-black dark:border-white">
        <PressDepth depth={0} onClick={onCourier} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3! py-2! text-left font-normal!">
          <span className="flex w-full items-center justify-between gap-2 text-[14px] font-semibold">
            <span className="flex items-center gap-2">
              <Icon path={COURIER_ICON} className="size-[16px]" />
              Courier
            </span>
            <span className="flex items-center gap-1 text-[12.5px] font-normal">
              {courier.current ? hostOf(courier.current) : "No courier"}
              <Icon path={CHEVRON_RIGHT_ICON} className="size-[14px]" />
            </span>
          </span>
          <span className="w-full truncate text-[11.5px]">Where your requests say the proof should go</span>
        </PressDepth>
      </div>
      <div className="border-b border-black dark:border-white">
        <ImportProof />
      </div>
    </div>
  );
}

// The couriers known to this browser, the current one inverted: this
// network's, any added here, and none, when each payer hands the proof
// over as a file, for Import.
function CourierList({ courier, onPick }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const pick = async (choice) => {
    setBusy(true);
    setError("");
    try {
      if (choice && choice !== courier.standard) await wallet.checkCourier(choice);
      await onPick(choice);
    } catch (e) {
      setError(e instanceof TypeError || e?.name === "TimeoutError" ? "That courier did not answer" : uiError(e, "That courier did not answer"));
    }
    setBusy(false);
  };
  const others = courier.known.filter((c) => c !== courier.standard);
  const Row = ({ value, title, hint }) => {
    const on = courier.current === value;
    return (
      <div className={`border-b border-black dark:border-white ${on ? "bg-black text-white dark:bg-white dark:text-black" : ""}`}>
        <PressDepth
          depth={0}
          onClick={() => pick(value)}
          disabled={busy}
          aria-pressed={on}
          wrapperClassName="w-full"
          className={`h-auto! w-full flex-col! items-start! gap-0! border-0! px-3! py-2! text-left font-normal! ${on ? "bg-black! text-white! dark:bg-white! dark:text-black!" : ""}`}
        >
          <span className="flex w-full items-center justify-between gap-2 text-[14px] font-semibold">
            <span className="truncate">{title}</span>
            {on && <Icon path={CHECK_ICON} className="size-[15px] shrink-0" />}
          </span>
          {hint && <span className="w-full truncate text-[11.5px]">{hint}</span>}
        </PressDepth>
      </div>
    );
  };
  return (
    <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black dark:border-white">
      {courier.standard && <Row value={courier.standard} title={hostOf(courier.standard)} hint="This network's" />}
      {others.map((c) => (
        <Row key={c} value={c} title={hostOf(c)} />
      ))}
      <Row value={null} title="No courier" hint="Payers hand proofs over as files" />
      {error && <p className="px-3 py-2 text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}

// Add a courier, in a modal: its URL, checked to answer as one before it is taken.
function AddCourier({ onAdd }) {
  const [url, setUrl] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const add = async () => {
    if (!url.trim()) return;
    setBusy(true);
    setError("");
    try {
      await onAdd(url.trim().replace(/\/+$/, ""));
    } catch (e) {
      setError(e instanceof TypeError || e?.name === "TimeoutError" ? "That courier did not answer" : uiError(e, "That courier did not answer"));
    }
    setBusy(false);
  };
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        add();
      }}
      className="flex flex-col gap-1"
    >
      <FloatingLabelInput label="Courier URL" value={url} onChange={(value) => { setUrl(value); setError(""); }} type="url" autoComplete="off" hint={error} invalid={!!error} />
      <div className="flex justify-end pt-1">
        <PressDepth type="submit" disabled={busy || !url.trim()}>
          Add
        </PressDepth>
      </div>
    </form>
  );
}

function hostOf(url) {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

// The giver's side of a gift: the link carries the secret of the account the
// gift was paid to, as a QR and to copy or share. Whoever holds it can take
// the coins, and the giver can still spend them until it is taken.
function GiftQr({ gift, onBack }) {
  const room = useRef(null);
  const [size, slot] = useQrSize(room);
  const copier = useCopyToClipboard();
  const [link, setLink] = useState("");
  const [status, setStatus] = useState("");

  useLayoutEffect(() => {
    let live = true;
    setLink("");
    setStatus("");
    gift.then(
      (value) => live && setLink(value),
      (e) => live && setStatus(uiError(e, "Could not make the gift")),
    );
    return () => {
      live = false;
    };
  }, [gift]);

  return (
    <div ref={room} className="flex flex-1 flex-col items-center gap-3">
      <div {...slot}>
        <QrCanvas text={link} onClick={() => link && copier.copy(link)} label="Copy gift link" size={size} />
      </div>
      <p className="text-center text-[12.5px] text-black dark:text-white">
        {status || "Treat this link like cash: anyone who sees it can take the coins."}
      </p>
      <div className="flex gap-2">
        <PressDepth onClick={onBack}>Back</PressDepth>
        <CopyPress value={link} label="Copy link" disabled={!link} copier={copier} />
        {link && <ShareButton data={{ url: link }} onError={setStatus} />}
      </div>
    </div>
  );
}

// The receiver's side of a gift, opened from the giver's link: the wallet
// screen shows at once. A browser that has a wallet keeps it, and the gift
// account is swept into it, as an ordinary payment that needs the publisher.
// With none, the landing asks first, and `create` makes the wallet and then
// sweeps. A gift link pasted into Send is swept the same way, by `take`.
// Returns the banner text, or null, and these.
function useGift() {
  const [notice, setNotice] = useState(giftLink && !freshGift ? { title: "Opening your gift" } : null);

  const take = async (secret) => {
    setNotice({ title: "Opening your gift" });
    try {
      await opened;
      const { alreadyReceived } = await wallet.claimGift(secret, (stage) =>
        setNotice(
          stage === "waiting"
            ? { title: "Waiting for your gift", description: "It arrives once the sender's payment is on the ledger" }
            : stage === "receiving"
              ? { title: "Verifying your gift" }
              : { title: "Moving your gift into your wallet" },
        ),
      );
      setNotice({ title: alreadyReceived ? "This gift was already received" : "Gift received" });
    } catch (e) {
      setNotice({ title: "Gift not received", description: uiError(e, "Could not open the gift") });
    }
  };

  useEffect(() => {
    if (freshGift || !opened || !wallet.hasStoredWallet()) return;
    // Gift addresses are derived by WASM. Wait for the stored wallet to
    // open before deciding which pending entries belong to this network.
    opened.then(() => {
      const pending = new Set(wallet.pendingGifts());
      if (giftLink) pending.add(giftLink.secret);
      for (const secret of pending) take(secret);
    }, () => {});
  }, []);

  const create = () => {
    const making = wallet.createWallet({ mint: !GATED }).then(() => wallet.takeWallet());
    making.then(gifted.resolve, gifted.reject);
    making.then((fresh) => fresh && milestone("wallet_created"), () => {});
    take(giftLink.secret);
    // Whether the wallet is one made here, which the faucet has yet to welcome.
    return making;
  };

  return [notice, setNotice, take, create];
}

// A gift link opened where this browser holds no wallet. In a messenger's own
// browser that is probably not where the user's wallet is, and a wallet made
// there can be lost along with the gift, so nothing is made until they choose.
function GiftLanding({ secret, onCreate }) {
  const [have, setHave] = useState(false);
  // Where the gift stands (`giftStatus`), null while it is asked. A gift
  // that cannot be asked about is told as not ready: to ask again.
  const [gift, setGift] = useState(null);
  const [asks, setAsks] = useState(0);
  useEffect(() => {
    let live = true;
    setGift(null);
    wallet.giftStatus(secret).then(
      (found) => live && setGift(found),
      () => live && setGift({ status: "not_ready" }),
    );
    return () => void (live = false);
  }, [asks]);
  const inApp = inAppBrowser();
  const android = /Android/i.test(navigator.userAgent);
  const copier = useCopyToClipboard();
  const [copied, setCopied] = useState(false);
  // Out of the messenger, into the browser. Android: an intent, whose data
  // holds the secret's fragment ahead of the `#Intent;` that ends it. Elsewhere
  // (iOS): the x-safari-https scheme, which iOS 17+ opens Safari with from many
  // webviews; if the page is still showing after it, the share sheet, which
  // has Open in Safari; and with no share sheet, or one dismissed, the link
  // is copied to paste there. Best effort, like the check for the messenger.
  const openInBrowser = async () => {
    if (android) {
      location.href = `intent://${location.host}${location.pathname}#gift=${secret}#Intent;scheme=https;end`;
      return;
    }
    location.href = `x-safari-https://${location.host}${location.pathname}#gift=${secret}`;
    await new Promise((resolve) => setTimeout(resolve, 800));
    if (document.visibilityState !== "visible") return;
    try {
      await navigator.share({ url: giftUrl(secret) });
    } catch {
      setCopied(await copier.copy(giftUrl(secret)));
    }
  };
  const status = gift?.status;
  return (
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">
        {status === "claimed" ? "This gift was already redeemed" : status === "ready" ? `You've been sent ${formatBtc(gift.amount)}` : "You've been sent a gift"}
      </h1>
      {status === "claimed" && (
        <PressDepth onClick={() => location.assign(`${location.origin}${location.pathname}`)} className="h-11! w-full text-[15px]!">
          Open the app
        </PressDepth>
      )}
      {status === "not_ready" && (
        <>
          <p className="text-center text-[12.5px] leading-snug">This gift isn't ready yet, try again in a minute.</p>
          <PressDepth onClick={() => setAsks((n) => n + 1)} className="h-11! w-full text-[15px]!">
            Retry
          </PressDepth>
        </>
      )}
      {status === "ready" && inApp && (
        <p className="text-center text-[12.5px] leading-snug">
          This page opened inside the messenger. A wallet created here can be lost, along with the gift.
          {!android && " Tap Open in browser, then choose Safari in the sheet."}
        </p>
      )}
      {status === "ready" && (
        <AnimatePresence initial={false} mode="popLayout">
          <motion.div key={have ? "have" : "choose"} {...FADE} className={`flex flex-col gap-3 ${have ? "items-center" : ""}`}>
            {have ? (
              <>
                <p className="text-center text-[12.5px] leading-snug">Copy the link, then open your wallet in your browser, go to Send and paste it there.</p>
                <CopyPress value={giftUrl(secret)} label="Copy link" />
                <PressDepth onClick={() => setHave(false)}>Back</PressDepth>
              </>
            ) : (
              <>
                {inApp && (
                  <PressDepth onClick={openInBrowser} className="h-11! w-full text-[15px]!">
                    Open in browser
                  </PressDepth>
                )}
                <PressDepth onClick={() => setHave(true)} className="h-11! w-full text-[15px]!">
                  I have a wallet on this phone
                </PressDepth>
                <PressDepth onClick={onCreate} className="h-11! w-full text-[15px]!">
                  Create a new wallet here
                </PressDepth>
                {copied && <p className="text-center text-[12.5px] leading-snug">Link copied. Open your browser and paste it there.</p>}
              </>
            )}
          </motion.div>
        </AnimatePresence>
      )}
    </main>
  );
}

// The two ways on from a stored wallet of the network this app ran before a
// restart: save its file, which restores it wherever that network still
// runs, or remove it from this browser so a new wallet can be made. Removing
// takes a second tap, after the warning that it is gone from here.
function PreviousNetworkWallet({ onRemoved }) {
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // Not awaited before the share: the share sheet opens only within the tap.
  const save = () => {
    setError("");
    wallet.savePreviousNetworkKeyfile().catch((e) => setError(uiError(e, "Could not save the wallet file")));
  };
  const start = async () => {
    setError("");
    // Both taps are for one revision of the keyfile: if a newer one is
    // stored by either, the warning is withdrawn, and where a file was
    // saved, until the newer one is saved.
    if (!confirming) {
      try {
        wallet.askToDiscardPreviousNetworkWallet();
      } catch (e) {
        return setError(uiError(e, "Could not remove the previous wallet"));
      }
      return setConfirming(true);
    }
    setBusy(true);
    try {
      await wallet.discardPreviousNetworkWallet();
      onRemoved();
    } catch (e) {
      setError(uiError(e, "Could not remove the previous wallet"));
      setConfirming(false);
      setBusy(false);
    }
  };
  // The warning takes the explanation's place, so the banner stays short.
  return (
    <div className="flex flex-col gap-2">
      <p className="text-[12.5px] leading-relaxed text-black dark:text-white">
        {confirming
          ? "This removes the previous wallet from this browser. Without its saved file or its 12 words, it can't be recovered."
          : "The network was restarted, so this wallet's coins can't be used here. Save its file to keep it, then start a new wallet."}
      </p>
      <div className="flex flex-wrap gap-2">
        <PressDepth onClick={save} className="h-8!">Save previous wallet</PressDepth>
        <PressDepth onClick={start} disabled={busy} className="h-8!">
          {confirming ? "Remove it and start new" : "Start new wallet"}
        </PressDepth>
      </div>
      {error && <p className="text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}

// The wallet's 12 words, read from its keyfile, in the same grid: with the
// encrypted backup at the courier they restore the wallet. The wallet file
// restores it without the courier.
// The words stay in the grid while the modal closes, so it does not
// collapse as it fades.
function BackupWords() {
  const [words, setWords] = useState(null);
  const [open, setOpen] = useState(false);
  // Focus starts on the words, not on × with a ring around it.
  const shown = useRef(null);
  const show = async () => {
    await opened;
    setWords((await wallet.storedMnemonic()).split(" "));
    setOpen(true);
  };
  return (
    <>
      <BackupWordsButton onClick={show} />
      <Modal
        open={open}
        onClose={() => setOpen(false)}
        initialFocusRef={shown}
        title="Your 12 backup words"
        description="These words restore this wallet from its encrypted backup. Anyone with them can spend it."
        footer={
          <>
            <PressDepth onClick={() => wallet.saveKeyfile().catch(() => {})}>Save wallet file</PressDepth>
            <PressDepth onClick={() => setOpen(false)}>Done</PressDepth>
          </>
        }
      >
        <div ref={shown} tabIndex={-1} className="outline-none">
          {words && <MnemonicInput words={words} onChange={() => {}} readOnly />}
        </div>
      </Modal>
    </>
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

// A gift link's row button: copy the link again, or remove the row. Once the
// gift is received the link is no more offered, only Remove; nor is the link
// of a gift made on another network (`received` is set for both).
function GiftButton({ secret, received, unverified, onRemove }) {
  const [open, setOpen] = useState(false);
  // Whether the gift is this network's is not known yet (the wasm is
  // loading): nothing is offered until it is.
  if (unverified && !received) {
    return (
      <PressDepth aria-label="Gift link" disabled className="h-8! w-8! px-0!">
        <Icon path={COPY_ICON} className="size-[14px]" />
      </PressDepth>
    );
  }
  if (received) {
    return (
      <PressDepth aria-label="Remove" onClick={onRemove} className="h-8! w-8! px-0!">
        <Icon path={DELETE_ICON} className="size-[14px]" />
      </PressDepth>
    );
  }
  return (
    <Popover
      label="Gift link"
      open={open}
      onOpenChange={setOpen}
      side="left"
      className="p-2!"
      trigger={
        <PressDepth aria-label="Gift link" className="h-8! w-8! px-0!">
          <Icon path={COPY_ICON} className="size-[14px]" />
        </PressDepth>
      }
    >
      <div className="flex gap-2">
        <CopyPress value={giftUrl(secret)} label="Copy link" />
        <PressDepth
          onClick={() => {
            setOpen(false);
            onRemove();
          }}
          className="whitespace-nowrap"
        >
          <Icon path={DELETE_ICON} className="size-[14px]" />
          Remove
        </PressDepth>
      </div>
    </Popover>
  );
}

// A row's label, which names its counterparty: tapping it gives the address
// a name, and a payee whose request is remembered can be paid again from here.
function ContactLabel({ tx, contacts, nameContacts, onName, onPay }) {
  const contact = contacts[tx.counterparty] ?? {};
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const label = historyLabel(tx, contacts);
  const save = () => {
    const given = name.trim().toLowerCase();
    // A name another address has would put that contact's name on this one;
    // the name this address already has is kept as it is.
    const taken = given && given !== contact.name?.trim().toLowerCase() &&
      Object.entries(nameContacts).some(([address, c]) => address !== tx.counterparty && c.name?.trim().toLowerCase() === given);
    if (taken) return setError(`Another contact is called ${name.trim()}`);
    onName(tx.counterparty, { name: name.trim() || undefined });
    setOpen(false);
  };
  return (
    <Popover
      label={tx.direction === "INCOMING" ? "Name who you gave this address" : "Name this payee"}
      open={open}
      onOpenChange={(next) => {
        if (next) {
          setName(contact.name ?? "");
          setError("");
        }
        setOpen(next);
      }}
      side="bottom"
      align="start"
      // Below the row's other lines (its description and time), not over them.
      offset={8 + 18 * (historyDescription(tx) ? 2 : 1)}
      className="w-[280px] p-2.5! font-sans"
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
          onChange={(value) => {
            setName(value);
            setError("");
          }}
          maxLength={40}
          autoComplete="off"
          // One line, whatever the font: a label that wraps runs into the field. The count sits by Save.
          className="[&_label]:whitespace-nowrap"
          hint={error}
          invalid={!!error}
          hintRow={!!error}
        />
        <div className="flex flex-wrap items-center gap-2">
          <PressDepth type="submit">Save</PressDepth>
          {tx.direction === "OUTGOING" && tx.nullifier && (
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
          <span aria-hidden className="ml-auto font-mono text-[10.5px] tabular-nums">
            {name.length} / 40
          </span>
        </div>
      </form>
    </Popover>
  );
}

// A request asked, among the history (Asked Alice, when it was sent to a
// contact): tapping it shows its QR on Request, and the bin takes it off
// the list (a payment to it still arrives).
function RequestRow({ entry, onShow, onRemove }) {
  const state = requestState(entry);
  return (
    <>
      <PressDepth
        depth={0}
        onClick={onShow}
        aria-label="Show this request"
        wrapperClassName="min-w-0 flex-1"
        className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal!"
      >
        <span className="text-[14px] font-medium">{entry.to ? `${entry.delivery === "sending" || entry.delivery === "unconfirmed" ? "Request to" : "Asked"} ${entry.to}` : "Request"}</span>
        {entry.memo && <span className="w-full truncate text-[12px]">{entry.memo}</span>}
        {(entry.delivery === "sending" || entry.delivery === "unconfirmed") && <span className="text-[12px]">Delivery unconfirmed</span>}
        {entry.delivery === "unconfirmed" && entry.lastDeliveryError && <span className="w-full break-words text-[12px]">{entry.lastDeliveryError}</span>}
        <span className="text-[12px]">{timeAgo(entry.created)}</span>
      </PressDepth>
      <div className="flex shrink-0 items-center gap-3">
        <PressDepth aria-label="Remove this request" onClick={onRemove} className="h-8! w-8! px-0!">
          <Icon path={DELETE_ICON} className="size-[14px]" />
        </PressDepth>
        <div className="text-right tabular-nums">
          <div className="text-[14px] font-medium">{entry.amount ? formatBtc(entry.amount) : "Any amount"}</div>
          <div className="text-[12px]">
            <Swap id={state}>{state}</Swap>
          </div>
        </div>
      </div>
    </>
  );
}

// The ask of the faucet, among the history, until its payment shows there
// instead: Queued once the faucet has it, and Not queued, with why and
// Retry, when it never got there. Queued asks and recovery requests stay
// retryable: the faucet can lose an unpaid queue or stop proof delivery.
// A queued ask whose payment has not arrived after a few minutes reads
// No payment yet rather than Queued, so a stalled ask does not look fine.
// The bin drops the row; a payment to it still arrives.
function FaucetRow({ entry, busy, welcomeAvailable, coordinationAvailable, onRetry, onRemove }) {
  const failed = entry.state === "failed";
  const recovering = entry.state === "recovering";
  const queued = entry.state === "queued";
  useFaucetStalled([entry]);
  const stalled = faucetAskStalled(entry);
  const uncertain = coordinationAvailable && faucetAskIsUncertain(entry, busy);
  const interrupted = entry.state === "interrupted" || (uncertain && !entry.provider);
  const restart = uncertain && entry.provider;
  const state = !coordinationAvailable && entry.state === "asked" ? "Submission unavailable" : restart ? (entry.claim ? "Claim not finished" : "Sign-in not finished") : interrupted ? "Check request" : failed ? "Not queued" : recovering ? "Recovery requested" : stalled ? "No payment yet" : entry.state === "queued" ? "Queued" : "Asking…";
  return (
    <>
      <div className="flex min-w-0 flex-1 flex-col">
        <span className="text-[14px] font-medium">Asked Faucet</span>
        {!coordinationAvailable && <span className="w-full text-[12px] leading-snug">Use HTTPS and an up-to-date browser to submit faucet requests.</span>}
        {failed && entry.note && <span className="w-full text-[12px] leading-snug text-red-600 dark:text-red-400">{entry.note}</span>}
        {interrupted && <span className="w-full text-[12px] leading-snug">Retry checks the same request; its payment may still arrive.</span>}
        {restart && <span className="w-full text-[12px] leading-snug">Ask again to continue.</span>}
        {queued && <span className="w-full text-[12px] leading-snug">{stalled ? "The payment hasn't arrived yet. Retry to ask the faucet again." : "Retry if the payment does not arrive; an earlier payment may still arrive."}</span>}
        <span className="text-[12px]">{timeAgo(entry.created)}</span>
      </div>
      <div className="flex shrink-0 items-center gap-3">
        {coordinationAvailable && (failed || recovering || queued || interrupted || restart) && (!entry.unavailable || welcomeAvailable) && (
          <PressDepth onClick={onRetry} disabled={busy} className="h-8!">
            {restart ? "Ask again" : "Retry"}
          </PressDepth>
        )}
        <PressDepth aria-label="Remove this ask" onClick={onRemove} className="h-8! w-8! px-0!">
          <Icon path={DELETE_ICON} className="size-[14px]" />
        </PressDepth>
        <div className="text-right tabular-nums">
          {entry.amount ? <div className="text-[14px] font-medium">{formatBtc(entry.amount)}</div> : null}
          <div className={`text-[12px] ${failed ? "text-red-600 dark:text-red-400" : ""}`}>
            <Swap id={state}>{state}</Swap>
          </div>
        </div>
      </div>
    </>
  );
}

// A request sent to this wallet, among the history: the address it pays,
// by the name saved for that address if any, and what it asks, with its
// message. A tap, or Pay, opens Send with it; Paid once this wallet has paid
// it; the bin dismisses it.
function RequestedRow({ entry, contacts, onPay, onDismiss }) {
  const who = contacts[entry.address]?.name ?? shortAddress(entry.address);
  const lines = (
    <>
      <span className="w-full truncate text-[14px] font-medium">
        {who} requests {entry.amount ? formatBtc(entry.amount) : "a payment"}
      </span>
      {entry.memo && <span className="w-full truncate text-[12px]">{entry.memo}</span>}
      <span className="text-[12px]">{timeAgo(entry.created)}</span>
    </>
  );
  return (
    <>
      {entry.paid ? (
        <div className="flex min-w-0 flex-1 flex-col">{lines}</div>
      ) : (
        <PressDepth
          depth={0}
          onClick={onPay}
          aria-label="Pay this request"
          wrapperClassName="min-w-0 flex-1"
          className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal!"
        >
          {lines}
        </PressDepth>
      )}
      <div className="flex shrink-0 items-center gap-3">
        <PressDepth aria-label="Dismiss this request" onClick={onDismiss} className="h-8! w-8! px-0!">
          <Icon path={DELETE_ICON} className="size-[14px]" />
        </PressDepth>
        <Swap id={entry.paid ? "paid" : "pay"}>
          {entry.paid ? (
            <span className="text-[12px]">Paid</span>
          ) : (
            <PressDepth onClick={onPay} className="h-8!">
              Pay
            </PressDepth>
          )}
        </Swap>
      </div>
    </>
  );
}

// Queued payments first, newest first, then the wallet's history with the
// requests asked and sent to this wallet among it by time (the transfers
// kept in their order).
function History({ transfers, queued, gifts, requests, requested, price, contacts, nameContacts, faucetBusy, welcomeAvailable, coordinationAvailable, onName, onPay, onResend, onRemove, onRemoveGift, onShowRequest, onRemoveRequest, onDismissRequested, onRetryFaucet, onUnlockWithdrawals }) {
  const waiting = [...queued].reverse().map((q) => ({
    id: q.id,
    direction: "OUTGOING",
    amount: q.amount,
    status: "QUEUED",
    created: q.created,
    queued: q,
  }));
  // A gift made on another network (before a restart of this one) keeps its
  // row, to be removed, but its link is not offered: opened here it names
  // another address than the one the gift was paid to.
  // Before the wasm is in, where a gift was made cannot be told
  // (`undefined`): its row offers neither its link, which on another network
  // names an address nothing was paid to, nor Remove, which would delete
  // the secret of a gift that may be this network's.
  const given = [...gifts].reverse().map((g) => {
    const here = wallet.givenHere(g);
    return {
      id: `gift-${g.id}`,
      direction: "OUTGOING",
      amount: g.amount,
      status: "GIFT",
      created: g.created,
      memo: g.status === "claimed" ? "" : here === false ? "Its link no longer works here" : "Not claimed yet. Copy the link to share it.",
      gift: g,
      giftHere: here,
    };
  });
  const rows = [...transfers];
  for (const row of [
    ...requests.map((entry) => ({
      id: entry.faucet ? JSON.stringify(["faucet", entry.attempt ?? null, entry.request, entry.created]) : entry.request,
      created: entry.created, asked: entry,
    })),
    ...requested.map((entry) => ({ id: `from-${entry.request}`, created: entry.created, requested: entry })),
  ]) {
    const at = rows.findIndex((t) => t.created && t.created < row.created);
    rows.splice(at < 0 ? rows.length : at, 0, row);
  }
  const landing = transfers.some((t) => t.direction === "OUTGOING" && t.status === "PENDING");
  return (
    <section>
      <ul className="relative">
        <AnimatePresence initial={false} mode="popLayout">
          {[...waiting, ...given, ...rows].map((tx) => {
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
                {tx.asked?.faucet ? (
                  <FaucetRow entry={tx.asked} busy={faucetBusy} welcomeAvailable={welcomeAvailable} coordinationAvailable={coordinationAvailable} onRetry={() => onRetryFaucet(tx.asked)} onRemove={() => onRemoveRequest(tx.asked)} />
                ) : tx.asked ? (
                  <RequestRow entry={tx.asked} onShow={() => onShowRequest(tx.asked)} onRemove={() => onRemoveRequest(tx.asked)} />
                ) : tx.requested ? (
                  <RequestedRow entry={tx.requested} contacts={contacts} onPay={() => onPay(tx.requested.request)} onDismiss={() => onDismissRequested(tx.requested)} />
                ) : (
                  <>
                    <div className="min-w-0">
                      <div className="text-[14px] font-medium">
                        {tx.counterparty && !tx.withdrawal ? (
                          <ContactLabel tx={tx} contacts={contacts} nameContacts={nameContacts} onName={onName} onPay={onPay} />
                        ) : (
                          <Swap id={historyLabel(tx)}>{historyLabel(tx)}</Swap>
                        )}
                      </div>
                      {desc && <div className="truncate text-[12px] text-black dark:text-white">{desc}</div>}
                      <div className="text-[12px] text-black dark:text-white">{tx.created ? timeAgo(tx.created) : ""}</div>
                    </div>
                    <div className="flex shrink-0 items-center gap-3">
                      {/* Only the payer hands a proof on. */}
                      {tx.queued ? (
                        <QueuedButton landing={landing} onResend={() => onResend(tx.queued)} onRemove={() => onRemove(tx.queued)} />
                      ) : tx.gift ? (
                        <GiftButton secret={tx.gift.secret} received={tx.gift.status === "claimed" || tx.giftHere === false} unverified={tx.giftHere === undefined} onRemove={() => onRemoveGift(tx.gift)} />
                      ) : (
                        tx.withdrawal?.needsToken ? (
                          <PressDepth onClick={onUnlockWithdrawals}>Unlock</PressDepth>
                        ) : (
                          !incoming && !tx.withdrawal && <ProofButton id={tx.id} ready={tx.status === "COMPLETED"} handOver={tx.courier === null} />
                        )
                      )}
                      <div className="text-right tabular-nums">
                        <div className={`text-[14px] font-medium ${tx.queued || tx.gift ? "" : incoming ? "text-green-700 dark:text-[#4caf50]" : "text-red-600 dark:text-[#f44336]"}`}>
                          {tx.gift ? "" : incoming ? "+" : "-"}
                          {formatBtc(tx.amount)}
                        </div>
                        <div className="text-[12px] text-black dark:text-white">{formatUsd(tx.amount, price)}</div>
                      </div>
                    </div>
                  </>
                )}
              </motion.li>
            );
          })}
        </AnimatePresence>
      </ul>
    </section>
  );
}

export function App() {
  const [metadataIdentity, setMetadataIdentity] = useState(() => metadata.identity);
  const [metadataRevision, setMetadataRevision] = useState(() => metadata.revision);
  const lastMetadataIdentity = useRef(metadata.identity);
  const lastMetadataGeneration = useRef(metadata.generation);
  const walletGeneration = useRef(0);
  const [walletFrameKey, setWalletFrameKey] = useState(0);
  const renderedGeneration = walletGeneration.current;
  // Local taps take effect while their durable mutations wait behind SDK
  // traffic. Keep these changes separate from saved state so rehydration
  // cannot resurrect a pending removal, and failure can restore the row.
  const localChanges = useRef(new Map());
  const [pendingChanges, setPendingChanges] = useState(new Map());
  const shownList = (key, saved) => [...pendingChanges.values()].reduce(
    (list, pending) => pending.key === key ? pending.change(list) : list, saved);
  const changeLocally = (key, operation, change, save, retainOnFailure = false) => {
    const id = JSON.stringify([metadata.identity, walletGeneration.current, key, operation]);
    const existing = localChanges.current.get(id);
    if (existing && !existing.failed) return existing.promise;
    const pending = { key, operation, change };
    localChanges.current.set(id, pending);
    setPendingChanges(new Map(localChanges.current));
    // Start now, capturing the wallet binding before any await or switch.
    let retained = false;
    pending.promise = save().then((saved) => {
      // Queue has consumed its source draft. Keep its unsaved rows visible
      // as the one recoverable intent while Retry saving is available.
      retained = retainOnFailure && saved === false;
      pending.failed = retained;
      return saved;
    }).finally(() => {
      if (retained) return;
      if (localChanges.current.get(id) !== pending) return;
      localChanges.current.delete(id);
      setPendingChanges(new Map(localChanges.current));
    });
    return pending.promise;
  };
  const [screen, setScreen] = useState(initialScreen);
  const [loginError, setLoginError] = useState("");
  const [balance, setBalance] = useState(cache.balance ?? null);
  const [transfers, setTransfers] = useState(cache.transfers ?? []);
  const [contactHistory, setContactHistory] = useState(null);
  const prunedContactHistory = useRef(null);
  const [price, setPrice] = useState(cache.price ?? 0);
  // `dir` is the side the pane comes in from: 1 from the right, -1 from the left.
  const [{ tab, dir }, setView] = useState({ tab: "activity", dir: 1 });
  // Reduced motion: panes only fade.
  const shift = useReducedMotion() ? 0 : dir;
  const [sendStart, setSendStart] = useState({ address: "", key: 0 });
  // Each wallet session owns a draft holder. Exiting panes retain the old
  // holder, so their late effects cannot restore the replaced wallet's draft.
  const sendDraft = useRef({ current: null });
  const [queued, setQueued] = useState(() => readJson(QUEUED_KEY, []));
  // Paid or successfully removed rows must not become sendable again from
  // stale hydration or an earlier queued-add retry during this wallet session.
  const removedQueued = useRef(new Set());
  const shownQueued = shownList(QUEUED_KEY, queued).filter((entry) => !removedQueued.current.has(entry.id));
  // Written only on a change: each write wakes every other tab.
  const updateQueued = (operation, change, onSaved) => updateSavedList(setQueued, QUEUED_KEY, operation, (list) => {
    const next = change(list);
    return operation.startsWith("add:") ? next.filter((entry) => !removedQueued.current.has(entry.id)) : next;
  }, onSaved);
  const removeQueued = (id) => updateQueued(`remove:${id}`,
    (list) => list.some((entry) => entry.id === id) ? list.filter((entry) => entry.id !== id) : list,
    () => removedQueued.current.add(id));
  const completeQueued = (id) => {
    if (!id) return;
    removedQueued.current.add(id);
    setQueued((list) => list.filter((entry) => entry.id !== id));
    removeQueued(id);
  };
  const [gifts, setGifts] = useState(readGifts);
  const syncGifts = () => setGifts(readGifts());
  // Which network a gift was made on is known once the wasm has loaded: its
  // row is drawn again then.
  useEffect(() => {
    let live = true;
    Promise.resolve(opened).catch(() => {}).then(() => live && syncGifts());
    return () => void (live = false);
  }, []);
  useEffect(() => {
    const sync = (event) => givenGiftStore.handlesStorageEvent(event) && syncGifts();
    addEventListener("storage", sync);
    return () => removeEventListener("storage", sync);
  }, []);
  const [request, setRequest] = useState("");
  // The wallet `request` was issued by, and the wallet verified to be
  // stored here since Request was last opened (`{ owner }`, `null` while the
  // check is pending): until it is, no request is shown, and one is shown
  // only for the wallet that issued it. The count tells a later opening, or
  // a change of wallet, from the one a check was started for.
  const requestOwner = useRef(null);
  const [requestCheck, setRequestCheck] = useState(null);
  const requestOpening = useRef(0);
  useEffect(() => stopPaymentLinks, []);
  // What `request`, the link and the check hold now, for a check started
  // outside a render.
  const requestNow = useRef(request);
  requestNow.current = request;
  const requestLinkNow = useRef("");
  const requestCheckNow = useRef(null);
  requestCheckNow.current = requestCheck;
  // Set with its ref: a check started before the next render (a wallet event
  // right after a link's expiry) must see what was just set, not what the
  // last render showed.
  const setCheck = (check) => {
    requestCheckNow.current = check;
    setRequestCheck(check);
  };
  // A payment came in since the request was taken: it may have paid it.
  const requestUsed = useRef(false);
  const [requestLink, setRequestLink] = useState("");
  requestLinkNow.current = requestLink;
  // Activity opens a code for this visit without changing the preferred mode.
  const [requestInitialMode, setRequestInitialMode] = useState(null);
  // The top section above the tab bar: Send puts the balance or the payments there.
  const [sendTop, setSendTop] = useState(null);
  // Request's top section: the amount it asks, which Request puts there.
  const [requestTop, setRequestTop] = useState(null);
  // Request's foot above the tab bar, which Request fills by view: none on
  // its pad, whose room then goes to the pane, as on Send.
  const [requestFoot, setRequestFoot] = useState(null);
  // Send's foot above the tab bar: the contacts' two actions, which Send puts there while it asks who to pay.
  const [sendFoot, setSendFoot] = useState(null);
  const [sendHasFoot, setSendHasFoot] = useState(false);
  const [requestHasFoot, setRequestHasFoot] = useState(true);
  const [failure, setFailure] = useState(null);
  const [metadataFailures, setMetadataFailures] = useState({});
  const updateSavedList = (set, key, operation, change, onSaved) => {
    const save = async () => {
      const owner = metadata.identity;
      const generation = walletGeneration.current;
      const current = () => metadata.isCurrent(owner) && generation === walletGeneration.current;
      // Repeated taps retry one intent; different intents keep their own retry.
      // A dismissed background failure stays hidden until storage recovers.
      const id = JSON.stringify([owner, key, operation]);
      const saved = await updateWalletList(set, key, change, (error) => setMetadataFailures((all) => {
        if (!current()) return all;
        return { ...all, [id]: {
          key: id,
          dismissed: key === REQUESTED_KEY && all[id]?.dismissed,
          title: "Could not save wallet data",
          detail: uiError(error, "Browser storage is unavailable"),
          action: () => {
            if (!current()) return;
            updateSavedList(set, key, operation, change, onSaved);
          },
        } };
      }));
      // Retried removals must cancel earlier queued additions too. Apply
      // completion bookkeeping only while this wallet is still current.
      if (saved && current()) onSaved?.();
      if (saved) setMetadataFailures((all) => {
        if (!current() || !(id in all)) return all;
        const { [id]: resolved, ...remaining } = all;
        return remaining;
      });
      return saved;
    };
    return key === REQUESTED_KEY ? save() : changeLocally(key, operation, change, save, key === QUEUED_KEY && operation.startsWith("add:"));
  };
  const [backupFailure, setBackupFailure] = useState(null);
  const [publicationFailure, setPublicationFailure] = useState(null);
  const [giftNotice, setGiftNotice, takeGift, createGiftWallet] = useGift();
  const [contacts, updateContact, retainFaucetContacts] = useContacts();
  const [savedRequests, setRequests] = useState(() => readJson(REQUESTS_KEY, []));
  const requests = shownList(REQUESTS_KEY, savedRequests);
  useStoredBy(REQUESTS_KEY, setRequests, []);
  const requestHistory = useMemo(() => createRequestHistory({
    storage: metadata.bind(), key: REQUESTS_KEY,
    changed: (list) => { if (metadata.isCurrent(metadataIdentity)) setRequests((previous) => JSON.stringify(previous) === JSON.stringify(list) ? previous : list); },
  }), [metadataIdentity, metadataRevision]);
  const [savedWelcome, setSavedWelcome] = useState(() => readJson(FAUCET_WELCOME_KEY, null));
  useStoredBy(FAUCET_WELCOME_KEY, setSavedWelcome, null);
  const faucetContext = useMemo(() => createFaucetHistory({
    storage: metadata.bind(),
    changed: (list) => setRequests((previous) => JSON.stringify(previous) === JSON.stringify(list) ? previous : list),
    welcomeChanged: setSavedWelcome,
  }), [metadataIdentity, metadataRevision]);
  // Requests sent to this wallet: kept here as the wallet lists them, which
  // it does only from the session's courier pulls (its newest 50, fewer
  // than kept here), and their dismissals kept apart, so that one a later
  // pull brings back stays dismissed.
  const [requested, setRequested] = useState(() => readJson(REQUESTED_KEY, []));
  useStoredBy(REQUESTED_KEY, setRequested, []);
  const updateRequested = (change) => updateSavedList(setRequested, REQUESTED_KEY, "refresh", change);
  const [dismissed, setDismissed] = useState(() => readJson(DISMISSED_KEY, []));
  useStoredBy(DISMISSED_KEY, setDismissed, []);
  const dismissRequested = (request) => updateSavedList(setDismissed, DISMISSED_KEY, request, (list) =>
    list.includes(request) ? list : [request, ...list].slice(0, 100));
  const shownDismissed = shownList(DISMISSED_KEY, dismissed);
  const shownRequested = requested.filter((entry) => !shownDismissed.includes(entry.request));
  useStoredBy(QUEUED_KEY, setQueued, []);
  // The request asked that Request shows (its `request`), or null for the
  // any-amount one; picked there or from its row in Activity.
  const [shownRequest, setShownRequest] = useState(() => readJson(SHOWN_REQUEST_KEY, null));
  useStoredBy(SHOWN_REQUEST_KEY, setShownRequest, null);
  const shownRequestNow = useRef(shownRequest);
  shownRequestNow.current = shownRequest;
  const showRequest = (request) => {
    if (renderedGeneration !== walletGeneration.current || !metadata.identity || (metadataIdentity && !metadata.isCurrent(metadataIdentity))) return;
    writeJson(SHOWN_REQUEST_KEY, request);
    setShownRequest(request);
  };
  // Storage failures while matching payments leave the wallet open and
  // expose a retry, while asks still require persistence before sending.
  const { error: requestHistoryError, retry: retryRequestHistory, flush: reconcileRequestPayments } = useRequestPayments(requestHistory, transfers, JSON.stringify([metadataIdentity, walletGeneration.current]));
  const requestActions = createRequestActions({ wallet, ready: opened, history: requestHistory, beforeAsk: reconcileRequestPayments });
  const readyRequestContext = useRef(null);
  const requestContextWaiters = useRef(new Set());
  useLayoutEffect(() => {
    readyRequestContext.current = { owner: metadataIdentity, generation: walletGeneration.current, actions: requestActions, faucet: faucetContext };
    const waiters = [...requestContextWaiters.current];
    requestContextWaiters.current.clear();
    for (const resolve of waiters) resolve();
  }, [metadataIdentity, requestHistory, reconcileRequestPayments, faucetContext]);
  // Initial loading may finish after a tap. Wait for the matching committed
  // context, so no address is issued through an inactive history binding.
  const requestContextWhenReady = async (owner, generation) => {
    await opened;
    for (;;) {
      const active = metadata.identity;
      if (generation !== walletGeneration.current || (owner && owner !== active)) throw new Error("Wallet changed; retry with the current wallet");
      const context = readyRequestContext.current;
      if (active && context?.owner === active && context.generation === generation) return context;
      await new Promise((resolve) => requestContextWaiters.current.add(resolve));
    }
  };
  const createRequest = async (...args) => {
    const { actions } = await requestContextWhenReady(metadataIdentity, renderedGeneration);
    const entry = await actions.create(...args);
    // The request just made is shown as a saved one, so for the wallet
    // verified to be stored now: the one that issued it, which may not have
    // been here, or opened, when Request was. The same check decides the
    // any-amount request behind it: if another wallet is here by now, or
    // none can be told, that one is not left on screen in its place.
    await revealHeld();
    return entry;
  };
  const askContactRequest = async (...args) => {
    const { actions } = await requestContextWhenReady(metadataIdentity, renderedGeneration);
    return actions.ask(...args);
  };
  const seen = useRef(null);
  // The balance shown from the cache is replaced by the wallet's first
  // reading without rolling to it: a change while the page was closed is
  // not news. Later changes roll.
  const [balanceRead, setBalanceRead] = useState(false);
  const live = useRef({});
  live.current = { tab };

  useEffect(() => {
    const sync = () => {
      const owner = metadata.identity;
      const previous = lastMetadataIdentity.current;
      const previousGeneration = lastMetadataGeneration.current;
      const generationChanged = previousGeneration !== null && metadata.generation !== null && previousGeneration !== metadata.generation;
      lastMetadataIdentity.current = owner;
      lastMetadataGeneration.current = metadata.generation;
      setMetadataIdentity(owner);
      setMetadataRevision(metadata.revision);
      // Same-owner cleanup notifications rehydrate the owned lists through
      // useStoredBy; they must not restore another wallet's display cache.
      if (previous === owner && !generationChanged) return;
      const switched = previous && (previous !== owner || generationChanged);
      const cached = switched ? {} : readJson(CACHE_KEY, {});
      setBalance(cached.balance ?? null);
      setTransfers(cached.transfers ?? []);
      seen.current = null;
      if (switched) {
        walletGeneration.current++;
        sendDraft.current = { current: null };
        removedQueued.current.clear();
        localChanges.current.clear();
        setPendingChanges(new Map());
        setWalletFrameKey(walletGeneration.current);
        setRequest("");
        setRequestLink("");
        requestUsed.current = false;
        requestOwner.current = null;
        requestOpening.current++;
        setSendStart((prev) => ({ address: "", key: prev.key + 1 }));
        setView({ tab: "activity", dir: 1 });
        setFailure(null);
        setMetadataFailures({});
      }
    };
    const unsubscribe = metadata.subscribe(sync);
    sync();
    return unsubscribe;
  }, []);

  useEffect(() => {
    const fetchPrice = async () => {
      try {
        const res = await fetch("https://mempool.space/api/v1/prices");
        const { USD } = await res.json();
        // A third party's answer: anything but a positive number is ignored.
        if (Number.isFinite(USD) && USD > 0) {
          setPrice(USD);
          writeCache({ price: USD });
        }
      } catch {}
    };
    fetchPrice();
    const timer = setInterval(fetchPrice, PRICE_POLL_MS);
    return () => clearInterval(timer);
  }, []);

  // The latest `refresh`, for work started from inside one.
  const refreshRef = useRef(null);

  // Where each gift this wallet made stands, until it is claimed: looked up
  // from the refresh, at most every GIFT_CHECK_MS however often that runs,
  // and never in its way.
  const giftsChecked = useRef(0);
  const checkGifts = async () => {
    if (Date.now() - giftsChecked.current < GIFT_CHECK_MS) return;
    giftsChecked.current = Date.now();
    for (const g of readGifts()) {
      if (g.status === "claimed" || Date.now() - Date.parse(g.created) >= GIFT_KEPT_MS) continue;
      // A record saved before records carried the address its gift was made
      // at says nothing of its network: it is offered again once this
      // network shows the gift was made here.
      if (typeof g.address !== "string") {
        try {
          const address = await wallet.giftMadeHere(g.secret);
          if (address) {
            givenGiftStore.locate(g.id, address);
            syncGifts();
            g.address = address;
          }
        } catch {}
      }
      // A gift of another network has no status on this one.
      if (!wallet.givenHere(g)) continue;
      try {
        const { status } = await wallet.giftStatus(g.secret);
        givenGiftStore.advance(g.id, status);
        syncGifts();
      } catch {}
    }
  };

  const refresh = useCallback(async () => {
    try {
      await opened;
      const owner = metadata.identity;
      const generation = walletGeneration.current;
      const savedAsks = wallet.FAUCET ? readJson(REQUESTS_KEY, []) : [];
      const pendingFaucets = Array.isArray(savedAsks) ? savedAsks.filter((entry) => entry?.faucet).map((entry) => entry.address) : [];
      const { available } = await wallet.getBalance();
      const { transfers: history, requested: asking, publicationFailure: publication } = await wallet.getHistory(20);
      if (!metadata.isCurrent(owner) || generation !== walletGeneration.current) return;
      setPublicationFailure(publication);
      // New requests first; one this wallet has paid stays paid.
      updateRequested((list) => {
        const fresh = asking.filter((r) => !list.some((e) => e.request === r.request)).reverse();
        const paid = list.map((e) => e.paid || asking.some((r) => r.request === e.request && r.paid));
        if (!fresh.length && paid.every((p, i) => p === list[i].paid)) return list;
        return [...fresh, ...list.map((e, i) => ({ ...e, paid: paid[i] }))].slice(0, 100);
      });
      setBalance(available);
      setBalanceRead(true);
      // Unchanged history keeps its array, so the rows do not render again.
      setTransfers((prev) => (JSON.stringify(prev) === JSON.stringify(history) ? prev : history));
      if (wallet.FAUCET) setContactHistory({ owner: JSON.stringify([owner, generation]), transfers: history, pendingFaucets });
      writeCache({ balance: available, transfers: history });
      setBackupFailure(wallet.backupError());
      checkGifts();
      checkWithdrawals();
      // A payment being sent again has gone once nothing sent is pending.
      if (!history.some((t) => t.direction === "OUTGOING" && t.status === "PENDING")) setFailure((f) => (f?.resending ? null : f));
      // A payment to the request on screen: show it arriving in Activity.
      const fresh = trackReceivedTransfers(history, seen);
      if (fresh) {
        setGiftNotice(null);
        requestUsed.current = true;
      }
      if (fresh && live.current.tab === "request") showTab("activity");
    } catch {
    } finally {
      // A refresh follows every change another tab makes to the wallet, and
      // fails once it is gone: Request is checked again either way.
      if (live.current.tab === "request") verifyShownRef.current?.();
    }
  }, []);
  refreshRef.current = refresh;

  // Ask the bridge where unsettled withdrawals stand, and make any claim it
  // does not hold yet. The wallet's own record says which are unsettled, so
  // one whose payment has left Activity's page is still followed.
  const withdrawalsChecked = useRef({ checked: 0, retried: 0 });
  // The withdrawals whose claim the bridge refused for its token with no
  // kept token left to try, by payment id: Activity offers to unlock.
  const [needingToken, setNeedingToken] = useState([]);
  const shownTransfers = useMemo(
    () => (needingToken.length ? transfers.map((t) => (t.withdrawal && needingToken.includes(t.id) ? { ...t, withdrawal: { ...t.withdrawal, needsToken: true } } : t)) : transfers),
    [transfers, needingToken],
  );
  // After a post is claimed for a waiting withdrawal: claim it now.
  const claimAfterUnlock = () => {
    withdrawalsChecked.current = { checked: 0, retried: 0 };
    refreshRef.current?.();
  };
  const checkWithdrawals = async () => {
    if (!wallet.withdrawals.available) return;
    try {
      // One wallet throughout: if another is installed meanwhile, the rest
      // of this check is refused and left for the next one.
      const owner = await wallet.withdrawals.owner();
      const before = await wallet.withdrawals.states(owner);
      const now = Date.now();
      if (!withdrawalCheckDue(before, now, withdrawalsChecked.current)) return;
      withdrawalsChecked.current = { checked: now, retried: now };
      const list = await claimWithdrawals({
        list: (token) => wallet.withdrawals.list(owner, token),
        gate: async () => {
          const status = await wallet.withdrawals.status();
          if (!status.gate || status.owner !== owner) return null;
          await settleWithdrawalTokens(owner, status.gate);
          return { gate: status.gate, owner };
        },
        tokens: withdrawalTokens,
        lock: tokenLock,
      });
      const stuck = list.filter((w) => w.needs_token).map((w) => String(w.id));
      setNeedingToken((prev) => (prev.join() === stuck.join() ? prev : stuck));
      // Activity shows a change at once; the next check is a while off.
      if (list.some((w) => before.some((b) => b.id === w.id && b.state !== w.state))) setTimeout(() => refreshRef.current?.(), 0);
    } catch {}
  };

  useEffect(() => {
    if (screen !== "wallet") return;
    let cancelled = false;
    let timer = null;
    opened.then(
      () => {
        if (cancelled) return;
        // Ask the browser not to evict the wallet when it runs short of space.
        navigator.storage?.persist?.().catch(() => {});
        refresh();
      },
      (e) => {
        if (cancelled) return;
        // One made on the network this app ran before a restart never opens
        // here: Retry would only fail again. The user saves its file or
        // removes it (`PreviousNetworkWallet`). Removed, the page loads again
        // as on a first visit, with nothing kept of the failed open: the
        // login (or a gift link's landing), where Create, the words and a
        // saved file work as in a browser that never held a wallet.
        if (wallet.hasStoredWallet() && wallet.storedIsOtherNetwork()) {
          setFailure({
            key: Date.now(),
            title: "This wallet is from before a restart",
            persistent: true,
            body: <PreviousNetworkWallet onRemoved={() => location.reload()} />,
          });
          return;
        }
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
      if (event.type === "wallet_changed" || event.type === "wallet_reloaded") invalidateShownRef.current?.();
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

  // `amount` and `queued` (its id) when a queued payment is sent again;
  // `contact`, a contact link's, to offer to save.
  // `withdraw`: Send opened for a Bitcoin address, from Activity's Withdraw.
  // `unlock`: straight to the post that unlocks withdrawals, for a claim
  // waiting on a token.
  const openSend = useCallback((address = "", amount = 0, queued = null, contact = null, withdraw = false, unlock = false, link = null) => {
    if (queued && removedQueued.current.has(queued)) return;
    // Remove only retired queue items: the other scheduled payments and
    // the selected survivor keep their place in Send.
    sendDraft.current.current = filterSendDraft(sendDraft.current.current, (p) => !p.queued || !removedQueued.current.has(p.queued));
    setSendStart((prev) => ({ address, amount, queued, contact, withdraw, unlock, link, key: prev.key + 1 }));
    showTab("send");
  }, [showTab]);

  useEffect(() => {
    if (screen !== "wallet" || !(pendingProtocolPayment || pendingContact)) return;
    const payment = pendingContact ? "" : normalizeScannedPayment(pendingProtocolPayment);
    const contact = pendingContact;
    pendingProtocolPayment = pendingContact = null;
    if (payment || contact) openSend(payment, 0, null, contact);
  }, [screen, openSend]);

  // Put on Request what one check of the stored wallet allows: `held`, the
  // request it showed before, if the wallet verified is the one that issued
  // it, else a request that wallet issued ahead, else a payment link. No
  // address shows unless the wallet stored here is verified to be the one
  // that issued it (`checkStored`): another tab can have replaced the
  // wallet, or the network restarted as another, since it was issued, and a
  // payment to such an address is lost. One check gives the owner and, with
  // no pause after it, the request shown for that owner: two checks could
  // find two wallets, and show one's request, or its saved list, as verified
  // for the other. A check that fails, or a request that cannot be taken
  // (its cache could not be written), shows no address either.
  const showChecked = async (held, opening, again = false) => {
    let owner;
    let holds = () => false;
    let next = "";
    try {
      walletIsOpen();
      const check = await wallet.checkStored();
      if (opening !== requestOpening.current) return;
      // No address before the wallet is this tab's to use: Create shows the
      // wallet while the one made ahead is still being taken as the user's
      // (`takeWallet`), and until that succeeds a restore in another tab
      // may replace it, and with it any address handed out here. A link
      // shows meanwhile, which posts nothing until the wallet has opened,
      // and the check is made again then (`again`: that link stays if
      // there is still no request to show). A wallet that does not open
      // shows no address.
      if (!walletIsOpen()) {
        // Once, and only when the opening awaited did open a wallet: one
        // that ended with none open (`unlocked: false`) has already
        // settled, and would bring this check straight back, over and over.
        if (!again) {
          walletOpened().then(
            (result) => result?.unlocked !== false && opening === requestOpening.current && showChecked(held, opening, true),
            () => {},
          );
        }
        throw new Error("The wallet is not open yet");
      }
      owner = check.owner;
      holds = check.holds;
      if (held && owner && owner === requestOwner.current && holds(held)) next = held;
      else {
        // A request that cannot be taken (its cache could not be written)
        // leaves a link, for the wallet this check did verify: the owner
        // stands, so the link is not taken for another wallet's and replaced
        // at every later check.
        try {
          next = check.take() || "";
        } catch {}
      }
    } catch {
      if (opening !== requestOpening.current) return;
      owner = undefined;
      holds = () => false;
      next = "";
    }
    if (next !== held) requestUsed.current = false;
    requestOwner.current = next ? owner : null;
    // Noted at once, as the link below is: a check made again before the
    // next render (the wallet changed in another tab) must test the address
    // just selected, not find none and keep it for the owner's sake.
    requestNow.current = next;
    setRequest(next);
    // Without a request (the wallet cannot issue one yet) a payment link
    // shows instead. One offered before keeps trying for its own payer.
    // (Noted at once, not at the next render: the check made again as the
    // wallet opens can come before it, and would offer a second link.)
    const link = next ? "" : (again && requestLinkNow.current) || offerPaymentLink(expireLink);
    requestLinkNow.current = link;
    setRequestLink(link);
    setCheck({ owner: owner ?? null, holds });
  };

  // A link whose request was never posted in its payer's wait is no longer
  // offered: a payer opening it now would wait for nothing. On Request, a
  // fresh one, or a request, takes its place.
  const expireLink = (link) => {
    if (requestLinkNow.current !== link) return;
    requestLinkNow.current = "";
    setRequestLink("");
    if (live.current.tab !== "request") return;
    const opening = ++requestOpening.current;
    setCheck(null);
    showChecked("", opening);
  };

  // While Request is open, look again at the wallet stored here, and at the
  // destination on show: the request, the saved request picked to show, or
  // the request a link has posted (or may have: `postedLinks`). When the
  // wallet is no longer the one Request was checked for, or its keyfile no
  // longer holds that destination (an older file of it restored), what shows
  // is replaced as on a new opening; a saved request no longer held stops
  // showing. A request is never left on screen for a wallet that is not
  // verified to be here; a link that has posted nothing, whose request is
  // posted only for the wallet verified at its try, stays while the wallet
  // cannot be told.
  //
  // `hide`: another tab has just changed the wallet. A destination on show
  // is taken off at once, before any call this tab has queued settles, and
  // shows again only once this check, made outside the wallet's queue, finds
  // it still held. A check under way when the change came is started again:
  // it may have read the wallet from before.
  const recheckShown = async (hide) => {
    if (live.current.tab !== "request") return;
    const checked = requestCheckNow.current;
    const opening = ++requestOpening.current;
    if (!checked) {
      setCheck(null);
      return showChecked(requestNow.current && !requestUsed.current ? requestNow.current : "", opening);
    }
    const request = requestNow.current;
    const link = requestLinkNow.current;
    if (hide && (request || shownRequestNow.current || postedLinks.has(link))) setCheck(null);
    let check = { owner: undefined, holds: () => false };
    try {
      check = await wallet.checkStored();
    } catch {}
    if (opening !== requestOpening.current) return;
    const { owner, holds } = check;
    const posted = postedLinks.get(link) ?? null;
    const keep =
      typeof owner === "string" && owner === checked.owner
        ? (!request || holds(request)) && (!posted || (posted.owner === owner && holds(posted.invoice)))
        : !request && !posted && (owner === undefined || (owner === null && checked.owner === null));
    if (keep) {
      setCheck(typeof owner === "string" ? { owner, holds } : { owner: checked.owner, holds: () => false });
      return;
    }
    if (posted && (owner === null || (typeof owner === "string" && (posted.owner !== owner || !holds(posted.invoice))))) {
      stopPaymentLink(link);
    }
    setCheck(null);
    await showChecked("", opening);
  };
  const verifyShown = () => recheckShown(false);
  const verifyShownRef = useRef(null);
  verifyShownRef.current = verifyShown;
  const invalidateShown = () => recheckShown(true);
  const invalidateShownRef = useRef(null);
  invalidateShownRef.current = invalidateShown;

  // A request held from before shows again, once more for the wallet
  // verified to be stored now (the amount and message cleared on the pad).
  const revealHeld = () => showChecked(requestNow.current && !requestUsed.current ? requestNow.current : "", ++requestOpening.current);

  const openRequest = (initialMode = null) => {
    setRequestInitialMode(initialMode);
    // The request shown last time stays until a payment comes in: each
    // address issued is one more for every sync to look up. Nothing shows
    // while the check is pending: not that request, and not a saved request
    // picked to show, which is the wallet's whose saved list this tab has
    // open.
    const held = request && !requestUsed.current ? request : "";
    const opening = ++requestOpening.current;
    setCheck(null);
    showTab("request");
    showChecked(held, opening);
  };

  // Ask `contact` to pay: a request for `amount` (any, with 0) and `memo`,
  // recorded as asked of them, and sent to the courier their request names
  // (`sendRequest`), signed by the key on this wallet's contact card. With
  // no contact, the ask is over: Activity shows its row.
  const askContact = async (contact, amount, memo) => {
    if (!contact) return showTab("activity");
    await askContactRequest(contact, amount || null, memo);
  };

  // The faucet's ask stays on record until an actual payment answers it;
  // admission and proof recovery alone do not establish receipt.
  const offers = useFaucetOffers(wallet.FAUCET, WELCOME_RETRY);
  const { asks: faucetAsks, address: faucetContactAddress, welcomed, busy: faucetBusy, coordinationAvailable: canCoordinateFaucet, onAsk: askFaucet, onDestination: faucetDestination, onReturn: returnToFaucet, notice: faucetNotice, dismissNotice: dismissFaucetNotice, claims: faucetClaims } = useFaucetAsks({
    offers, requests, welcome: savedWelcome, transfers, context: faucetContext,
    openContext: async () => (await requestContextWhenReady(metadataIdentity, renderedGeneration)).faucet,
  });
  const faucetTab = useFaucetTab({
    scope: faucetContext.token, onAsk: askFaucet, onDestination: faucetDestination, onReturn: returnToFaucet,
    offers, asks: faucetAsks, welcomed, busy: faucetBusy,
    coordinationAvailable: canCoordinateFaucet, claims: faucetClaims, notice: faucetNotice,
  });

  // The canonical address identifies the welcome and Send's Faucet contact.
  // Keep generated labels only for the current welcome, open asks and visible
  // Activity. Edited contacts remain under the user's control.
  useEffect(() => {
    if (screen !== "wallet" || !wallet.FAUCET || !faucetContactAddress || !faucetContext.current()) return;
    const kept = readJson(CONTACTS_KEY, {});
    const addresses = new Set([faucetContactAddress, ...requests.filter((entry) => entry.faucet).map((entry) => entry.address)].filter(Boolean));
    for (const address of addresses) if (!kept[address]) updateContact(address, { name: "Faucet", faucet: true });
    if (contactHistory?.owner === JSON.stringify([metadataIdentity, renderedGeneration]) && prunedContactHistory.current !== contactHistory) {
      // Prune once per successful read, never merely because an ask settled:
      // Activity may still be waiting for its delayed receipt refresh. Keep
      // asks present when this read began as well, in case they settled during it.
      for (const address of contactHistory.pendingFaucets) addresses.add(address);
      for (const transfer of contactHistory.transfers) if (transfer.direction === "INCOMING") addresses.add(transfer.counterparty);
      prunedContactHistory.current = contactHistory;
      retainFaucetContacts(addresses, faucetContext.current);
    }
  }, [screen, faucetContext, faucetContactAddress, requests, contacts, contactHistory, metadataIdentity, renderedGeneration, updateContact, retainFaucetContacts]);

  // Remembered so the payee, once named, can be paid again. A request saved
  // for the address stays: anyone can post a request that pays it, with a
  // courier and amount of their own.
  const remember = (request) =>
    wallet.parseRequest(request).then((parsed) => {
      if (!readJson(CONTACTS_KEY, {})[parsed.address]?.request) updateContact(parsed.address, { request });
    }, () => {});

  // A synchronous acknowledgement accepts only the handoff. App owns the
  // background operation; one report path supplies both the banner and pad.
  const send = (payment, onRejected) => {
    const holder = sendDraft.current;
    const saved = holder.current;
    const current = () => renderedGeneration === walletGeneration.current && holder === sendDraft.current;
    const scheduled = payment.batch ?? [payment];
    // A local removal blocks spending before its durable save acknowledges it.
    const removed = () => scheduled.filter((p) => p.queued && (
      removedQueued.current.has(p.queued) || [...localChanges.current.values()].some((pending) => pending.key === QUEUED_KEY && pending.operation === `remove:${p.queued}`)
    )).map((p) => p.queued);
    const report = (failure, outcome, details = {}, notify = true) => {
      if (!current()) return null;
      if (!failure) { setFailure(null); return null; }
      const refusal = { reason: failure.detail || failure.title, ...details };
      setFailure(failure);
      if (outcome === "not-made" && notify) onRejected(refusal);
      return refusal;
    };
    const rejectRemoved = (ids = removed(), notify = true) => report({
      key: Date.now(),
      title: "Scheduled payment changed",
      detail: "A queued payment was removed or already sent. Nothing was sent.",
      actionLabel: "Review payments",
      action: () => {
        if (!current()) return;
        // The refused rows stay out of the draft given back, including one
        // whose removal is not saved yet: it would only be refused again.
        holder.current ??= filterSendDraft(saved, (p) => !ids.includes(p.queued));
        setFailure(null);
        openSend();
      },
    }, "not-made", { removedQueued: ids }, notify);
    const beforePay = () => {
      if (!current()) throw Object.assign(new Error("This wallet was replaced"), { walletReplaced: true });
      const ids = removed();
      if (ids.length) throw Object.assign(new Error("Scheduled payment changed"), { removedQueued: ids });
    };
    const ids = removed();
    if (ids.length) return { accepted: false, ...rejectRemoved(ids, false) };
    setFailure(null);
    const context = { holder, current, removed, beforePay, rejectRemoved, report };
    const operation = payment.withdraw ? sendWithdrawal(payment.withdraw, report)
      : sendPayments(scheduled, !!payment.batch, context);
    // An unexpected error cannot establish that no payment was made.
    operation.catch((e) => report({ key: Date.now(), title: "Could not send payment", detail: uiError(e, "Could not send payment") }, "unknown"));
    return { accepted: true };
  };

  // Queueing transfers the attempt's draft entries into the optimistic
  // queue, including when its durable save needs retrying. An entry is the
  // attempt's own by its intent token alone, so a later independent draft
  // stays, even one for the same payee and amount; a new payee read onto an
  // entry gives it a new token. An amount changed on the pad since the
  // refusal is the one queued, so the entry never stays behind as a second
  // payment of the same intent.
  const queuePayments = (items, { holder, current }) => {
    const created = new Date().toISOString();
    const ids = items.map((p) => p.queued ? null : randomToken(8));
    let edits, owners;
    return function queue() {
      if (!current()) return;
      if (!edits) {
        const drafted = holder.current?.list ?? [];
        const payments = items.map((item) => {
          const entry = item.intent && drafted.find((p) => p.intent === item.intent);
          return entry ? { ...item, amount: entry.amount } : item;
        });
        if (payments.some((p) => !(p.amount > 0))) {
          setFailure({
            key: Date.now(), title: "Choose an amount before queueing", actionLabel: "Review payments",
            action: () => { if (current()) { setFailure(null); openSend(); } },
          });
          return;
        }
        let durable;
        try {
          durable = JSON.parse(metadata.getItem(QUEUED_KEY) ?? "[]");
          if (!Array.isArray(durable)) throw new Error("Saved queued payments could not be read");
        } catch (error) {
          setFailure({
            key: Date.now(), title: "Could not read queued payments", detail: uiError(error, "Browser storage unavailable"),
            actionLabel: "Retry queueing", action: queue,
          });
          return;
        }
        owners = holder.queueEdits ??= new Map();
        edits = payments.map((payment, i) => {
          const id = payment.queued ?? ids[i];
          const expected = durable.find((p) => p.id === id) ?? null;
          const previous = owners.get(id);
          const edit = {
            id, expected,
            // A newer edit of an unsaved local creation must be able to
            // save that same ID; its older retained creation no longer can.
            create: !payment.queued || (!expected && previous?.create === true),
            value: { ...(expected ?? previous?.value), id, address: payment.address, amount: payment.amount, created: expected?.created ?? previous?.value.created ?? created, edit: randomToken(8) },
          };
          return edit;
        });
        for (const edit of edits) owners.set(edit.id, edit);
      }
      holder.current = filterSendDraft(holder.current, (p) => !items.some((item) => item.intent && p.intent === item.intent));
      setFailure(null);
      // Both the optimistic overlay and a durable retry use this guard.
      // A newer local Queue owns its ID. Durable terms and the edit token
      // must still match, including when another edit restored old terms.
      const owns = (edit) => owners.get(edit.id) === edit;
      updateQueued(`add:${edits.map((edit) => edit.id).join(":")}`, (list) => {
        const updated = list.map((saved) => {
          const edit = edits.find((p) => p.id === saved.id);
          return edit && owns(edit) && edit.expected && edit.expected.address === saved.address && edit.expected.amount === saved.amount && (edit.expected.edit ?? null) === (saved.edit ?? null)
            ? { ...saved, address: edit.value.address, amount: edit.value.amount, edit: edit.value.edit }
            : saved;
        });
        return [...updated, ...edits.filter((edit) => owns(edit) && edit.create && !list.some((p) => p.id === edit.id)).map((edit) => edit.value)];
      }, () => {
        // Once saved, the durable row is the only record of these terms.
        // A row another tab then pays or removes is not created again by a
        // later Queue that still carries its ID.
        for (const edit of edits) if (owns(edit)) owners.delete(edit.id);
      });
    };
  };

  // The driver classifies each attempt while holding its wallet turn. Both
  // singleton and batch recovery use that evidence, never a separate global
  // history count that another tab could advance between wallet calls.
  const sendPayments = async (scheduled, batch, context) => {
    const { current, removed, beforePay, rejectRemoved, report } = context;
    let items = scheduled;
    let attempted = false;
    const total = items.reduce((sum, p) => sum + p.amount, 0);
    const title = batch ? `Sending ${formatBtc(total)} to ${items.length} payees` : `Sending ${formatBtc(total)}`;
    const complete = () => items.forEach((p) => {
      completeQueued(p.queued);
      remember(p.address);
    });
    try {
      items = await Promise.all(scheduled.map(async (p) => ({ ...p, address: await p.address })));
      await opened;
      if (!current()) return;
      beforePay();
      attempted = true;
      if (batch) await wallet.payMany(items.map((p) => ({ to: p.address, amount: p.amount })), { beforePay });
      else await wallet.pay(items[0].address, items[0].amount, { beforePay });
      if (!current()) return;
      complete();
      refresh().then(() => current() && wallet.deliverPending());
      return;
    } catch (e) {
      if (!current() || e?.walletReplaced) return;
      const outcome = attempted ? e?.paymentOutcome ?? "unknown" : "not-made";
      if (outcome === "made") {
        complete();
        report(e?.publisherCode === "PersistenceRequired" ? null : { key: Date.now(), landing: true, resending: true, title }, "made");
        refresh();
        return;
      }
      const ids = removed();
      if (outcome === "not-made" && ids.length) return rejectRemoved(ids);
      const landing = /not in the ledger yet/.test(e?.message);
      const detail = uiError(e, "Could not send payment");
      if (outcome !== "not-made") {
        report({ key: Date.now(), title: "Payment outcome unavailable", detail, actionLabel: "Refresh", action: () => current() && refresh() }, "unknown");
      } else {
        const queueable = batch || (landing && !items[0].queued);
        report({
          key: Date.now(),
          landing,
          title: landing ? "Last payment still landing" : `${title} failed`,
          detail: landing ? "" : detail,
          actionLabel: queueable ? "Queue" : "Retry",
          action: queueable ? queuePayments(items, context) : () => {
            if (!current()) return;
            setFailure(null);
            const payment = items[0];
            // A rejected link wait is still a promise here: retry the
            // original link rather than sending it to the string parser.
            // A link whose request arrived is retried from that request,
            // still as a link (`link`), without waiting on the courier
            // for an answer already in hand.
            const source = typeof payment.retryAddress === "string" ? payment.retryAddress : "";
            const arrived = typeof payment.address === "string";
            openSend(arrived ? payment.address : source, payment.amount, payment.queued, null, false, false, arrived && source !== payment.address ? source : null);
          },
        }, outcome);
      }
    }
    if (current()) refresh();
  };

  // Withdraw to a Bitcoin address or Lightning through the bridge, with the next kept
  // token the bridge will take (`withdrawWithTokens`). Once the coin is made
  // the token went with it (the wallet keeps it for the claim), so it stays
  // used whether or not the bridge has the claim yet; the claim not yet with
  // the bridge is made from Activity's background check.
  const sendWithdrawal = async ({ to, amount, gate, owner, metadata }, report) => {
    try {
      await opened;
      // A Lightning address is asked for an invoice of this amount now,
      // before any token is taken or coin made; the withdrawal pays that.
      const destination = lightningAddress(to)
        ? await invoiceForLightningAddress(to, amount, { bridge: wallet.withdrawals.bridge, metadata, parse: (invoice) => wallet.withdrawals.invoice(invoice) })
        : to;
      await withdrawWithTokens({
        withdraw: (token) => wallet.withdrawals.withdraw(owner, destination, amount, token),
        used: (token) => wallet.withdrawals.used(owner, token),
        tokens: withdrawalTokens,
        owner,
        gate,
        lock: tokenLock,
        hold: tokenHold,
      });
      refresh();
    } catch (e) {
      // A coin this attempt made is followed from Activity, whatever went
      // wrong after it. Whether it made one is this attempt's own to say:
      // a payment another tab made meanwhile must not hide a failure that
      // made nothing, with Send already closed on "Sent".
      if (e?.withdrawalMade) {
        refresh();
        return;
      }
      // Another wallet was installed before this one's turn came: nothing
      // was spent, and the wallet on screen now did not ask for this.
      if (e?.walletReplaced) return;
      const landing = /not in the ledger yet/.test(e?.message);
      report({
        key: Date.now(),
        landing,
        title: landing ? "Last payment still landing" : e?.noTokens ? "No withdrawals left" : e?.payeeChanged ? "Payment details changed" : `Withdrawing ${formatBtc(amount)} failed`,
        detail: landing ? "" : e?.noTokens ? "This post's withdrawals are used up. Nothing was sent." : uiError(e, "Could not withdraw"),
        actionLabel: "Retry",
        action: () => {
          setFailure(null);
          openSend(to, amount);
        },
      }, "not-made", e?.payeeChanged ? { payeeChanged: true } : {});
    }
  };

  // The gift link for `amount`: the gift account is paid at once, and the
  // background cycle delivers its proof like any payment's.
  const sendGift = async (amount) => {
    await opened;
    // Kept before it is paid: a reload before the link is copied would
    // otherwise strand the coins.
    // Keep the saved entry on any error: the payment may already be signed
    // or submitted, and a failed recovery read cannot establish otherwise.
    // Unfunded attempts can be removed explicitly from Activity.
    const secret = await wallet.giveGift(amount, (fresh) => {
      // Persist this gift before paying. A storage error aborts the payment.
      // The address its secret names here marks the network it is made on:
      // on another, the same link would name an address nothing was paid to.
      givenGiftStore.add({ secret: fresh, address: wallet.giftAddress(fresh), amount, created: new Date().toISOString() });
      syncGifts();
    });
    refresh().then(() => wallet.deliverPending());
    return giftUrl(secret);
  };

  // Taps on the prerendered screens before the app took over (index.html).
  useEffect(() => {
    const early = TABS.find((t) => t.label === globalThis.__earlyTab);
    if (early) selectTab(early.value);
  }, []);

  // Report cleanup failures while retries remain limited to obsolete flat
  // keys and explicitly retired namespaces, never the new wallet's data.
  const reportCleanup = (cleanup) => {
    if (cleanup.failures.length) setFailure({
      key: Date.now(),
      title: "Could not clear previous wallet data",
      detail: uiError(cleanup.failures[0], "Browser storage is unavailable"),
      actionLabel: "Retry clearing",
      action: () => { setFailure(null); forget(); },
    });
  };
  // Owned metadata is already isolated by wallet identity. Cleanup removes
  // legacy flat keys and the namespaces of wallets that were replaced.
  const forget = async () => {
    const owner = metadata.identity;
    const generation = walletGeneration.current;
    const current = () => generation === walletGeneration.current && metadata.isCurrent(owner);
    try {
      const cleanup = await wallet.cleanupMetadata();
      if (current()) reportCleanup(cleanup);
    } catch (error) {
      if (current()) reportCleanup({ failures: [error] });
    }
  };
  useEffect(() => {
    if (metadataIdentity) forget();
  }, [metadataIdentity]);

  const removeRequest = (entry) => {
    const owner = metadataIdentity;
    const generation = renderedGeneration;
    const current = () => generation === walletGeneration.current && metadata.isCurrent(owner);
    if (!current()) return;
    const failed = (error) => {
      if (!current()) return;
      setFailure({
        key: Date.now(),
        title: "Could not remove request",
        detail: uiError(error, "Browser storage is unavailable"),
        actionLabel: "Retry removing",
        action: () => { if (current()) { setFailure(null); removeRequest(entry); } },
      });
    };
    // Welcome retries share one request. Removing an older attempt must not
    // hide or delete a newer ask while the durable removal waits its turn.
    const remove = (list) => list.filter((saved) => entry.faucet ? !sameFaucetAsk(saved, entry) : saved.request !== entry.request);
    const operation = entry.faucet ? JSON.stringify(["faucet", entry.attempt ?? null, entry.request, entry.created]) : entry.request;
    const save = entry.faucet ? async () => {
      try { await faucetContext.update((list) => ({ rows: remove(list) })); return true; }
      catch (error) { failed(error); return false; }
    } : () => removeSavedRequest(requestHistory, entry.request, failed);
    return changeLocally(REQUESTS_KEY, operation, remove, save);
  };

  // A wallet Create takes starts afresh once it is known to be the unused
  // one made here: another tab may have taken this browser's wallet first
  // (or restored one), and then it opens here with all that tab keeps.
  const started = (taking) => {
    opened = taking;
    taking.then((fresh) => {
      if (!fresh) return;
      milestone("wallet_created");
      writeCache({ balance: wallet.DEMO_STARTING_BALANCE, transfers: [] });
      forget();
      askFaucet({ first: true });
    }, () => {});
  };
  useEffect(() => {
    if (earlyCreate) started(opened);
  }, []);

  // The challenge to solve when the wallet server asks for a captcha (Login).
  const create = async (solved) => {
    if (GATED) {
      const challenge = await askCreate(solved);
      if (challenge) return challenge;
    }
    // Made now when none could be made ahead (a browser without IndexedDB,
    // or where Create waits for the server).
    const making = prepared ? prepared.catch(() => wallet.createWallet()) : wallet.createWallet();
    started(making.then(() => wallet.takeWallet()));
    prepared = null;
    seen.current = null;
    setBalance(wallet.DEMO_STARTING_BALANCE);
    setTransfers([]);
    setRequest("");
    setScreen("wallet");
  };

  // A wallet restored in place of the one shown: what was shown was that
  // other wallet's, and what it kept here too.
  const restored = (replaced) => {
    setBalance(null);
    setTransfers([]);
    if (replaced) forget();
    setRequest("");
    setScreen("wallet");
  };

  const selectTab = (next) => {
    if (next === "request") openRequest();
    else if (next === "send") openSend();
    else showTab(next);
  };

  const banners = [
    faucetTab.error && (
      <CollapsibleBanner key="faucet-tab" title={faucetTab.title} description={faucetTab.error}
        onDismiss={faucetTab.dismiss} dismissLabel="Dismiss" />
    ),
    faucetNotice && (
      <CollapsibleBanner key="faucet" title={faucetNotice.title} description={faucetNotice.description}
        onDismiss={dismissFaucetNotice} dismissLabel="Dismiss" />
    ),
    giftNotice && (
      <CollapsibleBanner
        key="gift"
        title={giftNotice.title}
        description={giftNotice.description}
        icon={<Icon path={QR_ICON} className="size-[14px]" />}
        onDismiss={() => setGiftNotice(null)}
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
        dismissible={!failure.persistent}
        onDismiss={() => setFailure(null)}
        dismissLabel="Dismiss"
      >
        {failure.body}
      </CollapsibleBanner>
    ),
    ...Object.values(metadataFailures).filter((error) => !error.dismissed).map((error) => (
      <CollapsibleBanner
        key={`metadata-${error.key}`}
        title={error.title}
        description={error.detail}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        onDismiss={() => setMetadataFailures((all) => all[error.key] ? { ...all, [error.key]: { ...all[error.key], dismissed: true } } : all)}
        dismissLabel="Dismiss save error"
        action={<PressDepth className="h-8!" onClick={error.action}>Retry saving</PressDepth>}
      />
    )),
    publicationFailure && (
      <CollapsibleBanner
        key="publication"
        title="Publication paused"
        description={publicationFailure}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
        action={<PressDepth className="h-8!" onClick={async () => {
          try {
            await wallet.retryPublication();
          } catch (e) {
            setFailure({ key: Date.now(), title: "Could not retry publication", detail: uiError(e, "Publication failed") });
          }
          refresh();
        }}>Retry publication</PressDepth>}
      />
    ),
    requestHistoryError && (
      <CollapsibleBanner
        key="request-history"
        title="Request history not saved"
        description="Payments remain in your wallet. Free some browser storage, then retry saving their request status."
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
        action={<PressDepth className="h-8!" onClick={retryRequestHistory}>Retry saving</PressDepth>}
      />
    ),
    backupFailure && (
      <CollapsibleBanner
        key="backup"
        title="Not backed up"
        description={backupFailure}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
      />
    ),
  ].filter(Boolean);

  // The login and the wallet cross-fade, as do the top sections; a pane
  // slides in from its tab's side while the one it replaces fades out toward
  // the other (popLayout takes the leaving one out of the layout at once).
  return (
    <div className="relative">
      <AnimatePresence initial={false} mode="popLayout">
        {screen === "gift" ? (
          <motion.div key="gift" {...FADE}>
            <GiftLanding
              secret={giftLink.secret}
              onCreate={() => {
                createGiftWallet().then((fresh) => fresh && askFaucet({ first: true }), () => {});
                setScreen("wallet");
              }}
            />
          </motion.div>
        ) : screen === "login" ? (
          <motion.div key="login" {...FADE}>
            <Login
              error={loginError}
              restoring={earlyTap === "I already have a wallet"}
              createNow={earlyTap === "Create new wallet" && GATED}
              onCreate={create}
              onSolve={solve}
              onRestoreFile={async (file) => {
                try {
                  opened = wallet.restoreKeyfile(file);
                  await opened;
                  restored(true);
                } catch (e) {
                  throw new Error(uiError(e, "This file is not a wallet"));
                }
              }}
              onRestore={async (words) => {
                try {
                  opened = wallet.initialize(words);
                  // The words of the wallet stored here open it as it is.
                  restored((await opened).restored);
                } catch (e) {
                  throw new Error(uiError(e, "Could not unlock wallet"));
                }
              }}
            />
          </motion.div>
        ) : (
          <motion.div key="wallet" {...FADE}>
            <WalletFrame
              key={walletFrameKey}
              tab={tab}
              dir={shift}
              onSelect={selectTab}
              foot={
                tab === "activity" ? (
                  <WalletCorners backup={<BackupWords />} right={wallet.withdrawals.available ? <WithdrawButton onClick={() => openSend("", 0, null, null, true)} /> : null} />
                ) : tab === "request" && requestHasFoot ? (
                  <div ref={(el) => el && setRequestFoot(el)} className="contents" />
                ) : tab === "send" && sendHasFoot ? (
                  <div ref={(el) => el && setSendFoot(el)} className="contents" />
                ) : null
              }
              top={
                <AnimatePresence initial={false} custom={shift}>
                  <Slide
                    key={tab === "send" ? `send-${sendStart.key}` : tab === "request" ? "request" : "balance"}
                    ref={tab === "send" ? (el) => el && setSendTop(el) : tab === "request" ? (el) => el && setRequestTop(el) : undefined}
                    dir={shift}
                    // Request's card reaches down over the pane in QR mode.
                    className={`absolute inset-0 ${tab === "request" ? "z-10" : ""}`}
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
                        foot={<ExplorerLink />}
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
                            <motion.div key={transfers.length || shownQueued.length || gifts.length || requests.length || shownRequested.length ? "history" : "empty"} {...FADE}>
                              {transfers.length || shownQueued.length || gifts.length || requests.length || shownRequested.length ? (
                                <History
                                  transfers={shownTransfers}
                                  onUnlockWithdrawals={() => openSend("", 0, null, null, true, true)}
                                  queued={shownQueued}
                                  gifts={gifts}
                                  requests={requests}
                                  requested={shownRequested}
                                  price={price}
                                  contacts={contacts}
                                  nameContacts={contactsForNaming(contacts, faucetContactAddress, new Set([...shownTransfers.map((tx) => tx.counterparty), ...shownRequested.map((entry) => entry.address)]))}
                                  onName={updateContact}
                                  onPay={(request) => openSend(request)}
                                  onResend={(q) => openSend(q.address, q.amount, q.id)}
                                  onRemove={(q) => removeQueued(q.id)}
                                  onRemoveGift={(g) => { givenGiftStore.remove(g.id); syncGifts(); }}
                                  onShowRequest={(entry) => {
                                    showRequest(entry.request);
                                    openRequest("qr");
                                  }}
                                  // The one on show gives way to the any-amount request.
                                  onRemoveRequest={removeRequest}
                                  onDismissRequested={(entry) => dismissRequested(entry.request)}
                                  faucetBusy={faucetBusy}
                                  welcomeAvailable={offers.welcome}
                                  coordinationAvailable={canCoordinateFaucet}
                                  onRetryFaucet={() => faucetTab.open()}
                                />
                              ) : (
                                <NoTransactions />
                              )}
                            </motion.div>
                          </AnimatePresence>
                        }
                      />
                    )}
                    {tab === "request" && (
                      <RequestPanel
                        request={requestCheck ? request : ""}
                        link={requestCheck ? requestLink : ""}
                        checked={requestCheck}
                        shown={(requestCheck?.owner && requestCheck.owner === metadataIdentity && requests.find((entry) => entry.request === shownRequest && requestCheck.holds(entry.request))) || null}
                        contacts={contacts}
                        price={price}
                        initialMode={requestInitialMode}
                        header={requestTop}
                        foot={requestHasFoot ? requestFoot : null}
                        onFoot={setRequestHasFoot}
                        onCreate={createRequest}
                        onReveal={revealHeld}
                        onShow={showRequest}
                        onCourier={() => setRequest((shown) => shown && wallet.withCourier(shown))}
                        onContact={updateContact}
                        onAsk={askContact}
                        faucet={wallet.FAUCET ? { address: faucetContactAddress, offers, asks: faucetAsks, welcomed, busy: faucetBusy, onOpen: faucetTab.open, notice: faucetNotice, coordinationAvailable: canCoordinateFaucet, claims: faucetClaims } : null}
                      />
                    )}
                    {tab === "send" && (
                      <SendFlow
                        start={sendStart}
                        draft={sendDraft.current}
                        header={sendTop}
                        foot={sendFoot}
                        onFoot={setSendHasFoot}
                        contacts={contacts}
                        faucetAddress={faucetContactAddress}
                        onContact={updateContact}
                        balance={balance}
                        price={price}
                        onSend={send}
                        onGift={sendGift}
                        onGiftLink={takeGift}
                        onDone={() => showTab("activity")}
                        onUnlocked={claimAfterUnlock}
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

// Reduced motion keeps the fades and drops the movement.
createRoot(document.getElementById("root")).render(
  <MotionConfig reducedMotion="user">
    <App />
  </MotionConfig>,
);
