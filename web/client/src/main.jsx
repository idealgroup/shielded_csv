import { useKeypadKeyboard } from "./use-keypad-keyboard.js";
// The wallet app over the browser wallet in client-wallet.js, built from the
// interior.dev components in components/interior. One wallet screen:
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

import { createContext, useCallback, useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal, flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { AnimatePresence, MotionConfig, motion, useAnimate, useIsPresent, useReducedMotion } from "motion/react";
import * as wallet from "./client-wallet.js";
import { isView, keptView, ownerOf, sameView } from "./wallet-view.js";
import { intentFor, keptIntent, makeIntent } from "./payment-intent.js";
import { contactAddresses } from "./contact-book.js";
import { ensureAlice } from "./alice.js";
import { createRequestActions, createRequestHistory } from "./request-history.js";
import { FAUCET_WELCOME_KEY } from "./wallet-metadata.js";
import { createGivenGiftStore } from "./given-gifts.js";
import { milestone } from "./metrics.js";
import { QR_QUIET, drawQr, drawn, qrShield } from "./qr-draw.js";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { Modal } from "./components/interior/modal";
import { FloatingLabelInput } from "./components/interior/floating-label";
import { CollapsibleBanner } from "./components/interior/collapsible-banner";
import { TipBatch } from "./tip-batch.jsx";
import { Popover } from "./components/interior/popover";
import { PRESS, PressDepth, usePressDepth } from "./components/interior/press-depth";
import { SegmentedControl } from "./components/interior/segmented-control";
import { readTheme, saveTheme, watchSystemTheme } from "./theme.js";
import { SlideToConfirm } from "./components/interior/slide-to-confirm";
import { MnemonicInput } from "./mnemonic-input.jsx";
import { Login } from "./login.jsx";
import { GATED, WELCOME_RETRY, askCreate, solve } from "./captcha.js";
import { faucetLine, faucetPays, useFaucetOffers, useFaucetStalled } from "./faucet.jsx";
import { createFaucetHistory } from "./faucet-history.js";
import { faucetAskStalled } from "./faucet-asks.js";
import { useFaucetAsks } from "./use-faucet-asks.js";
import { useFaucetTab } from "./use-faucet-tab.js";
import { isoTime, timeAgo, timeAgoAt } from "./time-ago.js";
import { contactRequestRows, requestMeta, requestTitle } from "./contact-requests.js";
import { faucetAskIsUncertain } from "./faucet-attempts.js";
import { Collapse, FADE, Fade, IN, OUT, Pane, SPRING, Slide, Swap } from "./motion.jsx";
import { claimWithdrawals, createWithdrawalTokens, isPostAddress, ADDRESS_USED_WARNING, withdrawPrompt, postIntent, settleTokens, tokenLocks, withdrawWithTokens, withdrawalCheckDue, withdrawalFee, withdrawalLabel, withdrawalMemo, withdrawalRefusal } from "./withdraw.js";
import { LIGHTNING_CHECK_MS, isLightningInvoice, lightningAddress, lightningAddressRange, lightningLabel, lightningMemo, lightningRefusal, openLightning } from "./lightning.js";
import { routeReceived } from "./received-notice.js";
import { ActivityFoot, ActivityLayout, Balance, BackupWordsButton, BoxFrame, CLOSE_ICON, CONTACTS_ICON, EXPLORE_ICON, EmptyState, GetCoinsLink, NoTransactions, PERSON_ICON, SettingsGear, TABS, TEXT_ACTION, TextAction, WalletFrame, WithdrawButton, formatBtc, pickFile, useBox, useFit } from "./shell.jsx";

const MyCardOpen = createContext(false);
import { afterBackgroundClaim, CLAIM_ROW_STATES, CLAIMED_TIP, claimActivityNote, claimableTips, FRAGMENT_KEYS, TIP_CHECK_MS, TOP_UP_MS, claim as claimTips, claimLanded, claimSummary, closedClaimRow, escrowNotice, FAUCET_AFTER_LINK, faucetAfterLink, handleFromInput, isClaimLink, linkAndClaim, collecting, linkedTo, markTips, namesErrorMessage, notLinkedMessage, noXAccount, PAYOUT_CHECK_MS, PROFILE_UNCHECKED, receivedTipLabel, releases, rememberProfile, RESTORE_KEY, restoreAnswered, restoreDone, restoredHandles, restoreOpen, restoreRecovery, restoreQuestion, RESTORE_SAVE_FAILED, restoreSaved, restoreShown, RESTORE_UNSAVED, savedProfile, rowSettled, settled, signInMessage, signInReturn, tipExpiry, tipFromLink, tipLabel, tipHandles, tippedHandles, tipProfile, tipProfiles, tipRevocable, tipState, tipSuggestions, topUpLow, unlinked, WALLET_CHANGED, coinsToCheck, withClaim, withPayouts, withReceived, accountHandles, alreadyLinkedMessage, isAccountId, LINK_CAP_MESSAGE, linkedAccount, linkFull, linkPrivacy, markReceivedTips, MAX_LINKED_HANDLES, overCapMessage, payoutEntries, restoreOverCap, RESTORE_TOO_MANY, typedHandles } from "./tips.js";

const metadata = wallet.metadata;
// The network's names service, for tips to X handles, where network.json
// names one; null otherwise, and then nothing of tips shows.
const NAMES = wallet.names?.available ? wallet.names : null;
// The X handles this wallet is linked to at the names service, each with
// its account's numeric id (`[{ handle, id }]`, at most MAX_LINKED_HANDLES),
// kept with the wallet's other browser metadata: the service is asked by
// handle, each call signed by the account's own name key.
const NAME_KEY = "glass_x_handle";
// The entries this wallet was linked to before, whose claims' payouts the
// service may still list to it (`payoutEntries`): the sync collects them on.
const OWED_KEY = "glass_x_owed";
// The X profiles of the handles this wallet tipped, display only (tips.js,
// `tipProfiles`): their names and whether the tip service had a picture.
// Saved when a tip is sent, and read for Send's suggestions and Activity.
const PROFILES_KEY = "glass_x_profiles";
// Set in this tab while an X sign-in it started is under way, to the wallet
// it was started for (`view`: its view token, wallet-view.js, public values
// that name its identity and its keyfile's instance) and the origin of the
// names service it was started at (`names`): the sign-in's return
// (`#names=…`) is taken up at once only by the tab that asked for it, only
// for that wallet, no other copy of it installed since in any tab (every
// names call of the return is bound to that view, and refused otherwise),
// and only while the app's names service is that one still, so that its
// one-time code goes to no other.
const SIGN_IN_KEY = "glass_names_sign_in";

// The view token (wallet-view.js) of the wallet whose data the screen shows,
// from the history read that the screen last took in: what an action taken
// on what a component shows is bound to.
export const WalletViewContext = createContext(null);
const useWalletView = () => useContext(WalletViewContext);
// Whether state kept for view `a` is for the view `b` shown: the same view,
// or none either side (nothing read yet).
const sameShown = (a, b) => a === b || sameView(a, b);
// Whether views `a` and `b` name one wallet: the same identity and keyfile
// instance, whatever the generation of its metadata (unknown while its
// registry cannot be saved).
const sameWallet = (a, b) => !!a && !!b && a.identity === b.identity && a.instance === b.instance;

const CACHE_KEY = "glass_app_cache";
const SEEN_INCOMING_TRANSFERS_KEY = "seen_incoming_transfers";
// Requests made with an amount, newest first:
// `[{ request, address, amount, memo, created }]`. How each stands is the
// wallet's to say (`requestStatus`), not kept here; an entry an earlier
// version saved may still carry its own `paid` and `payments`, unread.
const REQUESTS_KEY = "glass_requests";
// The request Request shows, kept across tabs and reloads (its `request`).
const SHOWN_REQUEST_KEY = "glass_shown_request";
// Who this wallet paid, for Activity's rows once the request it paid is
// gone: `{ [address hex]: contact id, or "faucet" }`, the newest 200. The
// contacts themselves are the wallet's.
const PAYEES_KEY = "glass_payees";
const PAYEES_KEPT = 200;
// Settled requests between contacts kept out of Activity (their markers):
// local, the wallet keeps their outcome. Nothing here adds one; a list
// restored with the app data (`app-data.js`) still hides the rows it names.
const HIDDEN_REQUESTS_KEY = "glass_hidden_requests";
const ACCEPT_CARDS_KEY = "glass_accept_cards";
// Payments to send again later: `[{ id, address, amount, created }]`.
const QUEUED_KEY = "glass_queued";
// Each giver gift and its status have independent storage entries, so no
// tab writes another gift's secret from its cached Activity state.
const givenGiftStore = createGivenGiftStore(localStorage);
// How long the courier keeps a gift's proof, and so how long a claimed gift
// stays listed. One not claimed stays, whatever its age, until it is
// claimed: its secret is still in the backup, which counts it.
const GIFT_KEPT_MS = 7 * 24 * 3600 * 1000;
const giftOld = (g) => Date.now() - Date.parse(g.created) >= GIFT_KEPT_MS;
// A status the backup knows and this browser could not write yet (the
// wallet carries it, `carriedGifts`) is shown over the record's own.
const GIFT_RANK = ["not_ready", "ready", "claimed"];
function readGifts() {
  const carried = new Map((wallet.carriedGifts?.() ?? []).map((g) => [g.secret, g.status]));
  return givenGiftStore.list()
    .map((g) => (GIFT_RANK.indexOf(carried.get(g.secret)) > GIFT_RANK.indexOf(g.status) ? { ...g, status: carried.get(g.secret) } : g))
    .filter((g) => g.status !== "claimed" || !giftOld(g));
}
const GIFT_CHECK_MS = 20000;
const WALLET_EVENT_REFRESH_DELAY_MS = 300;
const WALLET_FALLBACK_POLL_MS = 60000;
// How long the notice of a payment received elsewhere than in Activity stays.
const NOTICE_MS = 5000;
const PRICE_POLL_MS = 60000;
const MAX_SATS_DIGITS = 10;
const MAX_USD_WHOLE_DIGITS = 7;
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

// A step refused because the wallet it was begun for is not the one
// installed now, with the words the names calls' own refusal has.
function walletChangedError(cause) {
  return Object.assign(new Error(WALLET_CHANGED, { cause }), { walletChanged: true });
}

// The tip handles `view` (a binding of the wallet's metadata, `bind()`)
// holds, as `{ links, owed }` (tips.js, `tipHandles`); throws once the wallet
// it was bound to is not the current one.
function readTipHandles(view) {
  return tipHandles(view.getItem(NAME_KEY), view.getItem(OWED_KEY));
}

// The tip handles of the wallet open, for display (Settings, Activity's
// labels): none when they cannot be read.
function savedTipHandles() {
  const text = (key, fallback) => JSON.stringify(readJson(key, fallback));
  return tipHandles(text(NAME_KEY, []), text(OWED_KEY, []));
}

// Save `profile` (a found lookup, tips.js) as a tipped handle's in the
// wallet `view` names (its view token, wallet-view.js), decided on the
// profiles as saved then (`rememberProfile`), in that wallet's turn: refused
// once that wallet is not the one open (another identity, or another copy of
// it), so a profile looked up for one wallet is never written into another.
// Resolves the profiles saved.
function saveTipProfile(view, profile) {
  return metadata.bind(view.identity).transact((tx) => {
    const before = tipProfiles(tx.getItem(PROFILES_KEY));
    const after = rememberProfile(before, profile);
    if (after !== before) tx.setItem(PROFILES_KEY, JSON.stringify(after));
    return after;
  }, view);
}

// The one way the tip handles are changed: `change` (tips.js: `linkedTo`,
// `unlinked`, `collecting`, `settled`) maps the pair as saved now, read
// inside the wallet's metadata transaction, to the pair to save, so a value
// read earlier, by this tab or another, is never written back. The
// transaction is refused once `view`'s wallet is not the current one, so a
// change always lands in the wallet it was decided for. The owed list is
// written before the links: an entry is added to the owed list before the
// links leave it, and a failed write leaves every entry in one of the two.
// Resolves the pair saved; rejects, changing nothing more, when the write
// fails.
function updateTipHandles(view, change) {
  return view.transact((tx) => applyTipHandles(tx, change));
}

// `updateTipHandles`' change, inside a transaction `tx` already holds.
function applyTipHandles(tx, change) {
  const before = readTipHandles(tx);
  const after = change(before);
  if (after.owed !== before.owed) tx.setItem(OWED_KEY, JSON.stringify(after.owed));
  if (after.links !== before.links) tx.setItem(NAME_KEY, JSON.stringify(after.links));
  return after;
}

// The restored wallet's question about its X handle (tips.js,
// `RESTORE_KEY`) that stands for the wallet `token` names (its view token,
// wallet-view.js), read through `view` (a binding of the wallet's
// metadata): of the question saved and the one this page holds unsaved for
// that wallet (client-wallet.js, `heldAsk`: the restore could not save
// it), the one `restoreShown` picks by keyfile instance, so an answer an
// earlier restore saved never settles a later restore's question, and
// stands for nothing once the wallet was installed again (`NAMES.install`,
// the instance of the copy open), whether or not this page holds the later
// restore's question. The one place it is decided:
// the question shown
// (`shownRestore`), the sync's recovery (`finishRestore`) and every change
// (`updateRestore`) read it here. Throws when the saved question cannot be
// read, or once `view`'s wallet is not the current one: never read as none.
function restoreFor(view, token) {
  const held = NAMES?.heldAsk?.(token) ?? null;
  const saved = restoreQuestion(view.getItem(RESTORE_KEY));
  return { saved, held, shown: restoreShown(saved, held, NAMES?.install?.(token) ?? null) };
}

// The one way a restored wallet's question about its X handle is changed
// once the restore asked it: `change`
// (`restoreAnswered`, `restoreDone`, or none to write the question as it
// is) maps the question as saved now, read inside the wallet's metadata
// transaction, to the one to save (null: none), refused once `view`'s
// wallet is not the current one, so an answer lands only in the wallet it
// was given for. The question changed is the one that stands
// (`restoreFor`): a question this page holds unsaved is changed unless
// what is saved is the same restore's. Once a write goes through it is
// held no more. `handles`, when given, changes the tip
// handles in the same transaction (`applyTipHandles`), and only when the
// question changes, written first: should that write fail, the question
// stays, and the next sync does it all again. Resolves whether the
// question changed.
const sameQuestion = (a, b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
function updateRestore(view, token, change = (question) => question, handles = null) {
  return view.transact((tx) => {
    const { saved, held, shown: before } = restoreFor(tx, token);
    const after = change(before);
    const changed = !sameQuestion(after, before);
    if (changed && handles) applyTipHandles(tx, handles);
    if (!sameQuestion(after, saved)) {
      if (after === null) tx.removeItem(RESTORE_KEY);
      else tx.setItem(RESTORE_KEY, restoreSaved(after));
    }
    return { changed, held };
  }).then(({ changed, held }) => {
    if (held) NAMES.forgetAsk?.(token);
    return changed;
  });
}

// The restore's question for the wallet the screen shows (`token`, its
// view), as `RestoreHandle` shows it (`restoreFor`), and whether it is one
// this page holds unsaved. Display only: where the saved question cannot
// be read, the one held is shown; with no view read yet, none.
function openRestore(token) {
  if (!token) return { saved: null, held: null, shown: null };
  try {
    return restoreFor(metadata.bind(token.identity), token);
  } catch {
    const held = NAMES?.heldAsk?.(token) ?? null;
    return { saved: null, held, shown: held };
  }
}
function shownRestore(token) {
  return openRestore(token).shown;
}
function restoreUnsaved(token) {
  const { held, shown } = openRestore(token);
  return !!held && shown === held;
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

// Dollars as typed on the pad ("12.5"), its decimal point and digits after
// it shown as typed: "$12.5".
function formatDollarInput(value) {
  if (!value) return "$0.00";
  const [whole, fraction] = value.split(".");
  return "$" + Number(whole).toLocaleString("en-US") + (fraction === undefined ? "" : "." + fraction);
}

// What the pad shows in dollars for an amount in ₿: to the cent, and
// nothing under a cent.
function dollarEntryFromSats(sats, price) {
  if (!sats || !price) return "";
  const cents = Math.round((sats / 1e8) * price * 100);
  return !cents ? "" : cents % 100 ? (cents / 100).toFixed(2) : String(cents / 100);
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

// The payees remembered (`PAYEES_KEY`), and `remember` to add some (a payee
// given `null` is forgotten): "faucet", or `LABEL_PREFIX` and a name the user
// gave a payee that is no contact, kept by an address or by the mailbox it
// was paid at (`mailbox:<hex>`). Whom a payment to a contact went to is the
// wallet's (`payee` on a transfer), not this browser's: a contact id an
// earlier version kept under `mailbox:` names nobody.
const LABEL_PREFIX = "name:";
function usePayees() {
  const [payees, setPayees] = useState(() => readJson(PAYEES_KEY, {}));
  const remember = useCallback((entries) => {
    if (!metadata.identity || !Object.keys(entries).length) return;
    metadata.bind().transact((view) => {
      const saved = JSON.parse(view.getItem(PAYEES_KEY) ?? "{}");
      const next = Object.fromEntries(Object.entries({ ...saved, ...entries }).filter(([, who]) => who !== null).slice(-PAYEES_KEPT));
      if (JSON.stringify(next) !== JSON.stringify(saved)) view.setItem(PAYEES_KEY, JSON.stringify(next));
      setPayees(next);
    }).catch(() => {});
  }, []);
  useStoredBy(PAYEES_KEY, setPayees, {});
  return [payees, remember];
}

// The markers of the request rows hidden from Activity
// (`HIDDEN_REQUESTS_KEY`: a sent request's hash, a received one's id).
function useHiddenRequests() {
  const [hidden, setHidden] = useState(() => readJson(HIDDEN_REQUESTS_KEY, []));
  useStoredBy(HIDDEN_REQUESTS_KEY, setHidden, []);
  return hidden;
}

// Whether Activity offers the card a payer attached to a received payment
// (`ACCEPT_CARDS_KEY`, on until turned off), and `toggle`.
function useAcceptCards() {
  const [on, setOn] = useState(() => readJson(ACCEPT_CARDS_KEY, true));
  useStoredBy(ACCEPT_CARDS_KEY, setOn, true);
  const toggle = () => {
    setOn(!on);
    writeJson(ACCEPT_CARDS_KEY, !on);
  };
  return { on, toggle };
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
// `view`, when given, is the wallet the change is for: the write is refused
// if another is open by the time it runs (`transact`).
async function updateWalletList(set, key, change, failed, view = null) {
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
    // User intents run in order: a queued removal may depend on an addition
    // that has not reached storage yet.
    await storage.transact((held) => {
      const list = read(held);
      const next = change(list);
      if (JSON.stringify(next) !== JSON.stringify(list)) held.setItem(key, JSON.stringify(next));
      publish(next);
    }, view);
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
  // A payment link, from this site or another serving the app.
  if (/^https?:\/\//i.test(raw)) {
    try {
      const url = new URL(raw);
      const pay = linkParam(url, "pay");
      if (pay) return normalizeScannedPayment(pay);
      // A contact card's link (`cardUrl`): the card itself.
      const card = linkParam(url, "contact");
      if (card) return card.trim();
    } catch {}
  }
  if (/^(web\+)?scsv:/i.test(raw)) return raw.replace(/^(web\+)?scsv:/i, "").trim();
  if (raw.toLowerCase().startsWith("lightning:")) return raw.replace(/^lightning:/i, "").trim();
  if (!raw.toLowerCase().startsWith("bitcoin:")) return raw;
  const [address, query = ""] = raw.replace(/^bitcoin:/i, "").split("?");
  for (const [key, paramValue] of new URLSearchParams(query).entries()) {
    // Its Lightning invoice, where Lightning can be paid; its address otherwise.
    if (key.toLowerCase() === "lightning" && paramValue && wallet.lightning?.available) return paramValue.trim();
  }
  return address.trim();
}

// Lists accept ordinary request links, request strings and Glass addresses.
function ordinaryListRequest(value) {
  if (/^https?:\/\//i.test(value)) {
    try {
      const url = new URL(value);
      if (giftFromLink(value)) return "";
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
// URI (its label may hold one). Whether a piece after one of those commas
// is a recipient in its own right is for the wallet's parsers to say, when
// the entry is submitted.
function standaloneEntry(text) {
  const raw = text.trim();
  if (!raw || /[\r\n]/.test(raw)) return false;
  return /^bitcoin:/i.test(raw);
}

// A pasted text as its entries: those finished by a line break or a comma
// (`done`), and the last (`draft`).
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
  // A tip link, /#tip=@handle: Send opens with the handle filled in.
  const tip = NAMES && tipFromLink(location.href, location.href);
  if (tip) return `@${tip}`;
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

// The link My contact hands out for this wallet's `card`, as Request's for a
// request: it opens this app with the card in Add contact, in any browser
// and from a phone's camera.
function cardUrl(card) {
  return `${location.origin}${location.pathname}#contact=${card}`;
}

// Take a link's payload out of the address bar, and so out of the history,
// once it has been read: a gift's secret or a request (`keys`: which).
function clearProtocolPayload(keys = ["pay", "gift", "contact"]) {
  const url = new URL(location.href);
  const fragment = new URLSearchParams(url.hash.slice(1));
  const inFragment = keys.some((key) => fragment.has(key));
  if (!inFragment && !keys.some((key) => url.searchParams.has(key))) return;
  // Only the payloads named go: another one beside them (a gift kept only
  // here) stays for a reload to read.
  if (inFragment) {
    for (const key of keys) fragment.delete(key);
    url.hash = fragment.toString();
  }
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
// The kept tokens of `gate`, brought in line with what the wallet `view`
// names knows.
const settleWithdrawalTokens = (view, gate) => settleTokens({ tokens: withdrawalTokens, owner: ownerOf(view), gate, used: (token) => wallet.withdrawals.used(view, token), lock: tokenLock, held: tokenHeld });

function historyDescription(tx) {
  if (tx.tip?.status) return tipState(tx.tip);
  if (tx.receivedTip) return [tx.receivedTip.claimed ? CLAIMED_TIP : "", tx.memo && !isCrypticPaymentString(tx.memo) ? tx.memo : ""].filter(Boolean).join(" · ");
  // The bridge will not take this claim's token and none is kept to try:
  // the row says what finishes it, and offers it.
  if (tx.withdrawal?.needsToken) return "A post on X is needed to finish this";
  // Until the withdrawal's own payment is published there is nothing for
  // the bridge to act on: the row says that, not that a payout is asked for.
  if (tx.withdrawal?.state === "unclaimed" && tx.status === "PENDING") return "Publishing the withdrawal";
  if (tx.withdrawal) {
    const to = tx.withdrawal.address;
    return [to && `to ${shortAddress(to)}`, withdrawalMemo(tx.withdrawal)].filter(Boolean).join(" · ");
  }
  // A payment to the Lightning payout service says where its Lightning
  // payment stands, once the payment itself is out.
  if (tx.lightning && tx.status !== "PENDING") return lightningMemo(tx.lightning);
  if (tx.paidRequest) return tx.paidRequest.memo;
  if (tx.memo && !isCrypticPaymentString(tx.memo)) return tx.ownRequest?.memo ? `${tx.ownRequest.memo} · ${tx.memo}` : tx.memo;
  return tx.ownRequest?.memo ?? "";
}

// `nameOf(tx)`: the name of whom a transfer paid or came to, if known.
function historyLabel(tx, nameOf) {
  if (tx.status === "QUEUED") return "Queued";
  if (tx.tip) return tipLabel(tx.tip);
  if (tx.receivedTip) return receivedTipLabel(tx.receivedTip);
  if (tx.status === "GIFT") return tx.gift.status === "claimed" ? "Gift received" : tx.giftHere === false ? "Gift from before a restart" : tx.gift.status === "not_ready" ? "Gift on its way" : "Gift link";
  if (tx.withdrawal) return withdrawalLabel(tx.withdrawal);
  if (tx.lightning) return lightningLabel(tx.lightning);
  const recipient = nameOf?.(tx);
  // A payment the wallet recorded went to nobody (one request several
  // contacts sent, say) names none of them.
  if (tx.status === "PENDING" && tx.direction === "OUTGOING") {
    const address = tx.counterparty || tx.recipientMailbox;
    const destination = recipient || (address?.length > 21 ? shortAddress(address) : address);
    return destination ? `Pending to ${destination}` : "Pending";
  }
  if (tx.paidRequest) return tx.paidRequest.kind === "sent" ? `${tx.paidRequest.name} paid your request` : tx.paidRequest.name ? `Paid ${tx.paidRequest.name}'s request` : "Paid a request";
  if (tx.status === "PRECONFIRMED") return recipient ? `Preconfirmed from ${recipient}` : "Preconfirmed";
  if (tx.status === "PENDING") return "Pending";
  if (tx.ownRequest) return "Request paid";
  if (recipient) return tx.direction === "INCOMING" ? `Received from ${recipient}` : `Paid ${recipient}`;
  return tx.direction === "INCOMING" ? "Received" : "Sent";
}

function receiveTransferId(tx) {
  return tx.id || [tx.type, tx.created, tx.amount, tx.txid].filter(Boolean).join(":");
}

function isReceiveCelebrationCandidate(tx) {
  return tx.direction === "INCOMING" && tx.status !== "PENDING" && Number(tx.amount) > 0;
}

// The incoming transfers not seen before; the first call only learns what is
// there.
function trackReceivedTransfers(transfers, seen) {
  const candidates = transfers.filter(isReceiveCelebrationCandidate);
  if (seen.current === null) {
    seen.current = new Set([...readJson(SEEN_INCOMING_TRANSFERS_KEY, []), ...candidates.map(receiveTransferId)]);
    writeJson(SEEN_INCOMING_TRANSFERS_KEY, [...seen.current].slice(-80));
    return [];
  }
  const fresh = candidates.filter((tx) => !seen.current.has(receiveTransferId(tx)));
  if (!fresh.length) return fresh;
  for (const tx of candidates) seen.current.add(receiveTransferId(tx));
  writeJson(SEEN_INCOMING_TRANSFERS_KEY, [...seen.current].slice(-80));
  return fresh;
}

// Something that happened while Request or Send was open (a payment came in,
// a contact asked), or that Get coins opened the faucet's page: shown only
// on Activity's history, never over Send's or Request's pads, slides and
// buttons, as the first row of the list card on show, which opens to make
// room and closes as it goes, and goes by itself.
const NoticeContext = createContext(null);

// A list card's slot for the notice.
function CardNotice() {
  return <CardMessage message={useContext(NoticeContext)} />;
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

// Boot, before the first render: a stored wallet starts opening now.

registerProtocolHandler();
// A gift link's secret outlives a reload in this tab (and only this tab):
// the link is taken out of the address bar as it is read, so a reload would
// otherwise lose the gift. Kept until the claim has saved it for the wallet
// (`claimGift`'s "saved") or the gift is claimed, or the landing dismissed.
const GIFT_LANDING_KEY = "glass_gift_landing";
// Whether it was stored (or cleared): a full or blocked `sessionStorage`
// refuses it.
const keepLandingGift = (secret) => {
  try {
    if (secret) sessionStorage.setItem(GIFT_LANDING_KEY, secret);
    else sessionStorage.removeItem(GIFT_LANDING_KEY);
    return true;
  } catch {
    return false;
  }
};
const keptLandingGift = () => {
  try {
    const secret = sessionStorage.getItem(GIFT_LANDING_KEY);
    return wallet.isGiftSecret(secret) ? secret.toLowerCase() : null;
  } catch {
    return null;
  }
};
const linkedGiftSecret = giftFromLink(location.href) ?? keptLandingGift();
const giftLink = linkedGiftSecret ? { secret: linkedGiftSecret } : null;
// A wallet takes a gift on its own account (pending gifts) once its claim
// has saved it; until then this tab's copy is the only one, and where it
// cannot be kept the link stays in the address bar instead, for a reload to
// read, until the claim has saved it.
const giftKept = !giftLink || keepLandingGift(giftLink.secret);
// The claim link (`/#claim`) or the X sign-in coming back (`#names=…`),
// where tips are on: the claim opens once a wallet is open, made here first
// when there is none. Read before the address bar is cleared, and only a
// sign-in this tab started is taken up without asking.
let pendingClaim = null;
if (NAMES) {
  const returned = signInReturn(location.hash);
  // `started`: the wallet the sign-in was begun for, its view token
  // (`signInWithX`), or null when this tab did not begin it.
  let started = null;
  try {
    const mark = JSON.parse(sessionStorage.getItem(SIGN_IN_KEY));
    const view = keptView(mark?.view);
    if (view) started = { view, names: typeof mark.names === "string" ? mark.names : null };
  } catch {}
  try { sessionStorage.removeItem(SIGN_IN_KEY); } catch {}
  if (returned) pendingClaim = { returned, started };
  else if (isClaimLink(location.hash)) pendingClaim = { start: true };
}
// The address the page was opened at, link and all: a load again that the
// boot asks for itself puts it back first (`loadAgain`), so a link taken
// out of the address bar below is read again, not lost.
const openedHref = location.href;
const loadAgain = () => {
  try { history.replaceState(null, "", openedHref); } catch {}
  location.reload();
};
let pendingProtocolPayment = protocolPayload();
// A contact card's link (`#contact=…`): Add contact with it, once a wallet is open.
let pendingProtocolContact = linkParam(new URL(location.href), "contact")?.trim() || null;
// Kept here until a wallet is open to take them.
clearProtocolPayload(giftKept ? ["pay", "gift", "contact"] : ["pay", "contact"]);
// The tip, claim and sign-in fragments, where tips are on.
if (NAMES) clearProtocolPayload(FRAGMENT_KEYS);
// A link to this page that differs only in its fragment (`#pay=…`,
// `#gift=…`) does not load it again by itself: it is read as it loads.
addEventListener("hashchange", () => {
  if (protocolPayload() || giftFromLink(location.href) || linkParam(new URL(location.href), "contact")) location.reload();
  else if (NAMES && (isClaimLink(location.hash) || signInReturn(location.hash))) location.reload();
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
// A stored wallet still marked unused (made in the background on a login
// screen the user then left) is not taken by opening the page: it is the same
// as no wallet, and Create takes it (`wallet.hasTakenWallet`).
const freshGift = giftLink && !wallet.hasTakenWallet();
// The claim link with no wallet here: one is made at once, without the
// login, unless the wallet server may have to let it be made first
// (`GATED`): then the login's Create, with its captcha, makes it, and the
// claim follows. A stored wallet still marked unused is no wallet here.
const claimCreate = !!pendingClaim && !giftLink && !earlyCreate && !GATED && !wallet.hasTakenWallet();
const initialScreen = freshGift ? "gift" : giftLink || earlyCreate || claimCreate || wallet.hasTakenWallet() ? "wallet" : "login";
// A new wallet's balance is known before it exists.
const cache = freshGift || earlyCreate || claimCreate ? { balance: GATED && freshGift ? 0 : wallet.DEMO_STARTING_BALANCE, transfers: [] } : readJson(CACHE_KEY, {});

// The opened wallet; every call into it waits on this.
let opened = null;
let gifted = null;
// Where the boot learns the screen it started on is not the one to show and
// cannot load again for it (the copy of the mark could not be written, so the
// page that followed would find the same and load again without end): the
// App shows `bootScreen` once it is set (`showBootScreen`, set by the App).
let bootScreen = null;
let showBootScreen = null;
const switchBootScreen = (next) => {
  bootScreen = next;
  showBootScreen?.(next);
};
// The login shown in place leaves `opened` pending, and what waits on it
// from before (a gift link's claim, among others) waits for the wallet the
// login then opens: `replaceOpened` settles it with that wallet's opening
// once it has opened.
let loginInPlace = null;
const replaceOpened = (next) => {
  opened = next;
  next.then((value) => {
    loginInPlace?.(value);
    loginInPlace = null;
  }, () => {});
  return next;
};
if (freshGift) opened = new Promise((resolve, reject) => (gifted = { resolve, reject }));
else if (earlyCreate || claimCreate) opened = wallet.createWallet().then(() => wallet.takeWallet());
else if (wallet.hasTakenWallet())
  // A wallet an earlier build made has no copy of the mark yet: the mark is
  // read before the wallet is taken, and where it stands the page loads
  // again, which shows the login; where its copy could not be written, the
  // login shows in this page instead, and the wallet stays unused (never
  // unlocked, its mark kept). An ordinary taken wallet has its copy and
  // opens at once.
  opened = wallet.settleUnusedHint().then((unused) => {
    if (!unused) return wallet.unlockStored();
    if (!wallet.hasTakenWallet()) loadAgain();
    else {
      prepared = GATED ? null : wallet.createWallet({ ahead: true });
      prepared?.catch(() => {});
      switchBootScreen("login");
      return new Promise((resolve) => (loginInPlace = resolve));
    }
    return new Promise(() => {});
  });
// The page went by a mark's copy in localStorage; where the mark is gone, it
// loads again to open the wallet, or, where the copy saying so could not be
// written, opens it in this page.
else if (wallet.hasStoredWallet()) wallet.stillUnused().then((unused) => {
  if (unused) return;
  if (wallet.hasTakenWallet()) return loadAgain();
  opened = wallet.unlockStored();
  opened.catch(() => {});
  switchBootScreen("wallet");
});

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

// The X mark, beside what is about X handles.
const X_LOGO = "M18.244 2.25h3.308l-7.227 8.26 8.502 11.24H16.17l-5.214-6.817L4.99 21.75H1.68l7.73-8.835L1.254 2.25H8.08l4.713 6.231zm-1.161 17.52h1.833L7.084 4.126H5.117z";
function XLogo({ className = "size-[14px]" }) {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" className={className}>
      <path d={X_LOGO} />
    </svg>
  );
}

// A tip recipient's round picture, as the tip service relays it (`src`), or
// a neutral one where there is none or it does not load; `badge` puts the X
// mark at its corner.
function TipAvatar({ src, size = 36, badge = false }) {
  const [failed, setFailed] = useState(null);
  const shown = src && failed !== src;
  return (
    <span className="relative inline-block shrink-0" style={{ width: size, height: size }}>
      {shown ? (
        <img src={src} alt="" width={size} height={size} loading="lazy" decoding="async" referrerPolicy="no-referrer" onError={() => setFailed(src)} className="size-full rounded-full border border-black bg-white object-cover dark:border-white dark:bg-black" />
      ) : (
        <span data-avatar="neutral" className="grid size-full place-items-center rounded-full border border-black bg-white dark:border-white dark:bg-black">
          <Icon path={PERSON_ICON} className="size-[60%]" />
        </span>
      )}
      {badge && (
        <span className="absolute -bottom-0.5 -right-0.5 grid size-[15px] place-items-center rounded-full border border-white bg-black text-white dark:border-black dark:bg-white dark:text-black">
          <XLogo className="size-[8px]" />
        </span>
      )}
    </span>
  );
}

// Material Symbols' "qr_code_2": a code shown (Show QR), apart from My
// contact's QR_ICON.
const SHOW_QR_ICON = "M520-120v-80h80v80h-80Zm-80-80v-200h80v200h-80Zm320-120v-160h80v160h-80Zm-80-160v-80h80v80h-80Zm-480 80v-80h80v80h-80Zm-80-80v-80h80v80h-80Zm360-280v-80h80v80h-80ZM180-660h120v-120H180v120Zm-60 60v-240h240v240H120Zm60 420h120v-120H180v120Zm-60 60v-240h240v240H120Zm540-540h120v-120H660v120Zm-60 60v-240h240v240H600Zm80 480v-120h-80v-80h160v120h80v80H680ZM520-400v-80h160v80H520Zm-160 0v-80h-80v-80h240v80h-80v80h-80Zm40-200v-160h80v80h80v80H400Zm-190-90v-60h60v60h-60Zm0 480v-60h60v60h-60Zm480-480v-60h60v60h-60Z";
// Material Symbols' "person_add": Onboard, a cash link for someone new.
const ONBOARD_ICON = "M720-400v-120H600v-80h120v-120h80v120h120v80H800v120h-80Zm-360-80q-66 0-113-47t-47-113q0-66 47-113t113-47q66 0 113 47t47 113q0 66-47 113t-113 47ZM40-160v-112q0-34 17.5-62.5T104-378q62-31 126-46.5T360-440q66 0 130 15.5T616-378q29 15 46.5 43.5T680-272v112H40Zm80-80h480v-32q0-11-5.5-20T580-306q-54-27-109-40.5T360-360q-56 0-111 13.5T140-306q-9 5-14.5 14t-5.5 20v32Zm240-320q33 0 56.5-23.5T440-640q0-33-23.5-56.5T360-720q-33 0-56.5 23.5T280-640q0 33 23.5 56.5T360-560Zm0-80Zm0 400Z";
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
const DOWNLOAD_ICON = "M480-320 280-520l56-58 104 104v-326h80v326l104-104 56 58-200 200ZM240-160q-33 0-56.5-23.5T160-240v-120h80v120h480v-120h80v120q0 33-23.5 56.5T720-160H240Z";
const ADD_ICON = "M440-440H200v-80h240v-240h80v240h240v80H520v240h-80v-240Z";
const MESSAGE_ICON = "M80-80v-720q0-33 23.5-56.5T160-880h640q33 0 56.5 23.5T880-800v480q0 33-23.5 56.5T800-240H240L80-80Zm126-240h594v-480H160v525l46-45Zm-46 0v-480 480Z";
const COURIER_ICON = "M240-160q-50 0-85-35t-35-85H40v-440q0-33 23.5-56.5T120-800h560v160h120l120 160v200h-80q0 50-35 85t-85 35q-50 0-85-35t-35-85H360q0 50-35 85t-85 35Zm0-80q17 0 28.5-11.5T280-280q0-17-11.5-28.5T240-320q-17 0-28.5 11.5T200-280q0 17 11.5 28.5T240-240ZM120-360h32q17-18 39-29t49-11q27 0 49 11t39 29h272v-360H120v360Zm600 120q17 0 28.5-11.5T760-280q0-17-11.5-28.5T720-320q-17 0-28.5 11.5T680-280q0 17 11.5 28.5T720-240Zm-40-200h170l-90-120h-80v120ZM360-540Z";
// Material Symbols' "keyboard_double_arrow_down": Close extended view,
// turned up on what opens one (Send's payments box, Recently Sent).
const EXPAND_ICON = "M480-200 240-440l56-56 184 183 184-183 56 56-240 240Zm0-240L240-680l56-56 184 183 184-183 56 56-240 240Z";
const CHEVRON_LEFT_ICON = "M560-240 320-480l240-240 56 56-184 184 184 184-56 56Z";

function CardClose({ label, onClick, disabled }) {
  return (
    <PressDepth depth={0} aria-label={label} onClick={onClick} disabled={disabled}
      className="h-7! w-11! justify-end! border-0! pl-0! pr-1!">
      <Icon path={CLOSE_ICON} className="size-5" />
    </PressDepth>
  );
}

function BackAction({ onClick, label }) {
  return <TextAction icon={CHEVRON_LEFT_ICON} label={label} onClick={onClick}>Back</TextAction>;
}

const CHEVRON_RIGHT_ICON = "M504-480 320-664l56-56 240 240-240 240-56-56 184-184Z";
const OPEN_TAB_ICON = "M200-120q-33 0-56.5-23.5T120-200v-560q0-33 23.5-56.5T200-840h280v80H200v560h560v-280h80v280q0 33-23.5 56.5T760-120H200Zm188-212-56-56 372-372H560v-80h280v280h-80v-144L388-332Z";
const EDIT_ICON = "M200-200h57l391-391-57-57-391 391v57Zm-80 80v-170l528-527q12-11 26.5-17t30.5-6q16 0 31 6t26 18l55 56q12 11 17.5 26t5.5 30q0 16-5.5 30.5T817-647L290-120H120Zm640-584-56-56 56 56Zm-141 85-28-29 57 57-29-28Z";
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
// step. With none there is nothing to ask.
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
function CopyPress({ value, label = "Copy", disabled, copier, wrapperClassName, className = "" }) {
  const own = useCopyToClipboard();
  const { copy, status } = copier ?? own;
  return (
    <PressDepth onClick={() => copy(value)} disabled={disabled} aria-label={label} wrapperClassName={wrapperClassName} className={`min-w-[96px] ${className}`}>
      <Swap id={status} className="gap-2">
        <Icon path={status === "copied" ? CHECK_ICON : COPY_ICON} className="size-[20px]" />
        {status === "copied" ? "Copied" : status === "error" ? "Failed" : label}
      </Swap>
    </PressDepth>
  );
}

// Small, inside an empty field: one tap pastes the clipboard.
function PasteButton({ onPaste, label = "Paste payment request" }) {
  const paste = async () => {
    try {
      onPaste(await navigator.clipboard.readText());
    } catch {}
  };
  return (
    <PressDepth onClick={paste} depth={2} aria-label={label} className="h-6! gap-1! px-2! text-[11px]!">
      <Icon path={PASTE_ICON} className="size-[12px]" />
      Paste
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
  return <canvas ref={ref} className={`block ${className}`} style={{ width: side, height: side, borderRadius: Math.round(side * 0.04) }} />;
}

// Every QR in the app is a QrTile: the code
// on a white tile with rounded corners and the same 12 px white margin on
// every side (`p-3`), the tile as large as the code, the code as large as the box it
// is put in allows (in steps of 4 px) and centred in it. The tile is a
// button that leans under the finger. It fills its box, so whoever places it
// sets its room, and shows nothing while the room is too small for a code.
const QR_MARGIN = 12;
function QrTile({ text, label, disabled, onClick }) {
  const [size, setSize] = useState(0);
  const box = useRef(null);
  useLayoutEffect(() => {
    const el = box.current;
    const measure = () => {
      const room = Math.min(el.clientWidth, el.clientHeight) - 2 * QR_MARGIN;
      setSize(Math.max(0, Math.floor(room / 4) * 4));
    };
    measure();
    const watch = new ResizeObserver(measure);
    watch.observe(el);
    return () => watch.disconnect();
  }, []);
  return (
    <div ref={box} className="flex min-h-0 w-full min-w-0 flex-1 items-center justify-center">
      {size >= 64 && (
        <PressDepth depth={0} tilt={4} onClick={onClick} disabled={disabled} aria-label={label} className="h-auto! rounded-[10px]! border-0! bg-white! p-3! ring-1 ring-black dark:bg-white! dark:ring-0">
          <QrImage text={text} size={size} />
        </PressDepth>
      )}
    </div>
  );
}

// The bottom inset uses part of the top padding so the code and its
// actions can sit higher without changing the room available to the code.
function QrPanel({ text, label, disabled, onClick, children, bottomInset = 0, picker }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col" style={{ padding: `${CARD_PAD - bottomInset}px ${CARD_PAD}px ${bottomInset}px` }}>
      {picker || <QrTile text={text} label={label} disabled={disabled} onClick={onClick} />}
      <div className="flex shrink-0 items-center justify-center gap-3 whitespace-nowrap text-[12px]" style={{ height: CARD_PAD }}>
        {children}
      </div>
    </div>
  );
}

// One transfer's handoff, in its row's action bar: it exists only once the
// transfer's sigil is on-chain. Until then the action is greyed and a tap or
// hover says why. A payment with no courier reaches its payee through this
// action: its sealed handoff is prepared in advance, so the share call starts
// within the tap.
// It is the wallet's whose history listed the row (`useWalletView`), and a
// handoff prepared under another view is not shared.
function ProofAction({ id, ready, handOver }) {
  const [handoff, setHandoff] = useState(null);
  const view = useWalletView();
  useEffect(() => {
    if (!ready || !handOver || !view) return;
    let active = true;
    wallet.prepareHandoff(view, id).then((prepared) => {
      if (active) setHandoff(prepared);
    }, () => {});
    return () => { active = false; };
  }, [ready, handOver, id, view]);
  const prepared = handOver && handoff?.id === id && sameView(handoff.view, view) ? handoff : null;
  const shareable = ready && (!handOver || prepared);
  return shareable ? (
    <BarAction icon={SHARE_ICON} label="Proof" name="Share handoff" onClick={() => wallet.shareHandoff(view, id, prepared).catch(() => {})} />
  ) : (
    <ProofNotReady />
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
    <span className="flex min-w-0 flex-1" onPointerEnter={hover(true)} onPointerLeave={hover(false)}>
      <Popover
        label="Proof not ready"
        open={open}
        onOpenChange={(next) => setOpen(next || hovered.current)}
        side="top"
        triggerClassName="flex min-w-0 flex-1"
        className="w-[200px] p-2.5! text-[12px] leading-snug"
        trigger={
          <span className="flex min-w-0 flex-1 opacity-40">
            <BarAction icon={SHARE_ICON} label="Proof" name="Proof not ready yet" />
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
  const view = useWalletView();
  const [status, setStatus] = useState("");
  const timer = useRef(null);
  useEffect(() => () => clearTimeout(timer.current), []);
  const show = (next) => {
    setStatus(next);
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setStatus(""), 2000);
  };
  const pick = async () => {
    const file = await pickFile(".txt,.handoff,text/plain");
    if (!file) return;
    try {
      const result = await wallet.importProof(view, file);
      show(result.placeholder ? "Placeholder" : result.received.length ? "Imported" : "Nothing new");
    } catch {
      show("Failed");
    }
  };
  return (
    <PressDepth depth={0} onClick={pick} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
      <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
        <span className="flex items-center gap-2">
          <Icon path={status === "Imported" ? CHECK_ICON : UPLOAD_ICON} className="size-[20px]" />
          Import a handoff file
        </span>
        <Swap id={status}>{status && <span className="text-[12px] font-normal">{status}</span>}</Swap>
      </span>
      <span className="w-full truncate text-[12px]">A payer can share a sealed handoff directly</span>
    </PressDepth>
  );
}

function ScanButton({ onClick, compact = false }) {
  return (
    <button type="button" onClick={onClick}
      className={compact
        ? "flex items-center justify-center gap-2 px-3 py-2 text-sm"
        : "flex aspect-square max-h-full w-full max-w-[280px] flex-col items-center justify-center gap-2 rounded-[14px] border border-current text-sm"}>
      <Icon path={SCAN_ICON} className={compact ? "size-4" : "size-6"} />
      {compact ? "Scan QR" : "Click to scan"}
    </button>
  );
}

function Scanner({ onResult, onCancel, active = true, startOnMount = false, fill = false }) {
  const video = useRef(null);
  const result = useRef(onResult);
  result.current = onResult;
  const visible = useIsPresent();
  const cardOpen = useContext(MyCardOpen);
  const present = active && visible && !cardOpen;
  // Send's Scan and Withdraw mount the scanner at a tap of their own.
  const [attempt, setAttempt] = useState(startOnMount ? 1 : 0);
  const [error, setError] = useState("");
  const start = () => {
    setError("");
    setAttempt((number) => number + 1);
  };

  // Away (sliding out, hidden, or under My contact) the camera is off but the
  // view stays as it was; coming back, it waits for Click to scan again.
  const away = useRef(false);

  useLayoutEffect(() => {
    if (!present) {
      away.current = true;
      return;
    }
    if (away.current) {
      away.current = false;
      if (attempt || error) {
        setAttempt(0);
        setError("");
        return;
      }
    }
    if (!attempt) return;
    let stream = null;
    let timer = null;
    let stopped = false;
    const stop = () => {
      stopped = true;
      clearInterval(timer);
      stream?.getTracks().forEach((track) => track.stop());
      stream = null;
    };
    (async () => {
      try {
        try {
          stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: "environment" } }, audio: false });
        } catch (failure) {
          // Retry without camera preferences only when choosing a device
          // failed. A denial should end this attempt after a single prompt.
          if (stopped || !["OverconstrainedError", "NotFoundError"].includes(failure?.name)) throw failure;
          stream = await navigator.mediaDevices.getUserMedia({ video: true, audio: false });
        }
        if (stopped) return stop();
        video.current.srcObject = stream;
        await video.current.play();
        if (stopped) return;
        const native = "BarcodeDetector" in window ? new window.BarcodeDetector({ formats: ["qr_code"] }) : null;
        const jsQR = native ? null : (await import("jsqr")).default;
        if (stopped) return;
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
              stop();
              result.current(value);
            }
          } catch {
            // A frame that cannot be read yet; the next one is tried.
          } finally {
            busy = false;
          }
        }, 200);
      } catch (failure) {
        if (stopped) return;
        stop();
        const denied = failure?.name === "NotAllowedError";
        const message = denied ? "Camera permission denied" : "QR scanner not available";
        if (onCancel) onCancel(message);
        else setError(denied ? "Camera permission denied. If Try again skips the prompt, allow camera access in this site’s browser settings." : message);
      }
    })();
    return stop;
  }, [attempt, present]);

  // Over the whole screen (`fill`): the camera edge to edge, cropped to
  // fill it, under what the page lays over it; a refusal at its foot.
  if (fill) return (
    <section aria-label="QR scanner" className="absolute inset-0 bg-black">
      {attempt && !error ? (
        <video ref={video} autoPlay playsInline muted className="absolute inset-0 h-full w-full object-cover" />
      ) : !error && (
        <div className="absolute inset-0 grid place-items-center"><ScanButton onClick={start} /></div>
      )}
      {error && (
        <div className="absolute inset-x-4 bottom-[max(64px,calc(env(safe-area-inset-bottom)+48px))] z-30 flex flex-col items-center gap-2 rounded-[12px] bg-white p-3 text-center text-black dark:bg-black dark:text-white">
          <CardError message={error} />
          <TextAction icon={SCAN_ICON} onClick={start}>Try again</TextAction>
        </div>
      )}
    </section>
  );
  return (
    <section aria-label="QR scanner" className="flex min-h-0 flex-1 flex-col items-center">
      <div className="flex min-h-0 w-full flex-1 items-center justify-center">
        {error ? (
          <div className="flex max-w-72 flex-col items-center gap-2 text-center">
            <TextAction icon={SCAN_ICON} onClick={start}>Try again</TextAction>
            <CardError message={error} />
          </div>
        ) : attempt ? (
          <video
            ref={video}
            autoPlay
            playsInline
            muted
            className="aspect-square max-h-full w-auto max-w-full rounded-[14px] bg-black object-contain" style={{ width: "min(100%, 280px)" }}
          />
        ) : <ScanButton onClick={start} />}
      </div>
    </section>
  );
}

// The wallet's contacts (docs/wallet.md, Contacts and authenticated
// messages) are kept in its keyfile and backup, not in this browser. A
// contact is added from its public card and sends nothing; it is pending
// until it accepts, which asking it for a payment lets it do; requests are
// sent to, and cancelled from, the contact itself.

// Whether another contact than `except` has `name`.
function nameTaken(contacts, name, except) {
  const given = name.trim().toLowerCase();
  return contacts.some((c) => c.id !== except && c.name.trim().toLowerCase() === given);
}

// Add a contact from its public card, pasted or scanned, under a name, as
// Add a courier works: under the contact list, the name and the card's
// field with Paste and Scan at its end (Scan opens the camera over the
// whole screen, as Send's does), Cancel and Add sharing the width under
// them, a refusal under its field. Or, with `introduction` (one that
// carries no request: those are Activity's), accept the one who introduced
// themselves under a name, or dismiss them; its refusals are the card's
// first row (`onMessage`).
function AddContact({ contacts, introduction, initialCard = "", nameField, onAdd, onAccept, onDismiss, onMessage, onCancel }) {
  const [name, setName] = useState("");
  const [card, setCard] = useState(initialCard);
  const [nameError, setNameError] = useState("");
  const [cardError, setCardError] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(false);
  const take = (value) => {
    setCard(normalizeScannedPayment(value));
    setCardError("");
  };
  const paste = async () => {
    try {
      take((await navigator.clipboard.readText()).trim());
    } catch {}
  };
  const refusal = nameError || cardError;
  useEffect(() => onMessage?.(refusal ? { key: refusal, text: refusal, error: true, onDismiss: () => { setNameError(""); setCardError(""); } } : null), [refusal]);
  const save = async () => {
    if (busy) return;
    if (!name.trim()) return setNameError("Give the contact a name");
    if (nameTaken(contacts, name)) return setNameError(`Another contact is called ${name.trim()}`);
    setBusy(true);
    try {
      if (introduction) await onAccept(name.trim());
      else {
        let parsed;
        try {
          parsed = await wallet.parseRequest(card);
        } catch {
          setCardError("Not a contact card");
          return;
        }
        // A payment request, even one for any amount with no message, is not
        // a card: its payee takes no introductions on it.
        if (!parsed.card) {
          setCardError("That is a payment request, not a contact card");
          return;
        }
        await onAdd(name.trim(), card);
      }
    } catch (e) {
      (introduction ? setNameError : setCardError)(uiError(e, introduction ? "Could not accept" : "Could not add the contact"));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        save();
      }}
      className="flex flex-col gap-1"
    >
      {introduction && <p className="pb-1 text-[12px] leading-snug"><span className="tabular-nums">{shortAddress(introduction.mailbox)}</span> · Name them to accept.</p>}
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
        hint={onMessage ? undefined : nameError}
        invalid={!!nameError}
      />
      {introduction ? (
        <div className="flex flex-wrap justify-end gap-2 pt-1">
          <PressDepth onClick={onDismiss} disabled={busy}>Dismiss</PressDepth>
          <PressDepth type="submit" disabled={busy}>Accept</PressDepth>
        </div>
      ) : (
        <>
          <FloatingLabelInput
            label="Contact card"
            value={card}
            onChange={take}
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            hint={cardError}
            invalid={!!cardError}
            trailing={
              <span className="flex items-center">
                {navigator.clipboard?.readText && (
                  <PressDepth depth={0} type="button" aria-label="Paste a contact card" onClick={paste} className="h-8! w-8! border-0! px-0!">
                    <Icon path={PASTE_ICON} className="size-[16px]" />
                  </PressDepth>
                )}
                <PressDepth depth={0} type="button" aria-label="Scan a contact card" onClick={() => { setCardError(""); setScanning(true); }} className="h-8! w-8! border-0! px-0!">
                  <Icon path={SCAN_ICON} className="size-[16px]" />
                </PressDepth>
              </span>
            }
          />
          <div className="grid grid-cols-2 gap-2.5 pt-2">
            <PressDepth type="button" onClick={onCancel} aria-label="Cancel adding a contact" wrapperClassName="w-full" className="h-11! w-full">
              Cancel
            </PressDepth>
            <PressDepth type="submit" disabled={busy || !card.trim()} wrapperClassName="w-full" className="h-11! w-full">
              Add
            </PressDepth>
          </div>
          {createPortal(
            <AnimatePresence>
              {scanning && (
                <ScanCard key="scan-card" title="Scan a contact card" text="Hold their contact card's QR code inside the square."
                  onClose={() => setScanning(false)} onResult={(value) => { take(value); setScanning(false); }} />
              )}
            </AnimatePresence>,
            document.body,
          )}
        </>
      )}
    </form>
  );
}

// A request this wallet sent a contact (`request`: its record, `name`
// the contact's), over the whole card: whom it asked, the amount, its
// note, when, how it stands in words, and while open Show QR (its code
// over the whole screen, as Request's) and Copy link, then Cancel request,
// which asks first ("Keep it" or "Cancel request" again) and stays here,
// saying Cancelled, once the wallet has cancelled it (`onCancel`). A
// contact still pending cannot be told of a cancellation: the wallet
// cancels no request of theirs until they accept (`pending`).
function RequestDetail({ request, name, pending, price, onCancel }) {
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [cancelled, setCancelled] = useState(false);
  const [code, setCode] = useState(false);
  const state = cancelled ? "cancelled" : request.state;
  const open = state === "open";
  const amount = request.amount ? formatBtc(request.amount) : "Any amount";
  const when = typeof request.created === "number" ? timeAgoAt(request.created) : timeAgo(request.created);
  const status = open ? (pending ? `Waiting for ${name} to accept you and pay` : `Waiting for ${name} to pay`)
    : state === "paid" ? `${name} paid it` : state === "declined" ? `${name} declined it` : "Cancelled";
  const link = open && request.request ? payUrl(request.request) : "";
  const offered = useOffered(link);
  const { copy, status: copied } = useCopyToClipboard();
  const copyLink = () => link && handOut(request.request, offered, (checked) => copy(link, offered, checked));
  const cancel = async () => {
    setBusy(true);
    setError("");
    try {
      await onCancel();
      setCancelled(true);
      setConfirming(false);
    } catch (e) {
      setError(uiError(e, "Could not cancel the request"));
    }
    setBusy(false);
  };
  return (
    <div className="no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto">
      <div className="flex flex-col items-center gap-1 border-b border-black px-4 py-5 text-center dark:border-white">
        <p className="text-[14px]">You asked {name}</p>
        <p className={`text-[36px] font-semibold leading-tight tracking-tight tabular-nums ${state === "cancelled" ? "line-through" : ""}`}>{amount}</p>
        {request.amount ? <p className="text-[13px]">{formatUsd(request.amount, price)}</p> : null}
      </div>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 border-b border-black px-4 py-3 text-[14px] dark:border-white">
        {request.memo && <><dt className="font-semibold">Note</dt><dd className="break-words">{request.memo}</dd></>}
        <dt className="font-semibold">Asked</dt><dd>{when ?? "At an unknown time"}</dd>
        <dt className="font-semibold">Status</dt><dd role="status">{status}</dd>
      </dl>
      {link && (
        <div className="flex items-center justify-center gap-4 border-b border-black px-2 py-1.5 dark:border-white">
          <TextAction icon={SHOW_QR_ICON} onClick={() => setCode(true)}>Show QR</TextAction>
          <TextAction icon={copied === "copied" ? CHECK_ICON : COPY_ICON} onClick={copyLink}>{copied === "copied" ? "Copied" : "Copy link"}</TextAction>
        </div>
      )}
      {open && pending && <p className="px-4 py-3 text-[13px] leading-snug">It can be cancelled once {name} has accepted you as a contact.</p>}
      {open && !pending && (
        <div className="flex flex-col gap-2 px-4 py-3">
          {confirming ? (
            <>
              <p className="text-[13px] leading-snug">Cancel this request? {name} can no longer pay it.</p>
              <div className="grid grid-cols-2 gap-2.5">
                <PressDepth onClick={() => setConfirming(false)} disabled={busy} wrapperClassName="w-full" className="h-11! w-full">Keep it</PressDepth>
                <PressDepth onClick={cancel} disabled={busy} aria-label="Confirm cancelling the request" wrapperClassName="w-full" className="h-11! w-full">Cancel request</PressDepth>
              </div>
            </>
          ) : (
            <PressDepth onClick={() => setConfirming(true)} wrapperClassName="w-full" className="h-11! w-full gap-2!">
              <Icon path={CLOSE_ICON} className="size-[18px]" />
              Cancel request
            </PressDepth>
          )}
        </div>
      )}
      {error && <p role="alert" className="px-4 pb-3 text-[13px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      {createPortal(
        <AnimatePresence>
          {code && link && (
            <FullscreenCard key="sent-request-code" label="Request QR code" onClose={() => setCode(false)}>
              <div className="flex shrink-0 flex-col items-center gap-1 pb-4">
                <h2 className="text-[20px] font-medium">You asked {name}</h2>
                <span className="text-[44px] font-semibold leading-none tracking-tight">{amount}</span>
              </div>
              <div className="flex aspect-square w-full flex-col">
                <QrTile text={link} label="Copy the request link" onClick={copyLink} />
              </div>
            </FullscreenCard>
          )}
        </AnimatePresence>,
        document.body,
      )}
    </div>
  );
}

// A contact: its name, the courier this wallet's cards for it name, and the
// requests sent it, each to take back.
function ContactDetail({ contact, contacts, sent, courier, nameField, actions, onBack, onOpenRequest }) {
  const [name, setName] = useState(contact.name);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const run = async (action, fallback) => {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (e) {
      setError(uiError(e, fallback));
    }
    setBusy(false);
  };
  const rename = () => {
    if (!name.trim()) return setError("Give the contact a name");
    if (nameTaken(contacts, name, contact.id)) return setError(`Another contact is called ${name.trim()}`);
    if (name.trim() === contact.name) return onBack();
    run(async () => {
      await actions.rename(contact.id, name.trim());
      onBack();
    }, "Could not rename the contact");
  };
  const choices = [courier.standard, ...courier.known].filter((c, i, all) => c && all.indexOf(c) === i);
  const Choice = ({ value, title }) => {
    const on = (contact.courier ?? undefined) === value;
    return (
      <PressDepth depth={on ? 2 : 1} onClick={() => !on && run(() => actions.setContactCourier(contact.id, value), "Could not change the courier")} disabled={busy} aria-pressed={on} className="h-8! gap-1! px-2! text-[12px]!">
        {on && <Icon path={CHECK_ICON} className="size-[12px]" />}
        {title}
      </PressDepth>
    );
  };
  return (
    <div className="flex flex-col gap-2">
      <form
        onSubmit={(event) => {
          event.preventDefault();
          rename();
        }}
        className="flex flex-col gap-1"
      >
        <FloatingLabelInput label="Name" value={name} inputRef={nameField} onChange={(value) => { setName(value); setError(""); }} maxLength={40} autoComplete="off" />
        <p className="text-[12px] leading-snug">
          {contact.pending ? "Added. They hear of you when you ask them for a payment, and can accept then." : contact.applied_at ? `Last heard from them ${timeAgoAt(contact.applied_at) ?? "at an unknown time"}.` : "Added."}
        </p>
        {!contact.pending && !contact.card_courier && (
          <p className="text-[12px] leading-snug">They take payments directly only: you hand them each proof as a file, and requests cannot be sent to them.</p>
        )}
      </form>
      <div className="flex flex-col gap-1.5">
        <span className="text-[12px] font-semibold">Courier for this contact</span>
        <div className="flex flex-wrap gap-1.5">
          <Choice value={undefined} title="Same as mine" />
          {choices.map((c) => <Choice key={c} value={c} title={hostOf(c)} />)}
        </div>
      </div>
      {sent.length > 0 && (
        <div className="flex flex-col gap-1.5">
          <span className="text-[12px] font-semibold">Requests sent</span>
          {/* A tap shows one, with Cancel request while it is open. */}
          {[...sent].reverse().map((r) => {
            const amount = r.amount ? formatBtc(r.amount) : "Any amount";
            const ended = r.state === "declined" || r.state === "cancelled";
            return (
              <PressDepth key={r.hash} depth={0} onClick={() => onOpenRequest(r)} aria-label={`The request for ${amount}`} wrapperClassName="w-full"
                className="h-9! w-full justify-between! gap-2! border-0! px-0! text-left text-[12px]! font-normal!">
                <span className={`min-w-0 truncate ${ended ? "opacity-70" : ""}`}>
                  <span className={ended ? "line-through" : ""}>{amount}</span>
                  {r.memo ? ` · ${r.memo}` : ""}
                  {` · ${r.state === "open" ? "Open" : r.state === "paid" ? "Paid" : r.state === "declined" ? "Declined" : "Cancelled"}`}
                </span>
                <Icon path={CHEVRON_RIGHT_ICON} className="size-[18px] shrink-0" />
              </PressDepth>
            );
          })}
        </div>
      )}
      {error && <p role="alert" className="text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      <div className="flex justify-end gap-2 pt-1">
        <PressDepth onClick={rename} disabled={busy}>Save</PressDepth>
      </div>
    </div>
  );
}

// A square icon button beside the tab bar, in its style: My contact (the QR
// icon) and the contacts toggle (an address book, filled in while the
// contacts show). Its hint shows while a mouse is over it, or while a finger
// holds it (a hold that showed the hint opens nothing).
function FrameButton({ icon, label, hintText, hintId, pressed, popup, disabled = false, onClick }) {
  const [hint, setHint] = useState(false);
  const hold = useRef(null);
  const held = useRef(false);
  const release = () => {
    clearTimeout(hold.current);
    hold.current = null;
  };
  useEffect(() => release, []);
  return (
    <div className="relative flex shrink-0">
      <AnimatePresence>
        {hint && (
          <motion.span key="hint" {...FADE} role="tooltip" id={hintId}
            className="pointer-events-none absolute bottom-full right-0 z-[100] mb-2 whitespace-nowrap rounded-[9px] border border-black bg-white px-2.5 py-1.5 text-[12px] dark:border-white dark:bg-black">
            {hintText}
          </motion.span>
        )}
      </AnimatePresence>
      <button type="button" aria-label={label} aria-describedby={hintId} aria-haspopup={popup} aria-pressed={pressed} disabled={disabled}
        onClick={() => {
          if (held.current) return void (held.current = false);
          setHint(false);
          onClick();
        }}
        onPointerEnter={(event) => event.pointerType === "mouse" && setHint(true)}
        onPointerLeave={(event) => event.pointerType === "mouse" && setHint(false)}
        onPointerDown={(event) => {
          if (event.pointerType === "mouse") return;
          held.current = false;
          release();
          hold.current = setTimeout(() => {
            held.current = true;
            setHint(true);
          }, 500);
        }}
        onPointerUp={(event) => {
          if (event.pointerType === "mouse") return;
          release();
          setHint(false);
        }}
        onPointerCancel={() => {
          release();
          setHint(false);
        }}
        onContextMenu={(event) => event.preventDefault()}
        className={`grid w-11 select-none place-items-center rounded-[9px] border border-black shadow-[inset_0_1px_2px_rgba(28,25,23,0.07)] outline-none [-webkit-touch-callout:none] disabled:opacity-40 dark:border-white dark:shadow-[inset_0_1px_2px_rgba(0,0,0,0.45)] ${pressed ? "bg-black text-white dark:bg-white dark:text-black" : "bg-white focus-visible:bg-black/5 active:bg-black/5 dark:bg-black dark:focus-visible:bg-white/10 dark:active:bg-white/10"}`}
        style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}>
        <Icon path={icon} className="size-[24px]" />
      </button>
    </div>
  );
}

// My contact's button: its card, fullscreen.
function MyContactButton({ onOpen }) {
  return <FrameButton icon={QR_ICON} label="My contact" hintText="Display your contact card QR code" hintId="my-contact-hint" popup="dialog" onClick={onOpen} />;
}

// The contact book's toggle, left of My contact on every tab: the book over
// the tab's pane, or back to the tab.
function ContactsButton({ on, disabled, onClick }) {
  return <FrameButton icon={CONTACTS_ICON} label="Contacts" hintText={on ? "Close your contacts" : "Show your contacts"} hintId="contacts-hint" pressed={on} disabled={disabled} onClick={onClick} />;
}

// Whether Send's or Request's settings show (`settingsOn`), whether their
// gear does (`gear`), and what it opens, told to the App (`report`), which
// renders the frame's one SettingsGear for whichever tab is on show.
function useFrameToggles(report, { settingsOn, gear }, onSettings) {
  const handler = useRef(null);
  handler.current = onSettings;
  useLayoutEffect(() => {
    report?.({ settingsOn, gear, settings: () => handler.current() });
  }, [report, settingsOn, gear]);
}

// Set once My contact has been opened in this browser: its explainer shows
// that first time only.
const CARD_EXPLAINED_KEY = "glass_card_explained";

// My contact, over the whole screen: "Your contact card" over the card's
// code with Copy and New card (the first time, what it is for under the
// heading). A tap anywhere but those three, or Escape, closes it, back to
// whatever was on show.
function MyCardDialog({ actions, onClose }) {
  const [message, setMessage] = useState(null);
  const [explain] = useState(() => !readJson(CARD_EXPLAINED_KEY, false));
  useEffect(() => { if (explain) writeJson(CARD_EXPLAINED_KEY, true); }, []);
  return (
    <FullscreenCard label="My contact" onClose={onClose}>
      <div className="flex shrink-0 flex-col items-center gap-2 px-4 pb-6 text-center">
        <h2 className="text-[20px] font-medium">Your contact card</h2>
        {explain && <p className="text-[14px]">Let others scan this to add you to their contacts.</p>}
      </div>
      <div className="flex aspect-[10/11] w-full flex-col">
        <MyCardView actions={actions} onMessage={setMessage} />
      </div>
      <p role={message?.error ? "alert" : "status"} className={`min-h-10 px-4 text-center text-[13px] ${message?.error ? "text-red-600 dark:text-red-400" : ""}`}>{message?.text}</p>
    </FullscreenCard>
  );
}

// A camera over the whole screen (Send's Scan, Add contact's): the video
// edge to edge, under the safe areas too, and over it the square to hold
// a code in, the rest dimmed, and what to do in a box under it; a tap
// anywhere else, or Escape, closes it, as any page over the whole screen.
function ScanCard({ title, text, onResult, onClose, active = true }) {
  return (
    <FullscreenCard label={title} onClose={onClose}>
      <Scanner fill startOnMount onResult={onResult} active={active} />
      <div className="pointer-events-none relative z-10 flex flex-col items-center">
        <div aria-hidden className="aspect-square w-[min(72vw,280px)] rounded-[16px] border-2 border-white shadow-[0_0_0_100vmax_rgba(0,0,0,0.4)]" />
        <div className="mt-6 flex max-w-[300px] flex-col items-center gap-1 rounded-[12px] bg-white px-4 py-2.5 text-center text-black dark:bg-black dark:text-white">
          <p className="text-[17px] font-semibold">{title}</p>
          <p className="text-[13px] leading-snug">{text}</p>
        </div>
      </div>
    </FullscreenCard>
  );
}

// A page over the whole screen (My contact, Request's code): what it holds,
// centred, and at its foot "Tap to go back", quietly. A tap anywhere but a
// button, or Escape, closes it, back to whatever was on show.
// A quiet line that says what a first tap does: small, in full ink as all
// text is (grey is for what cannot be tapped now, or is struck through).
const HINT = "text-[12px]";

function FullscreenCard({ label, onClose, children }) {
  useEffect(() => {
    const onKey = (event) => event.key === "Escape" && onClose();
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [onClose]);
  // The wallet under it takes no input meanwhile.
  useEffect(() => {
    const frame = document.querySelector("main");
    if (!frame) return;
    frame.inert = true;
    return () => { frame.inert = false; };
  }, []);
  return (
    <motion.div
      {...FADE}
      role="dialog"
      aria-modal="true"
      aria-label={label}
      onClick={(event) => !event.target.closest("button") && onClose()}
      className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-white px-4 dark:bg-black"
    >
      <div className="flex w-full max-w-[420px] flex-col items-center">{children}</div>
      <p className="pointer-events-none absolute inset-x-0 bottom-[max(24px,env(safe-area-inset-bottom))] z-20 flex justify-center">
        <span className={`rounded-full bg-white px-3 py-1 dark:bg-black ${HINT}`}>Tap to go back</span>
      </p>
    </motion.div>
  );
}

function MyCardView({ actions, onMessage }) {
  const [card, setCard] = useState("");
  const [error, setError] = useState("");
  const [attempt, setAttempt] = useState(0);
  const [replacing, setReplacing] = useState(false);
  const [busy, setBusy] = useState(false);
  // Copy and Share hand the card out only while the stored wallet holds its
  // address (`handOut`).
  const offered = useOffered(card);
  const copier = useCopyToClipboard();
  const { status } = copier;
  const copy = (text) => handOut(card, offered, (checked) => copier.copy(text, offered, checked));
  // Copy and the code hand out the card's link (`cardUrl`), which opens
  // this app; Add contact and Send read the link as the card.
  const hand = () => copy(cardUrl(card));
  // Another wallet is stored now: its card is loaded, and this one is not on show.
  useEffect(() => wallet.subscribeEvents((event) => {
    if (event.type === "wallet_changed" || event.type === "wallet_reloaded") {
      setCard("");
      setAttempt((value) => value + 1);
    }
  }), []);
  useEffect(() => {
    let live = true;
    setError("");
    actions.publicCard().then(
      (value) => live && setCard(value),
      (e) => live && setError(uiError(e, "Your contact card could not be loaded")),
    );
    return () => void (live = false);
  }, [attempt]);
  useEffect(() => {
    onMessage(
      error
        ? { key: "load", text: `${error}. Tap the code to try again.`, error: true }
        : replacing
          ? { key: "replace", text: "Share the new QR with anyone who wants to add you. Your existing contacts stay connected." }
          : null,
    );
  }, [error, replacing]);
  const replace = async () => {
    if (!replacing) return setReplacing(true);
    setBusy(true);
    setError("");
    try {
      setCard(await actions.rotatePublicCard());
      setReplacing(false);
    } catch (e) {
      setError(uiError(e, "Could not make a new card"));
    }
    setBusy(false);
  };
  return (
    <QrPanel text={card ? cardUrl(card) : ""} label="Copy contact card" onClick={() => (card ? hand() : error && setAttempt((value) => value + 1))}>
      <TextAction icon={status === "copied" ? CHECK_ICON : COPY_ICON} disabled={!card} onClick={() => card && hand()}>
        {status === "copied" ? "Copied" : "Copy"}
      </TextAction>
      <TextAction icon={RESEND_ICON} onClick={replace} disabled={!card || busy}>
        {replacing ? "Tap again to replace" : "New card"}
      </TextAction>
    </QrPanel>
  );
}

// What to do next, as a numbered list for the top section above the tab bar.
// A refusal in sentence case, unless it opens with an address or handle.
const sentence = (text) => (/^[a-z]+(\s|$)/.test(text) ? text.charAt(0).toUpperCase() + text.slice(1) : text);

function Steps({ items }) {
  return (
    <ol className="flex flex-col gap-2">
      {items.map((item, i) => (
        <li key={item} className="flex items-center gap-3 text-[14px]">
          <span className="grid size-6 shrink-0 place-items-center rounded-[7px] border border-black text-[12px] font-semibold tabular-nums dark:border-white">{i + 1}</span>
          <span>{item}</span>
        </li>
      ))}
    </ol>
  );
}

// The rails Withdraw pays out on: what each is called, what its page's
// field asks for, and the two lines under its name where both are offered
// (what it pays to, and whether a fee comes out of the amount: the bridge
// pays the script the coin's value less a size fee, while a Lightning
// payment's review shows the routing fee cap the payer approves, and what
// the route does not use comes back).
const BITCOIN_ICON = "M360-120v-80H240v-80h80v-400h-80v-80h120v-80h80v80h80v-80h80v85q52 14 86 56.5t34 98.5q0 29-10 55.5T682-497q35 21 56.5 57t21.5 80q0 66-47 113t-113 47v80h-80v-80h-80v80h-80Zm40-400h160q33 0 56.5-23.5T640-600q0-33-23.5-56.5T560-680H400v160Zm0 240h200q33 0 56.5-23.5T680-360q0-33-23.5-56.5T600-440H400v160Z";
const BOLT_ICON = "m320-80 40-280H160l360-520h80l-40 320h240L400-80h-80Z";
const RAILS = {
  bitcoin: { name: "Bitcoin", icon: BITCOIN_ICON, field: "Bitcoin address", takes: "To a Bitcoin address", fee: "Network fee taken from the amount" },
  lightning: { name: "Lightning", icon: BOLT_ICON, field: "Invoice or name@domain", takes: "To an invoice or name@domain", fee: "Routing fee shown before you pay" },
};
// How long a typed Lightning amount must stay unchanged before its routing
// fee is asked for. Each quote has the payout service look up the payee's
// terms, fetch a real invoice and ask LND for a route under a small shared
// pool of lookups; an aborted fetch does not stop that work, so a quote per
// keypress could crowd out the one for the amount finally typed.
const QUOTE_SETTLE_MS = 350;
// A mode's place in Send, so a change of mode slides forward (from the
// right) or back.
// A checked tip's handle as Tip on X shows it: in X's case once its
// profile is found, else as typed, lowercase.
function shownHandle(recipient) {
  return recipient?.profile?.state === "found" ? recipient.profile.handle : recipient?.tip;
}

const SEND_ORDER = { amount: -1, rail: -1, to: 0, pad: 1, scan: 2, unlock: 2 };

// What Send's slide says while a payee is read (the contacts' first row
// while one picked there is).
const READING_MESSAGE = { key: "reading", text: "Reading request…" };
// How long a reason stays in Send's slide (`said`): a second, and the time
// to read it, three at most.
const sayFor = (text) => Math.min(3000, 1000 + 40 * text.length);

// Filtering a draft keeps its selected survivor, or the next surviving
// payment when that selection was removed. An empty draft starts afresh.
function filterSendDraft(saved, keep) {
  if (!saved) return null;
  const list = saved.list.filter(keep);
  if (!list.some((p) => p.address || p.amount > 0)) return null;
  if (list.length === saved.list.length) return saved;
  const selected = list.findIndex((p) => p.id === saved.list[saved.at].id);
  const next = saved.list.slice(0, saved.at).filter(keep).length;
  return { ...saved, list, at: selected < 0 ? Math.min(next, list.length - 1) : selected };
}

// The draft `saved` with every payee's decision dropped (whom it goes to,
// whom Tell names, whether a card can go, and the view they were decided
// in): Send opens it deciding each payee again, and offers no slide until
// every one is (`undecided`). For a batch the wallet refused because a
// disclosure changed since its slide: any of its payees may be the one.
function undecideSendDraft(saved) {
  if (!saved) return null;
  const strip = ({ payee: _payee, attribution: _attribution, attachable: _attachable, view: _view, ...rest }) => rest;
  return { ...saved, list: saved.list.map((p) => (p.recipient && !p.recipient.withdraw ? { ...p, recipient: strip(p.recipient) } : p)) };
}

// Send opens on the number pad. With no payee yet the balance is in the top
// section, and a row of buttons stands between it and the pad: Contact (the
// contacts over the whole card, a tap paying one, Back under them), Scan
// (the camera over the whole screen), Paste (the clipboard read at once),
// Onboard, which makes the payee a gift link for the amount on the pad,
// funded by its slide, and, where the network has a tip service, Tip on X,
// the same pad for a tip of its amount to an X handle, checked and then
// tipped by its slide (`TipRow`). Once
// there is a payment a box takes the buttons' place, and the top section's
// room: a row for each payment, its name and amount and its Remove, the one
// on the pad in bold with its switch under it, a tap putting another there.
// The box's foot holds + (every contact, with Scan and Paste and Back under
// them, in the place of the box and the pad), and their Total; the slide
// pays them all on one sigil. What a read or a refusal says fades in over
// the slide's label for a moment, the layout above it unmoved (`said`).
// The frame's settings gear (told with `onToggles`), on the landing alone,
// puts the settings in its place, Close under them going back to it:
// whether a payment to a payee that is no contact carries this wallet's
// card, among them.
// The payments scheduled when Send last closed (`draft`, a ref the App
// keeps) come back, unless Send opens with a request of its own.
// Send's refusal once the wallet it was opened for is no longer the one open.
const SEND_WALLET_REPLACED = "This wallet was replaced: close Send and review the payment again";
function SendFlow({ inActivity = false, acceptCards, onCourierChanged, start, draft, balance, price, header, onFull, onToggles, book, nameAtMailbox, actions, faucet, onSend, onGift, gifts = [], recent = [], onPayAgain, onTakeBackGift, onGiftLink, onDone, onUnlocked, onTipBatch, tipped = [], profiles = {} }) {
  const reduced = useReducedMotion();
  // The wallet the screen shows.
  const walletView = useWalletView();
  // The wallet this Send is of (`sendView`): the one whose screen opened
  // it, or the one a refused or queued payment it reopens was reviewed in,
  // pinned for as long as Send stays open (the first one known, where none
  // was yet). Every read and payment Send makes is asked of it alone. Once
  // the screen shows another wallet (another tab restored one, another copy
  // of the same seed included), or the wallet refuses a read as changed,
  // Send is `replaced`: nothing can be slid for until it is opened again,
  // since what it shows was read from a wallet that is no longer the one
  // open.
  //
  // A payment it reopens (Retry, Send again on a queued row) is confirmed
  // again as it was reviewed (`reviewed`) only in the wallet it was
  // reviewed in. Reviewed in another copy (the same seed restored since,
  // a queue row kept across it), it is reviewed afresh in the wallet
  // shown, under the same queue id, so the wallet still knows it if that
  // copy paid it.
  const [reviewed] = useState(() => (start.reviewed && (!walletView || sameShown(start.reviewed.view, walletView)) ? start.reviewed : null));
  const pinned = useRef(reviewed?.view ?? walletView ?? null);
  if (pinned.current === null && walletView) pinned.current = walletView;
  const sendView = pinned.current;
  const [changedSeen, setChangedSeen] = useState(false);
  const replaced = changedSeen || (sendView !== null && !sameShown(sendView, walletView));
  const [restored] = useState(() => (!start.address && !start.withdraw && !start.unlock && draft.current) || null);
  useEffect(() => {
    if (replaced) setSendError(SEND_WALLET_REPLACED);
  }, [replaced]);
  // Opened on an X handle (a tip link, or a tip's Check again): the
  // keypad, with Gift's row on Tip on X and the handle checked as Send
  // opens.
  const [startTip] = useState(() => (NAMES && !start.withdraw && !start.unlock && start.address ? handleFromInput(start.address) ?? tipFromLink(start.address, location.href) : null));
  // The amount keypad, recipient selection, payment review, scanner, gift
  // link or withdrawal unlock, and the direction its pane slides in from.
  // Withdraw in the Activity card: where the network pays out to both
  // Bitcoin and Lightning the rail is chosen first, and its page then asks
  // for that rail's destination; with one rail its page opens at once.
  const rails = [wallet.withdrawals.available && "bitcoin", wallet.lightning.available && "lightning"].filter(Boolean);
  const [rail, setRail] = useState(() => (inActivity && rails.length === 1 ? rails[0] : null));
  // The screen Withdraw opens on, which its card's close control returns
  // to before closing the flow: the chooser where there are two rails, the
  // rail's own page where there is one.
  const withdrawEntry = rails.length > 1 ? "rail" : "to";
  // Start the withdrawal camera only after the user chooses to scan.
  const [withdrawInput, setWithdrawInput] = useState("idle");
  const [view, setView] = useState({ mode: start.unlock ? "unlock" : startTip ? "amount" : start.address || restored?.list[restored.at].address ? "pad" : inActivity ? withdrawEntry : start.withdraw || restored?.list.length > 1 ? "to" : "amount", side: 1 });
  const { mode, side } = view;
  const scanFrom = useRef("amount");
  const scanVisit = useRef(0);
  // The withdrawal waiting on the post step, as an attempt of its own
  // (each slide that opens the step makes a new one): claimed,
  // synchronously, by the first check of that attempt to answer, and
  // dropped by any navigation or by Send leaving, so no later answer, and
  // no answer from an earlier attempt, can send it.
  const awaitingPost = useRef(start.unlock ? {} : null);
  const move = (next) => {
    if (inActivity && next !== "to") setWithdrawInput("idle");
    setView((v) => ({ mode: next, side: reduced ? 0 : SEND_ORDER[next] < SEND_ORDER[v.mode] ? -1 : 1 }));
  };
  // Navigation abandons the read that belonged to the previous view.
  const cancelRead = () => {
    reads.current += 1;
    setReading(false);
  };
  const go = (next) => {
    cancelRead();
    cancelGift();
    awaitingPost.current = null;
    if (next === "scan") {
      scanFrom.current = mode;
      // Reopening while the last pane is animating out still starts a new camera request.
      scanVisit.current += 1;
    }
    if (next === "amount") {
      if (amount.sats) amount.set(0, true);
      setAddress("");
      setRecipient(null);
      setRequested(null);
      setStatus("");
    }
    setSendError("");
    setRecipientError("");
    move(next);
  };
  // What the bridge pays, with this wallet's identity as `owner`, once a
  // Bitcoin address is on the pad; null until it answers.
  const [bridge, setBridge] = useState(null);
  // What the Lightning payout service pays, with `owner` likewise, once a
  // Lightning destination is on the pad; null until it answers.
  const [payout, setPayout] = useState(null);
  // What Withdraw asks for: the destinations this network pays out to.
  // On a rail's page it names that rail's alone.
  const payoutPrompt = withdrawPrompt(rail ? { onchain: rail === "bitcoin", lightning: rail === "lightning" } : { onchain: wallet.withdrawals.available, lightning: wallet.lightning.available });
  // The gift whose code is over the whole screen (`{ link, amount }`): one
  // just funded, or the one a gift's view shows. Closing it leaves what was
  // under it.
  const [gift, setGift] = useState(null);
  // A latest send's gift shown in the card (`{ link, amount, created }`),
  // and how a take back of a gift goes, by its link ("busy", "done",
  // "failed"): it stays on show there whatever the outcome.
  const [giftShown, setGiftShown] = useState(null);
  const [takeBacks, setTakeBacks] = useState({});
  // The landing's latest sends over the whole card, Back under them.
  const [latestOpen, setLatestOpen] = useState(false);
  const [giftReview, setGiftReview] = useState(() => (startTip ? { amount: 0 } : null));
  const activeGiftReview = useRef(giftReview);
  const giftFunding = giftReview?.funding === true;
  const giftActions = useRef(null);
  // Tip on X's slide, brought into view once a handle shows: on a short
  // screen the row under the keys scrolls.
  const tipSlide = useRef(null);
  // The landing's Onboard and Tip on X buttons: the one that opened the pad
  // (or Tip on X's list) is focused again when it closes
  // (`restoreGiftFocus`, its kind).
  const giftButton = useRef(null);
  const tipButton = useRef(null);
  const restoreGiftFocus = useRef(null);
  // What the pad is for: a gift link ("link", Onboard's, its funding slide)
  // or, where the network has a tip service, Tip on X ("tip"), a tip of the
  // keypad's amount to the handle picked (`tipTyped`), once the tip service
  // has said where it goes (`tipTo`: `{ tip, registered, tipAddress,
  // tipView }`); `tipError`, why it could not say. Tip on X's list of
  // handles to pick from (`tipPick`, open under the pad it opens, which
  // Back closes to it), its field's text `tipQuery`.
  const [giftKind, setGiftKind] = useState(startTip ? "tip" : "link");
  const [tipTyped, setTipTyped] = useState(startTip ?? "");
  const [tipTo, setTipTo] = useState(null);
  const [tipError, setTipError] = useState("");
  const [tipPick, setTipPick] = useState(false);
  const [tipQuery, setTipQuery] = useState("");
  const cancelGift = () => {
    activeGiftReview.current = null;
    setGiftReview(null);
    setGiftKind("link");
    setTipTyped("");
    setTipTo(null);
    setTipError("");
    setKeyChanged(null);
  };
  useLayoutEffect(() => {
    if (giftReview && !giftFunding) {
      if (giftKind !== "tip") giftActions.current?.querySelector("button")?.focus({ preventScroll: true });
    } else if (restoreGiftFocus.current && !tipPick) {
      const kind = restoreGiftFocus.current;
      restoreGiftFocus.current = null;
      (kind === "tip" ? tipButton : giftButton).current?.querySelector("button")?.focus({ preventScroll: true });
    }
  }, [giftReview, giftFunding, tipPick]);
  const givenOf = (link) => gifts.find((entry) => giftUrl(entry.secret) === link);
  const given = gift && givenOf(gift.link);
  // Whether this wallet, as Send's, can take back the gift given here.
  const canTakeBack = (entry) => !!entry && !replaced && entry.status !== "claimed" && entry.owner === sendView?.identity && wallet.givenHere(entry) === true;
  // Take back, confirmed: the gift's view shows it under way, then taken
  // back or not; nothing navigates away.
  const takeBack = async (link, entry) => {
    setTakeBacks((all) => ({ ...all, [link]: "busy" }));
    const done = await onTakeBackGift(entry, sendView).catch(() => false);
    setTakeBacks((all) => ({ ...all, [link]: done ? "done" : "failed" }));
  };
  useEffect(() => {
    if (tipTo) tipSlide.current?.scrollIntoView?.({ block: "nearest" });
  }, [tipTo]);
  const [address, setPadText] = useState(startTip ? "" : start.address || restored?.list[restored.at].address || "");
  // The request on the pad as last put there, which an answer the wallet
  // gives later must be for (`decide`): kept as it is set, not as rendered.
  const padText = useRef(address);
  const setAddress = (text) => {
    padText.current = text;
    setPadText(text);
  };
  // The payee read, with the wallet's decisions of whom it goes to and can
  // tell (`payee`, `attribution`) once it answers; `tell` tells that contact
  // the payment was this wallet's (on by default where there is one: null
  // until set, which reads as on).
  const [recipient, setRecipient] = useState(null);
  const [recipientError, setRecipientError] = useState("");
  // The script type of the Bitcoin address on the pad, which the bridge's
  // fee is given by (`{ address, type }`): asked once for each address, not
  // as the amount is typed. A lookup that fails leaves no type, and so no
  // fee line.
  const onchainTo = recipient?.withdraw && !recipient.lightning ? recipient.withdraw : null;
  const [addressType, setAddressType] = useState(null);
  useEffect(() => {
    if (!onchainTo) return;
    let current = true;
    Promise.resolve()
      .then(() => wallet.withdrawals.addressType(onchainTo))
      .then((type) => current && setAddressType({ address: onchainTo, type: type ?? null }), () => current && setAddressType({ address: onchainTo, type: null }));
    return () => { current = false; };
  }, [onchainTo]);
  const onchainType = onchainTo && addressType?.address === onchainTo ? addressType.type : null;
  // The Bitcoin address Send warned was withdrawn to before, while the
  // warning shows: the user takes a new one or asks for it all the same.
  const [reused, setReused] = useState(null);
  // A destination of the other rail read on a rail's page, while its
  // warning shows (`{ rail, value, message }`): the page names what it
  // takes, and the user moves to that rail to withdraw there.
  const [crossed, setCrossed] = useState(null);
  // Unset (null, which reads as on) until the switch is turned or a kept
  // payment restores it.
  const [tell, setTell] = useState(() => restored?.list[restored.at].tell ?? start.tell ?? null);
  // Whether this payment carries this wallet's card, for a payee that is
  // no accepted contact; null until switched, which is the setting below.
  const [attach, setAttach] = useState(() => restored?.list[restored.at].attach ?? start.attach ?? null);
  // Whether payments to non-contacts carry this wallet's card unless their
  // switch says otherwise (a wallet setting; null until read), and whether
  // Send's settings are open in the landing's place.
  const [shareCard, setShareCard] = useState(null);
  const [settings, setSettings] = useState(false);
  // The payees over the whole card in place of the pad (a tap on the pad's
  // payments box), Close extended view under them, the only way back: a
  // tap on a row there puts it on the pad and leaves them expanded.
  const [queueOpen, setQueueOpen] = useState(false);
  // Read again whenever the pad or Send's settings open: the setting may
  // change in another tab. The pad sends what its
  // switch shows (`attachChoice`), so a change made elsewhere after this
  // read applies from the next one; the settings toggle flips what it shows,
  // and does nothing until the setting is read.
  useEffect(() => {
    if (mode !== "pad") return;
    let live = true;
    Promise.resolve(actions.shareCard()).then((on) => { if (live) setShareCard(!!on); }, () => {});
    return () => { live = false; };
  }, [mode, settings]);
  // A handle whose wallet changed since this wallet kept its address: Tip
  // on X offers to pay the new one, once the user has checked.
  // `{ handle, view }`: the forget is made only for the wallet that read it
  // (`view`, as a checked tip's `tipView` below).
  const [keyChanged, setKeyChanged] = useState(null);
  const contacts = book.contacts;
  const typedField = useRef(null);
  // A withdrawal's address or invoice field, open, and what it holds.
  const [typing, setTyping] = useState(false);
  const [typed, setTyped] = useState("");
  const attempt = useRef(null);
  const reads = useRef(0);
  // The read that may still land as a list. A list is built from the draft
  // as it stood when its read began, so removing a payment abandons it.
  const listRead = useRef(null);
  const [reading, setReading] = useState(false);
  useEffect(() => () => {
    if (attempt.current) attempt.current.closed = true;
    reads.current += 1;
  }, []);
  const [status, setStatus] = useState("");
  const [requested, setRequested] = useState(null);
  const [submitting, setSubmitting] = useState(false);
  const [sendError, setSendError] = useState("");
  // The refusal's Queue, when it is one that Queue answers (the last payment
  // still landing), offered beside its reason; after it Send is done.
  const [queueOffer, setQueueOffer] = useState(null);
  const [queued, setQueued] = useState(false);
  const [confirmation, setConfirmation] = useState(0);
  // The slide control now on screen. A pointer drag outlives the control
  // it began on, and its release still calls that control's `confirm`.
  const control = useRef(null);
  // Every payment the slide makes, all on one sigil: `[{ id, address,
  // amount, recipient, queued? }]`, with a queue ID on a payment opened
  // from Activity. The one at `at` is on the pad (or being chosen on the
  // first step); its entry is updated when the pad moves on.
  const ids = useRef(restored ? Math.max(...restored.list.map((p) => p.id)) + 1 : 1);
  const fresh = () => ({ id: ids.current++, intent: {}, address: "", amount: 0, recipient: null, kept: false });
  // `slid`: the intent (payment-intent.js) a payment's last slide confirmed,
  // or the one a refused or queued payment opened Send with, which a slide
  // with nothing changed confirms again; `requireUnpaid`, a request paid
  // from its Activity row, which the wallet must still find open.
  const [payments, setPayments] = useState(() => restored?.list ?? [{ ...fresh(), queued: start.queued, slid: reviewed, requireUnpaid: start.requireUnpaid === true, listed: start.listed ?? null }]);
  const [at, setAt] = useState(restored?.at ?? 0);
  // The pad's row is brought into view in the payments' extended view as
  // it opens or another row goes on the pad, not on every render: the list
  // stays where it was scrolled to.
  const padRow = useRef(null);
  useLayoutEffect(() => {
    padRow.current?.scrollIntoView?.({ block: "nearest" });
  }, [at, queueOpen]);
  const many = payments.length > 1;
  // A payee's pad, or Gift's.
  const padOpen = mode === "pad" || (mode === "amount" && !!giftReview);
  const expanded = queueOpen && padOpen;
  // Leaving the pad (+, the last bin, Close gift, a tab) folds the payees back.
  useEffect(() => { if (!padOpen) setQueueOpen(false); }, [padOpen]);
  // Kept payments restored undecided are decided as Send opens: a batch
  // waits on every payee's decision.
  useEffect(() => {
    payments.forEach((p, i) => {
      if (i !== at && undecided(p.recipient)) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
    });
  }, []);
  const others = payments.reduce((sum, p, i) => (i === at ? sum : sum + p.amount), 0);
  const present = useIsPresent();
  useLayoutEffect(() => () => { activeGiftReview.current = null; }, [present]);
  useEffect(() => {
    if (!present) {
      if (attempt.current) attempt.current.closed = true;
      awaitingPost.current = null;
      cancelRead();
    }
  }, [present]);
  useEffect(() => () => { awaitingPost.current = null; }, []);

  // Accepting the handoff starts the short transition to Activity. The
  // wallet operation continues in App, rather than holding this pad until
  // the network answers.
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
  // A gift link chosen as the payee is for the amount on the pad: its
  // review follows each key, until the slide funds it.
  useEffect(() => {
    const review = activeGiftReview.current;
    if (!review || review.funding || giftKind !== "link" || review.amount === sats) return;
    const next = { amount: sats };
    activeGiftReview.current = next;
    setGiftReview(next);
  }, [sats]);
  // The keys on the pad: with no payee yet (`mode` "amount"), locked while a
  // gift is funded, and a key clears the refusal there;
  // on a payee a key clears the pad's own status line, while a refusal of
  // the payment (another wallet shown, say) stays until it is answered.
  const pressAmount = (key) => {
    if (mode === "amount") {
      if (activeGiftReview.current?.funding || submitting) return;
      setSendError("");
    } else setStatus("");
    amount.press(key);
  };
  const [feeAnswer, setFeeAnswer] = useState(null);
  const [quoteAttempt, setQuoteAttempt] = useState(0);
  const quoteTo = recipient?.lightning && payout && sats > 0 ? recipient.withdraw : null;
  // What the last quote effect ran for, so a change of the typed amount
  // alone can be told from a new destination, new terms or a Retry.
  const quoted = useRef(null);
  const quotePayee = recipient?.lightning ? recipient.withdraw : null;
  useEffect(() => {
    const previous = quoted.current;
    quoted.current = { payee: quotePayee, payout, quoteAttempt, sats };
    if (!quoteTo) return;
    // Only an amount being typed is waited out: the first quote for a
    // destination, new terms and Retry ask at once.
    const typing = previous && previous.payee === quotePayee && previous.payout === payout && previous.quoteAttempt === quoteAttempt && previous.sats !== sats;
    const abort = new AbortController();
    let current = true;
    const ask = () => {
      wallet.lightning.quote(quoteTo, sats, abort.signal).then(cap => {
        if (!Number.isSafeInteger(cap) || cap < 0 || cap > payout.fee_limit_sats) throw new Error("Invalid routing fee cap");
        if (current) setFeeAnswer({ to: quoteTo, sats, payout, cap, quoteAttempt });
      }).catch(error => {
        if (current) setFeeAnswer({ to: quoteTo, sats, payout, error: uiError(error, "No routing fee quote available"), quoteAttempt });
      });
    };
    const timer = typing ? setTimeout(ask, QUOTE_SETTLE_MS) : null;
    if (!typing) ask();
    return () => { current = false; clearTimeout(timer); abort.abort(); };
  }, [quotePayee, quoteTo, sats, payout, quoteAttempt]);
  const quote = quoteTo && feeAnswer?.to === quoteTo && feeAnswer.sats === sats && feeAnswer.payout === payout && feeAnswer.quoteAttempt === quoteAttempt ? feeAnswer : null;
  const feeCap = quote?.cap;
  const recipientSats = requested == null ? sats - feeCap : sats;
  const maxDebit = recipientSats + feeCap;

  // A terminal read failure goes back to where the payee was chosen, with
  // the reason: the landing, or the list a payee is added from (where other
  // payments are kept, or a request was typed). The payee keeps its address
  // and amount, since the same read may succeed next time (a bridge that
  // could not be reached).
  const failRead = (message, read) => {
    if (read !== reads.current) return false;
    const from = mode === "scan" ? scanFrom.current : mode;
    setReading(false);
    setRecipient(null);
    setRequested(null);
    setStatus("");
    setSendError("");
    setRecipientError(message);
    move(start.withdraw || from === "to" || (from !== "amount" && listed.some((p) => p.i !== at)) ? "to" : "amount");
    return false;
  };

  // Whom a payment of the request `text` (parsed as `parsed`) goes to and
  // can tell, as the wallet decides (`actions.recipient`: `{ payee,
  // attribution }`, read in one wallet turn), put on its recipient once the
  // wallet answers, which may be after the pad shows it: the payment is
  // named for `payee` (`label`), and the Tell switch names `attribution`, so
  // the two never name different contacts. Until it answers the pad offers
  // neither switch and no slide (`deciding`): a late answer could otherwise
  // put a Tell, on by default, in place of an Attach the user turned off.
  // One that fails decides nobody: the payment goes anonymously. An answer is for the exact
  // request asked about: the pad takes it while `read` is still its read and
  // it still holds that request, a listed payment (`id`) while it still
  // holds that request, and never one at the same address alone, which
  // anyone can pair with a mailbox of their own. The answer for the request
  // held replaces any earlier one. `tell` false leaves the switch off, as
  // for a pasted payment.
  // The answer carries the view it was decided under, which must be Send's
  // (`sendView`) for the payment to be made. A read the wallet refuses as
  // changed decides nobody: it replaces Send (`replaced`), and the payment
  // is not made anonymously in whatever wallet is open instead.
  const decide = (text, parsed, { read, id, tell = false }) => {
    const nobody = { payee: null, attribution: null, attachable: false, view: sendView };
    Promise.resolve(actions.recipient?.(text, sendView ?? undefined)).then((answer) => answer ?? nobody, (e) => {
      if (!e?.walletChanged) return nobody;
      setChangedSeen(true);
      return null;
    }).then((decided) => {
      if (!decided) return;
      const named = (shown, shownText) => (shown && shownText === text && shown.address === parsed.address && shown.mailbox === parsed.mailbox
        ? { ...shown, payee: decided.payee ?? null, attachable: decided.attachable === true, view: decided.view ?? null, ...(tell ? { attribution: decided.attribution ?? null } : {}) }
        : shown);
      if (read !== undefined && read === reads.current) {
        const onPad = padText.current;
        setRecipient((shown) => named(shown, onPad));
      }
      if (id !== undefined) setPayments((list) => list.map((p) => (p.id === id ? { ...p, recipient: named(p.recipient, p.address) } : p)));
    });
  };

  // Read what was typed, pasted or scanned: a payment request, a contact's
  // card, a gift link or an X handle. One that reads moves on to the pad
  // (true); one that does not stays on the first step with the reason
  // (false). An X handle instead opens Gift's row on Tip on X with it,
  // and gives the route the tip service read for it once it has said where
  // it goes (`tipTo`'s value, so a caller can tip that very route), false
  // when it could not say, and nothing for a read superseded meanwhile.
  // `within`: the wallet view a handle is read again for (a refused tip's,
  // or one whose new wallet is to be paid), instead of Send's.
  // On a rail's page (`page`, the rail chosen) where the network offers
  // both, a destination of the other rail stops there with a warning and
  // the choice to withdraw on that rail instead, before anything is asked
  // for it: what the page says it takes is what it reads.
  const resolve = async (value, { preserve = false, reuse = false, scanned = false, read = ++reads.current, page = rail, within = null } = {}) => {
    setReused(null);
    setCrossed(null);
    setReading(true);
    setRecipientError("");
    setKeyChanged(null);
    setRequested(null);
    setStatus("");
    setSendError("");
    if (!preserve) {
      if (amount.sats) amount.set(0, true);
      setPayments((list) => list.map((p, i) => i === at ? { ...p, intent: {}, queued: undefined, slid: null, requireUnpaid: false, listed: null, kept: false, pasted: false, shown: null } : p));
    }
    const fail = (message) => failRead(message, read);
    const railed = inActivity && rails.length > 1 ? page : null;
    const cross = (other, message) => {
      if (read !== reads.current) return;
      setCrossed({ rail: other, value, message });
      setWithdrawInput("typing");
      return fail(message);
    };
    // A gift link is swept into this wallet, as when it is opened.
    const gift = giftFromLink(value);
    if (gift) {
      setAddress("");
      setRecipient(null);
      setReading(false);
      onGiftLink(gift, sendView);
      onDone();
      return true;
    }
    // An X handle, `@handle` or a tip link: Gift's row on Tip on X, with
    // the handle in its field and the keypad's amount. Who it names is
    // asked of the tip service, which keeps a registered handle's address
    // in the wallet so the tip pays that one. A tip is made on its own, not
    // among payments kept. Beside it, once, the X account's preview
    // (`profile`, tips.js `lookupProfile`, which never rejects): a handle X
    // says does not exist is shown and not paid; one that could not be
    // checked is shown bare and can be. A registered handle shows the
    // account its address pays, by the name the tip service keeps with the
    // binding, not the handle's live profile (tips.js `tipProfile`).
    const handle = NAMES && !start.withdraw ? handleFromInput(value) ?? tipFromLink(value, location.href) : null;
    if (handle) {
      if (many) return fail("A tip is made on its own");
      setAddress("");
      setRecipient(null);
      showTip(handle);
      const looking = Promise.resolve(NAMES.profile?.(handle)).catch(() => null);
      let view = null;
      try {
        // A tip link opens Send before the stored wallet has opened, and
        // before any read of it has named Send's wallet: the first read
        // names it then.
        await opened;
        if (read !== reads.current) return;
        view = within ?? pinned.current;
        if (!view) {
          view = (await wallet.getHistory(1)).view;
          pinned.current ??= view;
          if (read !== reads.current) return;
        }
        // The route is read for Send's wallet, and paid only by it
        // (`tipView`): if another copy is installed before the tip goes, the
        // tip is refused unpaid (`walletChanged`).
        const found = await NAMES.as(view).resolve(handle);
        if (read !== reads.current) return;
        const live = (await looking) ?? { state: "unavailable", handle };
        if (read !== reads.current) return;
        const profile = tipProfile(found, live);
        const route = { tip: found.handle, registered: found.registered, tipAddress: found.address ?? null, tipView: view, profile };
        setTipTo(route);
        setReading(false);
        return route;
      } catch (e) {
        if (read !== reads.current) return;
        setReading(false);
        if (e?.walletChanged) setChangedSeen(true);
        if (e?.namesCode === "key_changed" && view) setKeyChanged({ handle, view });
        setTipError(namesErrorMessage(e, handle));
        return false;
      }
    }
    const normalized = normalizeScannedPayment(value);
    setAddress(normalized);
    setRecipient(null);
    if (!normalized) return fail(start.withdraw ? payoutPrompt : "Enter a payment request");
    // BOLT11 invoices and Lightning addresses are paid through the payout
    // service, as an ordinary payment to its standing request. An address is resolved
    // to what its service takes now; the Lightning payout service asks it for a fresh
    // invoice of the amount on every attempt.
    const named = wallet.lightning.available ? lightningAddress(normalized) : null;
    if (named || (wallet.lightning.available && isLightningInvoice(normalized))) {
      if (railed === "bitcoin") return cross("lightning", named ? "That is a Lightning address, not a Bitcoin address" : "That is a Lightning invoice, not a Bitcoin address");
      let payee;
      try {
        payee = named ? await wallet.lightning.address(named) : await wallet.lightning.invoice(normalized);
      } catch (e) {
        if (read !== reads.current) return;
        return fail(uiError(e, named ? `Could not reach ${named}` : "Use an unexpired Lightning invoice"));
      }
      if (read !== reads.current) return;
      // An invoice naming its amount fixes it, as a request does. The
      // payout service pays whole sats.
      if (!named && payee.amount_msat != null) {
        if (payee.amount_msat % 1000) return fail("Use a Lightning invoice for whole sats, or one with no amount");
        setRequested(payee.amount_msat / 1000);
        amount.set(payee.amount_msat / 1000);
      }
      // The destination, shown and paid, is the address as entered, never
      // one an answer names.
      setRecipient({ withdraw: named ?? payee.invoice, lightning: named ? { ...payee, address: named } : payee });
      // Details read again replace the slide control, so a slide begun
      // before they arrived cannot confirm details its holder has not seen.
      setConfirmation((value) => value + 1);
      setStatus("");
      setBridge(null);
      setPayout(null);
      setReading(false);
      move("pad");
      wallet.lightning.terms(sendView).then(
        async (terms) => {
          if (read !== reads.current) return;
          // Until the terms arrive a test chain's invoice could be of any
          // test network: it is checked again against the service's.
          if (!named) {
            try {
              const checked = await wallet.lightning.invoice(payee.invoice, terms.network);
              if (read !== reads.current) return;
              setRecipient({ withdraw: checked.invoice, lightning: checked });
            } catch (e) {
              if (read !== reads.current) return;
              return fail(uiError(e, "This Lightning invoice is for another network"));
            }
          }
          // The payment is asked of the wallet that answered, under the
          // view it answered with, and refused if another has been
          // installed since.
          setPayout(terms);
        },
        (e) => {
          if (read !== reads.current) return;
          fail(uiError(e, "Lightning cannot be reached"));
        },
      );
      return true;
    }
    // Bitcoin addresses withdraw through the bridge.
    if (wallet.withdrawals.available && (await wallet.withdrawals.isAddress(normalized).catch(() => false))) {
      if (read !== reads.current) return;
      if (railed === "lightning") return cross("bitcoin", "That is a Bitcoin address, not a Lightning invoice or address");
      // A Bitcoin address already withdrawn to stops here with a warning,
      // before an amount is entered: the wallet refuses it at the slide
      // unless the user asked for it (`reuse`, from Use anyway).
      const used = await wallet.withdrawals.addressUsed(sendView, normalized).catch(() => false);
      if (read !== reads.current) return;
      if (used && !reuse) {
        setReused(normalized);
        return fail(ADDRESS_USED_WARNING);
      }
      setRecipient({ withdraw: normalized, lightning: null, ...(used ? { reuse: true } : {}) });
      setConfirmation((value) => value + 1);
      setStatus("");
      setBridge(null);
      setPayout(null);
      setReading(false);
      move("pad");
      wallet.withdrawals.status(sendView).then(
        async (status) => {
          if (read !== reads.current) return;
          // What the wallet that answered knows of the kept tokens is
          // known here before the next one is chosen: those its withdrawals
          // used, and one an earlier withdrawal reserved and never used.
          // Everything after is asked of it, under the view it answered
          // with, and refused if another has been installed since.
          if (status.gate) await settleWithdrawalTokens(status.view, status.gate).catch(() => {});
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
      return fail(payoutPrompt);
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
      setRecipient({ ...request, scanned });
      // Told by default unless the switch is turned off; a payee read again
      // keeps the switch as it was set.
      if (!preserve) {
        setTell(null);
        setAttach(null);
      }
      setReading(false);
      move("pad");
      decide(normalized, request, { read, tell: true });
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
      // Asked of the bridge the waiting withdrawal was made for: its tokens
      // are of that bridge's gate, which need not be the network's now.
      const status = await wallet.withdrawals.status(sendView, start.unlock?.payment);
      if (read !== reads.current) return;
      if (!status.gate) return onDone();
      await settleWithdrawalTokens(status.view, status.gate).catch(() => {});
      if (read === reads.current) setBridge(status);
    } catch (e) {
      if (read === reads.current) setRecipientError(uiError(e, "The bridge cannot be reached"));
    } finally {
      if (read === reads.current) setReading(false);
    }
  };

  useEffect(() => {
    if (start.address) resolve(start.address, { preserve: true });
    else if (restored) show(restored.at, restored.list);
    // Opened to unlock a waiting withdrawal: the post step at once, for the
    // wallet that answers.
    if (start.unlock) {
      loadUnlock();
    }
  }, []);

  useEffect(() => {
    if (mode !== "to") {
      setSettings(false);
      setTyping(false);
    }
  }, [mode]);
  // The field is focused as it opens.
  useEffect(() => {
    if (typing) typedField.current?.focus({ preventScroll: true });
  }, [typing]);

  // Focus in the tap so iOS brings up the keyboard and its paste menu.
  const openEditor = () => {
    cancelRead();
    flushSync(() => {
      move("to");
      setRecipientError("");
      setSendError("");
      setTyped("");
      setTyping(true);
    });
    typedField.current?.focus({ preventScroll: true });
  };
  // Paste: what the clipboard holds is read as a payee at once, never in a
  // field or another view: an empty or unreadable clipboard, a request that
  // does not read, or a list with entries that do not, says so in the first
  // row of the box it was pasted from. (A withdrawal's destination still
  // opens its field.)
  const paste = async () => {
    cancelRead();
    setRecipientError("");
    setSendError("");
    let text = "";
    let readable = true;
    try { text = (await navigator.clipboard.readText()).trim(); } catch { readable = false; }
    if (!text) {
      if (start.withdraw) return openEditor();
      return setRecipientError(readable ? "Nothing to paste: copy a payment request first" : "Could not read the clipboard");
    }
    submitRequests(text);
  };

  // Check the payee on the pad: false, with the reason shown, when it
  // cannot be paid (`together`: with others on one sigil).
  // A payee read whose payee and attribution the wallet has not decided yet,
  // or decided in a wallet other than Send's (a draft kept from another).
  const undecided = (r) => !!r && !r.withdraw && (!("payee" in r) || !sameView(r.view, sendView));
  const deciding = undecided(recipient) || (many && payments.some((p, i) => i !== at && undecided(p.recipient)));
  // `amountless`: a payee still at ₿ 0 may stay so (another is added or
  // put on the pad meanwhile); the slide waits for every amount.
  const ready = (together = many, { amountless = false } = {}) => {
    if (reading || deciding) {
      shake();
      return false;
    }
    if (recipient?.withdraw && together) {
      setStatus(recipient.lightning ? "A Lightning payment is made on its own" : "A withdrawal is made on its own");
      shake();
      return false;
    }
    if (!recipient) {
      go("to");
      setRecipientError(recipientError || "Enter a payment request");
      return false;
    }
    if (!sats && !amountless) {
      setStatus("Choose an amount");
      shake();
      return false;
    }
    if (recipient.lightning && quoteTo && feeCap == null) {
      setStatus(quote?.error || "Checking routing fee");
      return false;
    }
    if (exceeds(recipient.lightning && feeCap != null ? maxDebit : sats)) {
      setStatus("Not enough balance");
      shake();
      return false;
    }
    if (recipient.withdraw) {
      if (recipient.lightning?.invoice && Number(recipient.lightning.expires_at) <= Date.now() / 1000) {
        failRead("This Lightning invoice has expired. Paste a new one", reads.current);
        return false;
      }
      // The bridge's or the Lightning payout service's limits are checked before any
      // coin is made: a coin outside the service's would only come back, and
      // a coin the bridge will not pay is spent all the same.
      const refusal = recipient.lightning
        ? payout ? lightningRefusal(payout, recipient.lightning, recipientSats, formatBtc) : "Checking Lightning"
        : bridge ? withdrawalRefusal(bridge, sats, formatBtc) : "Checking the bridge";
      if (refusal) {
        setStatus(refusal);
        shake();
        return false;
      }
    }
    return true;
  };

  // Whether payment `p` can carry this wallet's card: a payee the wallet
  // says can take one (`attachable` from `actions.recipient`: no accepted
  // contact, whether or not it can be told yet, and a courier for the card
  // to name), and not the faucet, told by the mailbox its request names (any
  // spelling of it). While the faucet's request is not known yet (its status
  // loading), no payment is offered a card: any could be the faucet's. Only
  // one whose proof goes to a courier: a handoff file the payer hands over
  // carries no card.
  const faucetUnknown = !!faucet && !faucet.mailbox;
  const isFaucet = (p) => p.address === faucet?.request || (!!faucet?.mailbox && p.recipient?.mailbox === faucet.mailbox);
  const attachable = (p) => !!p.recipient && !p.recipient.withdraw && p.recipient.attachable === true && !p.recipient.attribution && !!p.recipient.courier && !faucetUnknown && !isFaucet(p);
  // What the payment tells the wallet: what its switch showed, the user's
  // own choice where it was turned, else the setting as this tab read it
  // (off until read), sent explicitly so that a setting changed in another
  // tab since cannot attach a card the pad showed off; false where no card
  // can go.
  const attachChoice = (p) => (attachable(p) ? p.attach ?? shareCard === true : false);
  // Whether the pad shows its payment's switches as the wallet decided
  // them: on the pad, read and decided. A payment among several carries
  // exactly the disclosure the payer saw: each keeps the terms its pad
  // showed its switches under (`shown`: whom Tell named, a contact's id or
  // null for no Tell, and whether Attach was offered), and counts as seen
  // only while the wallet's decision for it is still those terms. One
  // never shown (a pasted entry slid for without being opened), or whose
  // decision has changed since (another contact told, Attach offered or
  // withdrawn), tells nobody and carries no card, whatever the sharing
  // setting or Tell's default, until its pad is opened again; one seen
  // sends what its switches showed.
  const padShown = mode === "pad" && !!recipient && !reading && !deciding;
  const termsShown = (p) => ({ attribution: p.recipient?.attribution?.contact ?? null, attachable: attachable(p) });
  const seen = (p) => !!p.shown && p.shown.attribution === termsShown(p).attribution && p.shown.attachable === termsShown(p).attachable;
  const told = (p) => seen(p) && !!p.recipient?.attribution && (p.tell ?? true);
  const carries = (p) => seen(p) && attachChoice(p);
  // The terms a slide confirms for payment `p`, as the pad showed them: its
  // request and amount, whom it tells (the contact the Tell switch names,
  // while on) and whether it carries a card (neither, for one whose
  // switches were not shown as they now stand), in Send's wallet
  // (`sendView`), which decided its payee (`undecided` holds the slide
  // for one decided under any other).
  const termsOf = (p) => ({
    id: p.queued, to: p.address, amount: p.amount,
    disclosure: { tell: told(p) ? p.recipient.attribution.contact : null, attach: carries(p) },
    view: sendView, requireUnpaid: p.requireUnpaid === true, listed: p.listed ?? null,
  });
  // Each payment's intent as this slide confirms it, kept on its entry
  // (`slid`) for Retry and a slide again; a payment whose terms are not
  // what its last slide confirmed gets a new one.
  // Null, with the reason shown, where a payment has no wallet read to be
  // made in yet (nothing of the wallet is on screen).
  const slideIntents = (list) => {
    let intents;
    try {
      intents = list.map((p) => intentFor(termsOf(p), p.slid));
    } catch {
      setStatus("The wallet is still opening");
      shake();
      return null;
    }
    setPayments((now) => now.map((p) => {
      const i = list.findIndex((q) => q.id === p.id);
      return i < 0 ? p : { ...p, slid: intents[i] };
    }));
    return intents;
  };

  // The payments with the pad's own taken in.
  const withPad = (kept = false) => payments.map((p, i) => i === at ? {
    ...p, address, amount: sats, recipient, kept, shown: padShown ? termsShown({ address, recipient }) : p.shown ?? null,
    tell: tell ?? (recipient?.attribution ? true : null),
    attach: kept ? attachChoice({ address, recipient, attach }) : attach,
  } : p);

  // What Send leaves behind for next time: the payments as they stand,
  // unless they were sent or none has a payee yet. Kept current after every
  // render, since a Send opened again while this one slides away reads it
  // during its first render, before this one is gone.
  useEffect(() => {
    if (!present || !draft) return;
    const leaving = submitting || queued ? null : { list: withPad(), at };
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
    setRecipientError("");
    setStatus("");
    setSendError("");
    setRequested(null);
    setRecipient(null);
    const payment = list[i];
    setAddress(payment.address);
    setTell(payment.tell ?? null);
    setAttach(payment.attach ?? null);
    amount.set(payment.amount, true);
    move(payment.address ? "pad" : start.withdraw || list.length > 1 ? "to" : "amount");
    setConfirmation((value) => value + 1);
    if (payment.pasted && payment.recipient) {
      setRecipient(payment.recipient);
      setRequested(payment.recipient.amount == null ? null : Number(payment.recipient.amount));
      setReading(false);
      if (undecided(payment.recipient)) decide(payment.address, payment.recipient, { read: reads.current, id: payment.id });
    } else if (payment.address) {
      resolve(payment.address, { preserve: true, scanned: payment.recipient?.scanned });
    } else {
      setReading(false);
    }
  };

  // Whether text is something Send would take on its own: a link, a Glass
  // request, or a withdrawal destination, each by the parser that reads it. Text marked as a request by its scheme counts even when
  // it does not read, so a mistyped one is shown for correction.
  const readsAsRecipient = async (piece) => {
    if (/^(https?:\/\/|(web\+)?scsv:|bitcoin:|lightning:)/i.test(piece)) return true;
    // A gift is recognised by its fragment alone, as the single read does.
    if (giftFromLink(piece)) return true;
    try {
      if ((await wallet.parseRequest(piece))?.address) return true;
    } catch {}
    try {
      if (wallet.lightning.available) {
        if (lightningAddress(piece)) return true;
        // The prefix only chooses the parser. The parser also refuses an
        // invoice that has expired or is for another network, which is an
        // invoice all the same and must stay in view: one it refuses still
        // counts when it is written as an invoice is, which no name is.
        if (isLightningInvoice(piece)) return BOLT11_FORM.test(piece) || !!(await wallet.lightning.invoice(piece));
      }
      return wallet.withdrawals.available && !!(await wallet.withdrawals.isAddress(piece));
    } catch {
      return false;
    }
  };

  // What Paste took from the clipboard: a request, or a list of them.
  const submitRequests = async (text) => {
    const read = ++reads.current;
    // One request to an entry, numbered as pasted.
    const entries = (source) => {
      const { done, draft } = listParts(source);
      return [...done, draft.trim()].filter(Boolean).map((value, n) => ({ value, line: n + 1 }));
    };
    let lines = entries(text);
    // A Bitcoin URI keeps its own commas, unless a piece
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
    if (lines.length < 2) {
      listRead.current = null;
      // The entry itself: a comma or line break after it is no part of it.
      return resolve(lines[0]?.value ?? "", { read });
    }

    listRead.current = read;
    setReading(true);
    setRecipientError("");
    setSendError("");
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
    setReading(false);

    const errors = [];
    for (const row of parsed) {
      if (row.error) errors.push({ entry: row.line, message: row.error });
      else if (seen.has(row.recipient.address)) errors.push({ entry: row.line, message: "Duplicate recipient" });
      else seen.add(row.recipient.address);
    }
    // A list with entries that do not read says which, in its box's first
    // row, and adds none of it.
    if (errors.length) {
      setRecipientError(errors.map(({ entry, message }) => `Entry ${entry}: ${message}`).join(" · "));
      return;
    }

    // A row for each request, the last on the pad.
    const imported = parsed.map(({ address, recipient, amount }) => ({
      ...fresh(), address, recipient, amount, kept: amount > 0, pasted: true,
    }));
    show(existing.length + imported.length - 1, [...existing, ...imported]);
    for (const p of imported) decide(p.address, p.recipient, { id: p.id });
  };

  // +: the payment on the pad is kept, and a new one is begun.
  const addAnother = () => {
    if (!ready(true, { amountless: true })) return;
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
      if (!ready(true, { amountless: true })) return;
      show(i, withPad(true));
      return;
    }
    if (i === at) return show(i, withPad());
    // The active draft has not passed ready(true). A failed read cannot
    // promote a link, withdrawal or incomplete request into kept payments.
    const list = withPad().filter((_, j) => j !== at);
    show(i > at ? i - 1 : i, list);
  };

  // Cancel (Withdraw's ×, and Back under the pad): every payment kept is
  // dropped, and Send asks who to pay again.
  const abort = () => show(0, [fresh()]);

  // Remove: the payment listed is dropped; the pad's own gives way to the
  // next, or, the last one gone, to the landing.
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

  // Onboard, on the landing: the pad with a gift link as its payee, alone,
  // from ₿ 0.
  const openGift = () => {
    if (!present || replaced || activeGiftReview.current) return;
    cancelRead();
    setRecipientError("");
    setSendError("");
    amount.set(0, true);
    const review = { amount: 0 };
    activeGiftReview.current = review;
    setGiftReview(review);
  };

  // Tip on X, on the landing: its list of handles, its field empty; Back
  // under it goes back to the landing. A handle picked there is read
  // (`resolve`) and its pad opened, from ₿ 0, over the list.
  const openTipPick = () => {
    if (!present || replaced) return;
    setTipQuery("");
    setTipPick(true);
  };
  const closeTipPick = () => {
    restoreGiftFocus.current = "tip";
    setTipPick(false);
  };

  // A drag that ends after Cancel, an amount edit, or leaving Send cannot
  // confirm. Claim the review synchronously so funding starts once.
  const makeGift = () => {
    if (!present || replaced || !giftReview?.amount || giftKind !== "link" || giftFunding || activeGiftReview.current !== giftReview) return false;
    if (!sendView || exceeds(giftReview.amount)) {
      setSendError(sendView ? "Not enough balance" : "The wallet is still opening");
      return false;
    }
    const funding = { ...giftReview, funding: true };
    activeGiftReview.current = funding;
    setGiftReview(funding);
    setSendError("");
    const finish = () => {
      if (activeGiftReview.current !== funding) return false;
      cancelGift();
      amount.set(0);
      return true;
    };
    onGift(funding.amount, sendView).then(
      (link) => {
        if (!finish()) return;
        setGift({ link, amount: funding.amount });
      },
      () => {
        if (!finish()) return;
        // A refused response can follow submission. The wallet keeps the
        // attempt in Activity so the payer can check it before trying again.
        setSendError("Could not confirm gift funding. Check Activity before trying again.");
      },
    );
    return true;
  };

  // Tip on X's pad, opened by an X handle (`resolve`): for that handle, not
  // checked yet.
  const showTip = (handle) => {
    if (!activeGiftReview.current) {
      const review = { amount: sats };
      activeGiftReview.current = review;
      setGiftReview(review);
    }
    setGiftKind("tip");
    setTipTyped(handle);
    setTipTo(null);
    setTipError("");
    setKeyChanged(null);
    move("amount");
  };

  // Try again, where a check failed: the handle is read again and its route
  // shown, which sends nothing by itself; the slide then tips the route
  // shown, for the keypad's amount as it is then.
  const checkTip = (handle) => {
    if (!handle || submitting || replaced) return;
    resolve(`@${handle}`, { preserve: true });
  };

  // A tip of `amount` to `route`, as the tip service read it. The route
  // shown is the route paid: the wallet refuses the tip if the handle
  // resolves elsewhere by the time it goes. It is paid in the wallet whose
  // view the route was read under (`tipView`). A handle X says has no
  // account is never tipped.
  const tipRoute = (route, amount) => {
    if (!present || submitting || replaced || giftKind !== "tip" || !route || route.profile?.state === "missing") return false;
    if (!amount || exceeds(amount)) {
      setSendError(!amount ? "Choose an amount" : "Not enough balance");
      shake();
      return false;
    }
    // Its profile goes with it, kept for the suggestions and Activity once
    // the wallet has made the payment (`sendTip`).
    const keep = route.profile?.state === "found" || (route.profile?.state === "registered" && route.profile.name) ? { profile: route.profile } : {};
    return dispatch({ tip: { handle: route.tip, amount, registered: route.registered, address: route.registered ? route.tipAddress : null, view: route.tipView, ...keep } });
  };
  // A refusal can retire queue rows (`removedQueued`, by queue id), or find
  // payments sent already (`sentPayments`, by entry id), while this pad is
  // still open. These survivors already passed the confirmation checks;
  // preserve their amounts and the current pad when its selected payment
  // survives.
  const removeQueuedPayments = (removedQueued, sentPayments) => {
    if (!removedQueued?.length && !sentPayments?.length) return;
    const removed = new Set(removedQueued);
    const sent = new Set(sentPayments);
    const previous = { list: withPad(), at };
    const saved = filterSendDraft(previous, (p) => !removed.has(p.queued) && !sent.has(p.id));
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
      setTell(next.tell ?? null);
      setAttach(next.attach ?? null);
      setRequested(next.recipient?.amount ? Number(next.recipient.amount) : null);
      amount.set(next.amount);
      // A survivor kept before the wallet decided for it is decided now.
      if (next.recipient && !next.recipient.withdraw && !("payee" in next.recipient)) decide(next.address, next.recipient, { read: reads.current, id: next.id, tell: !next.pasted });
    }
    move(next.address ? "pad" : start.withdraw || list.length > 1 ? "to" : "amount");
  };

  // Whom a payment tells, or whether a card can go, changed since the slide
  // (the wallet refused it, unmade): every payee is decided again, and
  // until each is no slide is offered, for one payment or a batch, so the
  // next slide confirms the terms as they are now.
  const undecide = ({ payee: _payee, attribution: _attribution, attachable: _attachable, view: _view, ...rest }) => rest;
  const decideAgain = () => {
    if (recipient && !recipient.withdraw) {
      setRecipient((shown) => (shown === recipient ? undecide(shown) : shown));
      decide(padText.current, recipient, { read: reads.current, tell: !payments[at].pasted });
    }
    const listed = payments.filter((p, i) => i !== at && p.recipient && !p.recipient.withdraw);
    setPayments((list) => list.map((p) => (listed.some((o) => o.id === p.id && o.recipient === p.recipient) ? { ...p, recipient: undecide(p.recipient) } : p)));
    for (const p of listed) decide(p.address, p.recipient, { id: p.id, tell: !p.pasted });
  };

  const dispatch = (payment) => {
    const current = { closed: false };
    attempt.current = current;
    setSendError("");
    const reject = (failure) => {
      if (current.closed || attempt.current !== current) return;
      current.closed = true;
      const { reason, removedQueued, sentPayments, scriptReused, queue, disclosureChanged, paymentInterrupted } = typeof failure === "string" ? { reason: failure } : failure ?? {};
      // Refused, once, over an earlier payment cut short after it signed:
      // nothing was made now, but another slide would not be refused again
      // and could pay twice. Send closes, as after a handoff, and Activity's
      // banner says to check the earlier one first.
      if (paymentInterrupted) {
        onDone();
        return;
      }
      removeQueuedPayments(removedQueued, sentPayments);
      setSubmitting(false);
      // The wallet refused a Bitcoin address as already withdrawn to, which
      // Send had not found it to be when it was entered (another tab has
      // withdrawn to it since). Read again, it stops on the first step with
      // the warning and its two choices; sliding again would only be
      // refused again.
      if (scriptReused && payment.withdraw) {
        resolve(payment.withdraw.to);
        return;
      }
      if (disclosureChanged) decideAgain();
      // A tip refused because its handle resolves elsewhere now: the
      // handle is checked again, amount kept, and Tip on X shows where the
      // tip goes now, under the alert. Nothing is sent to it until it is
      // slid for again: the user confirms the route as it is now. A check
      // that fails (a wallet changed since its address was kept) says why
      // in the row. It is read for the wallet the tip was confirmed in, so
      // it is refused if another is installed since.
      if (payment.tip && failure?.routeChanged) resolve(`@${payment.tip.handle}`, { preserve: true, within: payment.tip.view });
      setSendError(reason || "Could not send payment");
      setQueueOffer(queue ? { error: reason, run: queue } : null);
      setConfirmation((value) => value + 1);
    };
    const result = onSend(payment, reject);
    if (result?.accepted !== true) {
      reject({ ...result, reason: result?.reason || "Payment was not started" });
      return false;
    }
    if (current.closed) return false;
    setSubmitting(true);
    return true;
  };

  // A handle whose wallet changed since this wallet kept its address
  // (`keyChanged`): its kept address is forgotten, for the wallet that read
  // it, and the handle checked again, its new route shown for the slide:
  // the user asked to pay the new wallet. Unless the check is cancelled or
  // superseded meanwhile (the handle edited, or Tip on X closed). Refused if another wallet is installed: the check again then
  // fails as any check does.
  const payNewWallet = () => {
    if (!present || submitting || replaced) return;
    const { handle, view } = keyChanged;
    const read = ++reads.current;
    setKeyChanged(null);
    setReading(true);
    setSendError("");
    NAMES.as(view).forget(handle).catch(() => {}).then(() => {
      if (read === reads.current) resolve(`@${handle}`, { preserve: true, read, within: view });
    });
  };

  // Closes Gift's row, back to the landing, cancelling a read it waits on,
  // so a tip entered and not yet sent never goes.
  const closeGift = () => {
    restoreGiftFocus.current = giftKind;
    if (reading) cancelRead();
    cancelGift();
    amount.set(0, true);
    setRecipientError("");
    setSendError("");
  };

  // Under the warning for a Bitcoin address withdrawn to before: take a
  // new one, or go on to the amount with this one all the same.
  const reuseChoice = reused && recipientError === ADDRESS_USED_WARNING && (
    <div className="flex flex-wrap items-center gap-2 pt-2">
      <PressDepth
        onClick={() => {
          setReused(null);
          setRecipientError("");
          setAddress("");
          setTyped("");
        }}
      >
        Use a new address
      </PressDepth>
      <TextAction
        icon={CHECK_ICON}
        onClick={() => {
          setTyping(false);
          resolve(reused, { reuse: true });
        }}
      >
        Use anyway
      </TextAction>
    </div>
  );

  // Beside the warning for a destination of the other rail: withdraw on
  // that rail, reading the same destination again there.
  const crossChoice = crossed && recipientError === crossed.message && (
    <PressDepth
      onClick={() => {
        setRail(crossed.rail);
        setTyping(false);
        resolve(crossed.value, { page: crossed.rail });
      }}
    >
      {`Withdraw to ${RAILS[crossed.rail].name}`}
    </PressDepth>
  );

  const withdrawal = () => ({ withdraw: { to: recipient.withdraw, amount: sats, gate: bridge.gate ?? null, owner: bridge.owner, view: bridge.view, ...(recipient.reuse ? { reuse: true } : {}) } });
  // Lightning is paid to the Lightning payout service, under the view its
  // terms were answered with: the address, or the canonical invoice.
  // A Lightning address goes with its payment details as shown here, and is
  // paid only while it gives the same.
  const lightningPayment = () => ({ lightning: { to: recipient.withdraw, amount: recipientSats, ...(requested == null && feeCap ? { budget: sats } : {}), feeCap, view: payout.view, ...(recipient.lightning?.address ? { metadata: recipient.lightning.metadata } : {}) } });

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

  // A released pointer or keyboard hold belongs to the terms it began on.
  // Include every payee because their disclosure decisions resolve independently.
  const slideTerms = JSON.stringify([confirmation, mode, feeCap, ...standing.map(p => [
    p.address, p.amount, p.recipient?.attribution?.contact, told(p), carries(p),
  ])]);
  const slide = useMemo(() => ({}), [slideTerms]);
  control.current = slide;
  const confirm = () => {
    if (submitting || replaced) return false;
    // Called by a control since replaced: its payee and amount are stale.
    if (control.current !== slide) return false;
    if (!ready()) return false;
    if (!many) {
      if (recipient.lightning) return dispatch(lightningPayment());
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
      // The pad slid for is the one shown: ready() found it decided.
      const entry = { ...payments[at], address, amount: sats, recipient, tell, attach, shown: termsShown({ address, recipient }) };
      const [reviewed] = slideIntents([entry]) ?? [];
      if (!reviewed) return false;
      return dispatch({ address, amount: sats, queued: entry.queued, intent: entry.intent, tell: !!recipient.attribution && (tell ?? true), attach: attachChoice(entry), choices: { tell, attach }, reviewed });
    }
    const batch = withPad(true);
    if (batch.some((p) => !p.kept || !p.amount || !p.recipient?.address || p.recipient.withdraw)) {
      setStatus(batch.some((p) => !p.amount) ? "Choose an amount for each payment" : "Check each payment before sending");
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
    const intents = slideIntents(batch);
    if (!intents) return false;
    return dispatch({ batch: batch.map((p, i) => ({ ...p, tell: seen(p) ? p.tell : false, attach: carries(p), reviewed: intents[i] })) });
  };

  // A listed payment's name: the contact the wallet decides it goes to
  // (`payee`), else a name given its mailbox (the Faucet's too), else the
  // address it pays.
  const label = (p) => {
    if (p.recipient?.withdraw) return `${p.recipient.lightning ? "Lightning" : "Bitcoin"} · ${p.recipient.lightning?.address ?? shortAddress(p.recipient.withdraw)}`;
    const to = p.recipient?.address;
    const mailbox = p.recipient?.mailbox;
    return p.recipient?.payee?.name || (mailbox && nameAtMailbox(mailbox)) || shortAddress(to || p.address);
  };

  // What a withdrawal or a Lightning payment can be for, as the bridge or
  // the Lightning payout service says. It is made on its own, so the bridge
  // and the Lightning payout service are the pad's.
  const details = (p) => {
    const request = p.recipient;
    if (request?.lightning) {
      if (!payout) return "Checking Lightning";
      if (request.lightning.address) {
        const { min, max } = lightningAddressRange(payout, request.lightning);
        return `${formatBtc(min)} to ${formatBtc(max)}`;
      }
      return "Choose a total including routing fee";
    }
    if (request?.withdraw) {
      return bridge
        ? `${formatBtc(bridge.min_value)}${bridge.max_value != null ? ` to ${formatBtc(bridge.max_value)}` : " or more"}, less the network fee`
        : "Checking the bridge";
    }
    return "";
  };

  // A Bitcoin withdrawal's estimated network fee and what the address then
  // receives, for the amount on the pad; "" where the bridge names no fee.
  const onchainFee = onchainTo ? withdrawalFee(bridge, onchainType, sats, formatBtc) : "";

  // A withdrawal is made on its own: nothing to add beside it.
  const withdrawing =!!(start.withdraw || recipient?.withdraw);

  // A withdrawal's address or invoice: in Activity under the scan tile,
  // elsewhere in a box under the tools.
  const typedForm = (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        setTyping(false);
        if (!typed.trim()) setRecipientError(payoutPrompt);
        else resolve(typed.trim());
      }}
      className="flex flex-col gap-2"
    >
      {!inActivity && recipientError && <p role="alert" className="text-[12px] text-red-600 dark:text-red-400">{recipientError}</p>}
      {inActivity ? (
        <label className="flex flex-col gap-2 text-sm font-semibold">
          {RAILS[rail]?.field ?? "Address or invoice"}
          <textarea
            ref={typedField}
            rows={2}
            placeholder="Type or paste here"
            value={typed}
            onChange={event => { cancelRead(); setTyped(event.target.value); setRecipientError(""); }}
            onKeyDown={event => {
              if (event.key === "Enter" && !event.nativeEvent.isComposing) {
                event.preventDefault();
                event.currentTarget.form.requestSubmit();
              }
            }}
            autoCapitalize="none" autoComplete="off" spellCheck={false}
            className="w-full resize-none rounded-[10px] border border-current bg-transparent px-3 py-2 text-base font-normal leading-5"
          />
        </label>
      ) : (
        <FloatingLabelInput label="Address, invoice or name@domain" value={typed} onChange={(value) => { setTyped(value); setRecipientError(""); }} inputRef={typedField} autoComplete="off" hintRow={false} />
      )}
      {inActivity ? (
        <div className="flex items-center justify-between gap-2">
          {/* The clipboard's text is read as Done would read it; where the
              browser does not hand it over, the field is focused for the
              system's own paste. */}
          <PressDepth disabled={reading} onClick={async () => {
            typedField.current?.focus({ preventScroll: true });
            let text = "";
            try { text = (await navigator.clipboard.readText()).trim(); } catch {}
            if (!text) return;
            setTyped(text);
            resolve(text);
          }}>
            <Icon path={PASTE_ICON} className="size-[20px]" />
            Paste
          </PressDepth>
          {reading && <span role="status" className="text-[12px]">Reading…</span>}
          <PressDepth type="submit" disabled={reading || !typed.trim()}>Done</PressDepth>
        </div>
      ) : (
        <PressDepth type="submit" wrapperClassName="self-end">
          Done
        </PressDepth>
      )}
    </form>
  );

  const sharingControls = (
    <>
      {!deciding && recipient?.attribution && (
        // A long name is cut short, so the switch stays on one line.
        <Switch fit on={tell ?? true} onClick={() => setTell(!(tell ?? true))} label={`Tell ${recipient.attribution.name} it was me`}>
          <span className="flex min-w-0 gap-1 whitespace-nowrap">
            <span className="shrink-0">Tell</span>
            <span className="truncate">{recipient.attribution.name}</span>
            <span className="shrink-0">it was me</span>
          </span>
        </Switch>
      )}
      {!deciding && attachable({ address, recipient }) && (
        <Switch fit on={attach ?? shareCard === true} onClick={() => setAttach(!(attach ?? shareCard === true))} label="Attach my contact card">
          <span className="truncate">Attach my contact card</span>
        </Switch>
      )}
    </>
  );
  const paymentTotal = recipient?.lightning ? (
    <div className="px-2 py-1 text-[13px]" aria-live="polite">
      {feeCap != null && recipientSats > 0 ? (
        <><dl className="grid grid-cols-[1fr_auto] gap-x-3">
          <dt>Recipient gets</dt><dd className="text-right">{formatBtc(recipientSats)}</dd>
          <dt>Routing fee cap</dt><dd className="text-right">{formatBtc(feeCap)}</dd>
          <dt className="font-semibold">Max debit</dt><dd className="text-right font-semibold">{formatBtc(maxDebit)}</dd>
        </dl>{exceeds(maxDebit) && <p>Max debit exceeds your balance</p>}</>
      ) : quote?.error ? (
        <button type="button" onClick={() => setQuoteAttempt(n => n + 1)}>{quote.error} · Retry</button>
      ) : sats > 0 ? (feeCap != null ? "Amount must cover the routing fee" : "Checking routing fee…") : "Enter an amount to estimate the fee"}
    </div>
  ) : null;
  // A payment at ₿ 0 (the one on the pad first): nothing to slide for until
  // it has an amount. Withdraw keeps its own refusal at the slide.
  // Everyone still at ₿ 0, the pad's payee by what the pad holds.
  const unpriced = !start.withdraw && mode === "pad" ? listed.filter((p) => !(p.i === at ? sats : p.amount)).map(label) : [];

  // A refusal Queue answers, on the pad: it stays in a box over the
  // payments box, and is the first row of their extended view, with Queue
  // it beside it.
  const queueable = mode === "pad" && !!sendError && queueOffer?.error === sendError;
  // What a read or a refusal says, in the slide's label on the pad and
  // Gift's: it fades in over the label, stays a moment (`sayFor`) and is
  // gone, nothing above it moving. Not where a choice goes with it, which
  // keeps a box: a refusal Queue answers, Tip on X's (over Gift's payments
  // box, as its checks' choices go with them); nor where there is no slide, the landing and
  // the contacts, which say it in their box's first row; nor in Activity,
  // where Withdraw says it on its pages.
  const saidIn = mode === "scan" ? scanFrom.current : mode;
  const said = !inActivity && (saidIn === "pad" || (saidIn === "amount" && giftReview && giftKind !== "tip")) && !queueable
    ? recipientError || sendError
    : "";
  useEffect(() => {
    if (!said) return;
    const gone = setTimeout(() => {
      setRecipientError("");
      setSendError("");
    }, sayFor(said));
    return () => clearTimeout(gone);
  }, [said]);
  // While a payee is read the slide says so, for as long as it is read.
  const slideMessage = inActivity ? null : said ? { key: said, text: sentence(said), error: true } : reading && !giftReview ? READING_MESSAGE : null;

  const sendSlider = (
    <SlideToConfirm
      key={slideTerms}
      // Nothing to slide for while the payee is being read, while the
      // wallet decides whom it can tell, or while a payment is at ₿ 0.
      disabled={replaced || reading || deciding || unpriced.length > 0 || Boolean(quoteTo && (feeCap == null || recipientSats <= 0 || exceeds(maxDebit)))}
      onConfirm={confirm}
      label={replaced ? "This wallet was replaced" : unpriced.length ? `Enter an amount for ${unpriced.join(", ")}` : many ? `Slide to send ${payments.length} payments` : recipient?.lightning ? "Slide to pay" : recipient?.withdraw ? "Slide to withdraw" : "Slide to send"}
      confirmedLabel="Sending"
      message={slideMessage}
    />
  );
  // A refusal of the payment on the pad, with Queue it where Queue answers it.
  const refusal = mode === "pad" && sendError
    ? {
        key: sendError,
        text: sentence(sendError),
        error: true,
        action: queueOffer?.error === sendError ? { label: "Queue it", onClick: () => { queueOffer.run(); setQueued(true); onDone(); } } : null,
        onDismiss: () => setSendError(""),
      }
    : null;
  const paymentError = <CardMessage message={refusal} />;

  // What a read or a refusal says, as the first row of the contacts, of
  // Tip on X's boxes and of the landing's latest sends, there with a used
  // Bitcoin address's warning's two choices under it.
  const chosen = recipientError || sendError;
  const choiceMessage = chosen
    ? { key: chosen, text: sentence(chosen), error: true, onDismiss: () => { setRecipientError(""); setSendError(""); } }
    : reading && !giftReview ? READING_MESSAGE : null;
  const choiceRows = (
    <>
      <CardMessage message={choiceMessage} />
      {reuseChoice && <div className="shrink-0 border-b border-black px-3.5 pb-3 dark:border-white">{reuseChoice}</div>}
    </>
  );

  const rowButton = "flex select-none items-center gap-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:focus-visible:bg-white/10 dark:active:bg-white/10";
  const tapStyle = { touchAction: "manipulation", WebkitTapHighlightColor: "transparent" };
  // An amount paid, as Activity's right column has it: red, the fiat value
  // under it.
  const paidAmount = (value, size = "text-[14px]") => (
    <span className="flex shrink-0 flex-col items-end tabular-nums">
      <span className={`${size} text-red-600 dark:text-[#f44336]`}>-{formatBtc(value)}</span>
      <span className="text-[12px] font-normal">{formatUsd(value, price)}</span>
    </span>
  );
  // The payments over the whole card (the extended view), a row for each:
  // its name and amount, and its Remove at the end. The one on the pad is
  // bold, with its Tell or Attach switch under it where one applies; a tap
  // on another puts that one on the pad. At the foot, + adds a payee (none
  // beside a withdrawal), the Total beside it.
  const payees = (
    <div data-payees className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-[12px] border border-black dark:border-white">
      <CardMessage message={queueable ? refusal : null} />
      <ul className="no-scrollbar min-h-0 flex-1 overflow-y-auto" inert={submitting || undefined}>
        {listed.map((p) => {
          const onPad = p.i === at;
          return (
            <li key={p.id} ref={onPad ? padRow : undefined} className="border-b border-black dark:border-white">
              <div className="flex items-center gap-1 pl-3.5 pr-1">
                <button type="button" onClick={() => pick(p.i)} aria-label={`Payment to ${label(p)}`} aria-current={onPad ? "true" : undefined}
                  className={`${rowButton} min-h-[50px] min-w-0 flex-1 py-1.5 ${onPad ? "font-bold" : "font-medium"}`} style={tapStyle}>
                  <span className="min-w-0 flex-1 truncate text-[14px]">{label(p)}</span>
                  {paidAmount(onPad ? sats : p.amount)}
                </button>
                <button type="button" onClick={() => drop(p.i)} aria-label={`Remove the payment to ${label(p)}`}
                  className={`${rowButton} h-11 w-10 shrink-0 justify-center`} style={tapStyle}>
                  <Icon path={DELETE_ICON} className="size-[18px]" />
                </button>
              </div>
              {onPad && !deciding && (recipient?.attribution || attachable({ address, recipient })) && (
                <div className="flex min-h-8 items-center px-3.5 pb-2">{sharingControls}</div>
              )}
            </li>
          );
        })}
      </ul>
      {!withdrawing && (
        <div className="flex h-11 shrink-0 items-stretch border-t-[1.5px] border-black dark:border-white" inert={submitting || undefined}>
          <button type="button" onClick={addAnother} aria-label="Add another payee"
            className={`${rowButton} w-11 shrink-0 justify-center border-r border-black dark:border-white`} style={tapStyle}>
            <Icon path={ADD_ICON} className="size-[22px]" />
          </button>
          <div className="flex min-w-0 flex-1 items-center gap-3 px-3.5">
            <span className="flex min-w-0 flex-1 flex-col">
              <span className="text-[10.5px] font-bold uppercase leading-tight tracking-[0.1em]">Total</span>
              <span className="text-[11.5px] font-medium leading-tight">{payments.length === 1 ? "1 payment" : `${payments.length} payments`}</span>
            </span>
            {paidAmount(sats + others, "text-[15px] font-bold")}
          </div>
        </div>
      )}
    </div>
  );

  // Gift's extended view: its payee box holds the gift link (or the tip)
  // alone, its amount and a bin that drops it, back to the landing; no +
  // beside it.
  const giftPayee = (
    <div data-payees className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-[12px] border border-black dark:border-white">
      {giftKind === "tip" && choiceRows}
      <div className="flex shrink-0 items-center gap-1 border-b border-black pl-3.5 pr-1 dark:border-white">
        <span className="flex min-h-[50px] min-w-0 flex-1 items-center gap-3 py-1.5 font-bold">
          <span className="min-w-0 flex-1 truncate text-[14px]">{giftKind === "tip" ? "Tip on X" : "Gift link"}</span>
          {paidAmount(sats)}
        </span>
        <button type="button" onClick={closeGift} disabled={giftFunding || submitting} aria-label="Close gift"
          className={`${rowButton} h-11 w-10 shrink-0 justify-center disabled:opacity-40`} style={tapStyle}>
          <Icon path={DELETE_ICON} className="size-[18px]" />
        </button>
      </div>
    </div>
  );

  // A latest send's row: whom it paid and when, and its amount as Activity's
  // right column has it (a gift's with no sign). A tap on a payment opens
  // Send again for it (`onPayAgain`): that contact, at its card as it is
  // now, and that amount on the pad; on a gift its code over the whole
  // screen.
  const latestRow = (row) => (
    <li key={row.id} className="border-b border-black last:border-b-0 dark:border-white">
      <button type="button" onClick={() => (row.gift ? setGiftShown({ link: giftUrl(row.gift.secret), amount: row.amount, created: row.created }) : onPayAgain(row))}
        aria-label={row.gift ? `Show the gift of ${formatBtc(row.amount)}` : `Pay ${row.name} ${formatBtc(row.amount)} again`}
        className={`${rowButton} w-full justify-between px-3.5 py-2`} style={tapStyle}>
        <span className="flex min-w-0 flex-col">
          <span className="truncate text-[14px] font-medium">{row.name}</span>
          {row.created && <span className="truncate text-[12px]">{timeAgo(row.created)}</span>}
        </span>
        {row.gift ? (
          <span className="flex shrink-0 flex-col items-end tabular-nums">
            <span className="text-[14px]">{formatBtc(row.amount)}</span>
            <span className="text-[12px] font-normal">{formatUsd(row.amount, price)}</span>
          </span>
        ) : paidAmount(row.amount)}
      </button>
    </li>
  );
  const latestRows = <ul className="no-scrollbar min-h-0 flex-1 overflow-y-auto">{recent.map(latestRow)}</ul>;

  // The landing: Onboard, Paste and Scan in a row, Contact and, where the
  // network has a tip service, Tip on X in a row under them (Contact alone
  // across it without one), each its icon beside its label as Request's
  // buttons (all drop their icons on a narrow phone, as the three must to
  // keep their labels on one line); under them the
  // latest sends, newest first, as many as fit; their heading, as Request's
  // open requests, opens them over the whole card (`latestOpen`). What a
  // read or a refusal there says is the box's first row.
  const landing = (
    <>
      <div className="flex shrink-0 flex-col gap-2">
        <div className="grid grid-cols-3 gap-2">
          <div ref={giftButton} className="contents">
            <PressDepth onClick={() => openGift()} disabled={replaced} aria-label="Onboard: a cash link anyone can redeem" wrapperClassName="w-full" className={TILE_ROW3}>
              <Icon path={ONBOARD_ICON} className={ROW3_ICON} />
              Onboard
            </PressDepth>
          </div>
          <PressDepth onClick={paste} wrapperClassName="w-full" className={TILE_ROW3}>
            <Icon path={PASTE_ICON} className={ROW3_ICON} />
            Paste
          </PressDepth>
          <PressDepth onClick={() => go("scan")} wrapperClassName="w-full" className={TILE_ROW3}>
            <Icon path={SCAN_ICON} className={ROW3_ICON} />
            Scan
          </PressDepth>
        </div>
        <div className={`grid gap-2 ${NAMES ? "grid-cols-2" : "grid-cols-1"}`}>
          <PressDepth onClick={() => go("to")} aria-label="Pay a contact" wrapperClassName="w-full" className={TILE_BUTTON}>
            <Icon path={PERSON_ICON} className={ROW3_ICON} />
            Contact
          </PressDepth>
          {NAMES && (
            <div ref={tipButton} className="contents">
              <PressDepth onClick={openTipPick} disabled={replaced} aria-label="Tip on X" wrapperClassName="w-full" className={TILE_BUTTON}>
                <XLogo className="size-[18px] shrink-0 max-[359px]:hidden" />
                Tip on X
              </PressDepth>
            </div>
          )}
        </div>
      </div>
      <div data-latest className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-[12px] border border-black dark:border-white">
        {choiceRows}
        {recent.length ? (
          <>
            <button type="button" onClick={() => setLatestOpen(true)}
              className={`${rowButton} h-10 shrink-0 justify-between border-b border-black px-3.5 dark:border-white`} style={tapStyle}>
              <span className="truncate text-[14px] font-semibold">Recently Sent</span>
              {/* The box opens upward over the card: chevrons up. */}
              <Icon path={EXPAND_ICON} className="size-[20px] shrink-0 rotate-180" />
            </button>
            {latestRows}
          </>
        ) : (
          // Nothing sent yet: what the four buttons are for, in the box's middle.
          <p className="m-auto max-w-[260px] px-4 text-center text-[14px] leading-relaxed">
            Select a contact, scan a QR code, paste a payment request or create a cash link that anyone can redeem using the onboard button.
          </p>
        )}
      </div>
    </>
  );

  // The pad, as Request's: in the top section whom it pays (a gift: Gift
  // link or Tip on X), the amount, large and centred, and under it its
  // other currency and, for a payment, the balance left after them all; in
  // the pane the payments box, which reads their Total (Gift's: its kind
  // and amount) and opens the extended view, the ₿/$ toggle beside it, and
  // the keys. The keys are hidden while the payee on the pad is read or its
  // request fixes the amount; on Gift's a read leaves them.
  const padKeys = requested === null && (!reading || mode === "amount");
  // A request can fix an amount past the balance, which the keys cannot.
  const left = mode !== "pad" || balance === null ? "" : balance < sats + others ? "Not enough balance" : `${formatBtc(balance - sats - others)} left after`;
  const payeeLine = mode === "pad" ? `To ${label(standing[at])}` : giftKind === "tip" ? `Tip to @${tipTo ? shownHandle(tipTo) : tipTyped}` : "Gift link";
  const boxText = mode === "pad"
    ? `${payments.length === 1 ? "1 payment" : `${payments.length} payments`} · ${formatBtc(sats + others)}`
    : `${giftKind === "tip" ? "Tip on X" : "Gift link"} · ${formatBtc(sats)}`;
  // Kept clear of the corners, as Request's: it shrinks rather than run wide.
  const figure = useFit(44, (el) => el.parentElement.parentElement, 84);
  const padTop = (
    <Slide key="pad" dir={side} className="absolute inset-0">
      <section className="flex h-full flex-col items-center justify-center gap-1">
        <div className="flex h-4 max-w-full items-center px-4 text-[14px]">
          <span className="truncate">{payeeLine}</span>
        </div>
        <div ref={amount.scope} className="tabular-nums">
          <div ref={figure} className="inline-flex whitespace-nowrap text-[44px] font-semibold leading-none tracking-tight">
            <Swap id={amount.inUsd ? "usd" : "btc"}>
              <Typed text={amount.inUsd ? formatDollarInput(amount.amountStr) : formatBtc(sats)} />
            </Swap>
          </div>
        </div>
        <div className="flex h-5 max-w-full items-center px-4 text-[14px]">
          <span className="truncate">
            {status ? <Notice>{status}</Notice> : amount.hit ? <Notice>Not enough balance</Notice> : [amount.inUsd ? formatBtc(sats) : formatUsd(sats, price), left].filter(Boolean).join(" · ")}
          </span>
        </div>
      </section>
    </Slide>
  );
  // What goes with a choice keeps a box: over the payments box, or as the
  // extended view's first row (a refusal Queue answers; Tip on X's).
  const boxMessage = mode === "pad" ? (queueable ? refusal : null) : giftKind === "tip" ? choiceMessage : null;
  const padPane = (
    // Down to the box over the keys at their smallest; under that the pane scrolls.
    <div className="mt-auto flex min-h-[184px] flex-col gap-2" inert={submitting || undefined}>
      {boxMessage && (
        <div className="shrink-0 overflow-hidden rounded-[12px] border border-black dark:border-white">
          {/* Its row's own line under it is hidden under the box's. */}
          <div className="-mb-px"><CardMessage message={boxMessage} /></div>
        </div>
      )}
      <div className="flex shrink-0 items-center gap-2">
        <PressDepth depth={0} onClick={() => setQueueOpen(true)} wrapperClassName="min-w-0 flex-1" className="h-10! w-full justify-between! gap-2! pl-3! pr-2! text-[14px]! font-semibold!">
          <span data-payments-box className="truncate">{boxText}</span>
          {/* The payees open upward over the card: chevrons up. */}
          <Icon path={EXPAND_ICON} className="size-[20px] shrink-0 rotate-180" />
        </PressDepth>
        {price ? <CurrencyToggle amount={amount} className="shrink-0" /> : null}
      </div>
      {padKeys && <Keypad onPress={pressAmount} decimal={amount.inUsd} />}
    </div>
  );

  // The settings' gear shows on the landing alone: not in the contacts or
  // the latest sends, nor once a payee, a scan, a paste or a gift is in.
  // Close under them goes back to it.
  const gear = mode === "amount" && !giftReview && !giftShown && !tipPick && !latestOpen && !reading && !start.withdraw && !settings;
  const back = () => (listed.length ? pick(listed[listed.length - 1].i) : go("amount"));
  useFrameToggles(onToggles, { settingsOn: settings, gear }, () => setSettings(true));
  const recipientTools = start.withdraw && (
    <div className="shrink-0 pb-2">
      {!typing && (
        <div className="flex items-center justify-between">
          <TextAction icon={EDIT_ICON} onClick={openEditor}>Enter address or invoice</TextAction>
          <TextAction icon={SCAN_ICON} onClick={() => go("scan")}>Scan</TextAction>
        </div>
      )}
      {typing && <TextAction icon={CLOSE_ICON} label="Close the destination field" onClick={() => setTyping(false)}>Close</TextAction>}
      {reading && <span role="status" className="text-[12px]">Reading request…</span>}
    </div>
  );

  // The card takes the top section's room as well (`onFull`) for the
  // payees' extended view, the contacts, the latest sends and the settings;
  // on the landing the balance is there, on a pad its amount.
  const shown = mode === "scan" ? scanFrom.current : mode;
  const full = !start.withdraw && (shown === "to" || expanded || (shown === "amount" && (latestOpen || (!giftReview && (tipPick || giftShown)))) || settings);
  useLayoutEffect(() => { onFull?.(full); }, [onFull, full]);
  const top = padOpen ? padTop :
    mode === "amount" || mode === "scan" || (mode === "to" && !start.withdraw) ? (
      // The balance, as Activity shows it, over the card.
      <Slide key="balance" dir={side} className="absolute inset-0">
        <Balance balance={balance} usd={formatUsd(balance, price)} />
      </Slide>
    ) : mode === "to" ? (
        <Slide key="balance" dir={side} className="absolute inset-0">
          <section className="flex h-full flex-col items-center justify-center gap-1 pb-4">
            <h1 className="text-[24px] font-semibold leading-none">Withdraw</h1>
          </section>
          <div className="absolute left-0 top-0 z-10">
            <BackAction onClick={() => { cancelRead(); onDone(); }} />
          </div>
        </Slide>
    ) : (
      // Above the body: on a short screen the steps and Back reach past
      // the header's box, and the pad below would take Back's presses.
      <Slide key={mode} dir={side} className="absolute inset-0 z-10 grid place-items-center pb-4">
        <div className="flex flex-col items-center gap-3">
          <Steps
            items={["Post on X with your code in it", "Paste the post's link below", start.unlock ? "Your waiting withdrawal is claimed" : "Your withdrawal goes out"]}
          />
          {mode === "unlock" && <BackAction onClick={() => {
            if (start.unlock) { cancelRead(); onDone(); }
            else go("pad");
          }} />}
        </div>
      </Slide>
    );

  // What Tip on X's slide says until it can tip: what is missing first.
  const tipLabel = replaced ? "This wallet was replaced"
    : !tipTo ? (reading ? "Checking the handle…" : "Could not check the handle")
    : tipTo.profile?.state === "missing" ? "No X account to tip"
    : !sats ? "Enter an amount"
    : `Slide to tip @${shownHandle(tipTo)}`;
  // The slide's place on the pad and Gift's: a withdrawal's fee lines and
  // the slide, or Gift's slide (Tip on X's row and slide).
  const slideRow = (
    <div className="flex shrink-0 flex-col gap-1" inert={submitting || undefined}>
      {mode === "pad" ? (
        <>
          {recipient?.withdraw && <p className="px-1 text-[12px]">{details(standing[at])}</p>}
          {/* What a Lightning address's service says the payment is
              for, in full: the slide confirms it, and the Lightning payout service
              checks each invoice it fetches against these details. */}
          {recipient?.lightning?.address && recipient.lightning.description && (
            <p aria-label="Payment description" className="max-h-[4.5em] overflow-y-auto whitespace-pre-wrap break-words px-1 text-[12px] leading-snug">
              “{recipient.lightning.description}”
            </p>
          )}
          {recipient?.withdraw && <p className="px-1 text-[12px]">From a demo pool, while it lasts</p>}
          {/* A Bitcoin payout pays the address the amount less its
              network fee, as the bridge estimates it for the address's
              type. */}
          {onchainFee && <p className="px-1 text-[12px]">{onchainFee}</p>}
          {recipient?.lightning && <p className="px-1 text-[12px] leading-snug">Paid within seconds. If Lightning fails, your coins come back automatically.</p>}
          {paymentTotal}
          {sendSlider}
        </>
      ) : giftReview && (
        <div ref={giftActions} className="contents">
          {/* Tip on X: the handle's field, then its slide, as a payment's:
              it tips the route the row shows, for the keypad's amount. */}
          {giftKind === "tip" ? (
            <div className="flex min-w-0 flex-col gap-1.5 pt-1">
            <TipRow
              handle={tipTyped}
              reading={reading}
              error={tipError}
              to={tipTo}
              keyChanged={keyChanged}
              onRetry={() => checkTip(tipTyped)}
              onPayNewWallet={payNewWallet}
              disabled={submitting || replaced}
            />
            <div ref={tipSlide} className="w-full">
              <SlideToConfirm key={`tip-${tipTo?.tip ?? ""}-${sats}`} onConfirm={() => tipRoute(tipTo, sats)} disabled={replaced || reading || !tipTo || tipTo.profile?.state === "missing" || !sats} label={tipLabel} confirmedLabel="Sending" message={slideMessage} className="w-full" />
            </div>
            </div>
          ) : (
            <SlideToConfirm key={`gift-link-${giftReview.amount}`} onConfirm={makeGift} disabled={replaced || giftFunding || !giftReview.amount} label="Slide to fund gift" confirmedLabel="Funding" message={slideMessage} className="w-full" />
          )}
        </div>
      )}
    </div>
  );

  return (
    <>
      {inActivity && (mode === "rail" || mode === "to" || mode === "pad") && (
        <div className={`relative flex h-12 shrink-0 items-center justify-center border-b border-current ${mode === "pad" ? "withdraw-review-heading" : ""}`}>
          <h1 className="font-semibold">{mode !== "rail" && RAILS[rail] ? `Withdraw to ${RAILS[rail].name}` : "Withdraw"}</h1>
          <div className="absolute right-1"><CardClose disabled={submitting} label={mode === withdrawEntry ? "Close withdrawal" : "Return to Withdraw"} onClick={() => {
            if (mode !== withdrawEntry) {
              if (mode === "pad") abort();
              setTyped("");
              setCrossed(null);
              setRecipientError("");
              go(withdrawEntry);
            } else {
              cancelRead();
              onDone();
            }
          }} /></div>
        </div>
      )}
      {inActivity && mode === "unlock" && <div className="relative h-24 shrink-0">{top}</div>}
      {!inActivity && header &&
        createPortal(
          <AnimatePresence initial={false} custom={side}>
            {top}
          </AnimatePresence>,
          header,
        )}
      {/* Scan: the camera over the whole screen, with what to do under it;
          a tap anywhere else, or Escape, goes back to where it was opened. */}
      {createPortal(
        <AnimatePresence>
          {mode === "scan" && (
            <ScanCard key={`scan-${scanVisit.current}`} title="Scan a payment request" text="Hold its QR code inside the square. It is read as soon as it is in view."
              onClose={() => go(scanFrom.current)} onResult={(value) => resolve(value, { scanned: true })} active={present} />
          )}
        </AnimatePresence>,
        document.body,
      )}
      {createPortal(
        <AnimatePresence>
          {gift && (
            <GiftQr key={gift.link} onClose={() => setGift(null)} link={gift.link} amount={gift.amount} price={price} claimed={given?.status === "claimed"}
              // Taken back from here, the gift's view follows the return.
              onTakeBack={canTakeBack(given) ? () => {
                setGiftShown({ link: gift.link, amount: gift.amount, created: new Date().toISOString() });
                setGift(null);
                takeBack(gift.link, given);
              } : undefined} />
          )}
        </AnimatePresence>,
        document.body,
      )}
      <AnimatePresence initial={false} mode="popLayout" custom={side}>
        {settings && !start.withdraw && (
          <Slide key="settings" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            <WalletSettings actions={actions} acceptCards={acceptCards} onCourierChanged={onCourierChanged} onClose={() => setSettings(false)} />
          </Slide>
        )}
        {shown === "amount" && !giftReview && giftShown && !settings && (
          <Slide key="gift-shown" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            <BoxFrame view="gift">
              <GiftDetail key={giftShown.link} {...giftShown} price={price} given={givenOf(giftShown.link)} canTakeBack={canTakeBack(givenOf(giftShown.link))}
                takeBack={takeBacks[giftShown.link]} onTakeBack={() => takeBack(giftShown.link, givenOf(giftShown.link))}
                onShowQr={() => setGift({ link: giftShown.link, amount: giftShown.amount })} />
            </BoxFrame>
            <FootButton icon={CHEVRON_LEFT_ICON} label="Back to Send" onClick={() => setGiftShown(null)}>Back</FootButton>
          </Slide>
        )}
        {shown === "amount" && !giftReview && !giftShown && latestOpen && !settings && (
          <Slide key="latest" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            <BoxFrame view="latest">{latestRows}</BoxFrame>
            <FootButton icon={EXPAND_ICON} label="Close extended view" onClick={() => setLatestOpen(false)}>Close extended view</FootButton>
          </Slide>
        )}
        {shown === "amount" && !giftReview && !giftShown && tipPick && !settings && (
          <Slide key="tip-pick" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            <TipPicker query={tipQuery} onQuery={setTipQuery} tipped={tipped} profiles={profiles} onTipBatch={onTipBatch}
              onPick={(handle) => resolve(`@${handle}`)} />
            <FootButton icon={CHEVRON_LEFT_ICON} label="Back to Send" onClick={closeTipPick}>Back</FootButton>
          </Slide>
        )}
        {shown === "amount" && !giftReview && !giftShown && !tipPick && !latestOpen && !settings && (
          <Slide key="landing" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            {landing}
          </Slide>
        )}
        {((shown === "amount" && giftReview) || (shown === "pad" && !inActivity)) && !settings && (
          // The pad at the pane's foot, by the thumb, as Request's (a short
          // screen scrolls it, Tip on X's rows being tall), the slide under
          // it and Back last, which stays in view; the extended view over the
          // whole card.
          <Slide key={shown} dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            {expanded ? (
              <>
                {shown === "pad" ? payees : giftPayee}
                <FootButton icon={EXPAND_ICON} label="Close extended view" onClick={() => setQueueOpen(false)}>Close extended view</FootButton>
              </>
            ) : (
              <>
                <div className="no-scrollbar flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto">
                  {padPane}
                  {slideRow}
                </div>
                <FootButton icon={CHEVRON_LEFT_ICON} label="Back to Send" disabled={submitting || giftFunding} onClick={giftReview ? closeGift : abort}>Back</FootButton>
              </>
            )}
          </Slide>
        )}
        {/* Contact, and + on the pad: the contacts over the whole card, a
            tap paying one; for + (payments kept) Scan and Paste under them;
            Back, to the pad as it was, last. */}
        {shown === "to" && !start.withdraw && !settings && (
          <Slide key="to" dir={side} className="flex min-h-0 flex-1 flex-col gap-2">
            <BoxFrame view="pick">
              <ContactRows bottomDivider
                contacts={contacts}
                sent={book.sent}
                empty={contacts.length === 0}
                faucet={faucet && { ...faucet, onSend: faucet.request ? () => resolve(faucet.request) : null }}
                allContacts={contacts}
                message={choiceMessage}
                panel={{ view: "list" }}
                onPanel={cancelRead}
                actions={actions}
                onPick={(c) => resolve(c.card)}
              />
            </BoxFrame>
            {listed.length > 0 && (
              <div className="grid shrink-0 grid-cols-2 gap-2">
                <PressDepth onClick={() => go("scan")} wrapperClassName="w-full" className="h-12! w-full gap-2! text-[14px]! font-semibold!">
                  <Icon path={SCAN_ICON} className="size-[20px]" />
                  Scan
                </PressDepth>
                <PressDepth onClick={paste} wrapperClassName="w-full" className="h-12! w-full gap-2! text-[14px]! font-semibold!">
                  <Icon path={PASTE_ICON} className="size-[20px]" />
                  Paste
                </PressDepth>
              </div>
            )}
            <PressDepth onClick={back} aria-label="Back to the payment" wrapperClassName="w-full shrink-0" className="h-12! w-full gap-2! text-[14px]! font-semibold!">
              <Icon path={CHEVRON_LEFT_ICON} className="size-[20px]" />
              Back
            </PressDepth>
          </Slide>
        )}
        {mode === "rail" && (
          <Slide key="rail" dir={side} className="flex min-h-0 flex-1 flex-col gap-3 p-3">
            {rails.map(name => (
              <PressDepth key={name} wrapperClassName="min-h-0 flex-1" className="h-full! w-full flex-col gap-1! px-3!" onClick={() => {
                setRail(name);
                setWithdrawInput("idle");
                go("to");
              }}>
                <Icon path={RAILS[name].icon} className="size-6" />
                <span className="font-semibold">{RAILS[name].name}</span>
                <span className="text-[12px] font-normal">{RAILS[name].takes}</span>
                <span className="text-[12px] font-normal">{RAILS[name].fee}</span>
              </PressDepth>
            ))}
          </Slide>
        )}
        {shown === "to" && start.withdraw && (
          <Slide key="to" dir={side} className="relative flex min-h-0 flex-1 flex-col">
            {!inActivity && <div className="px-2 pt-2">{recipientTools}</div>}
            <AnimatePresence initial={false}>
              {(recipientError || sendError) && (
                <motion.div key={recipientError || sendError} {...FADE} className={`flex shrink-0 flex-wrap items-center gap-x-2 ${inActivity ? "px-3 pt-2" : "mb-2 px-2"}`}>
                  <p role="alert" className="min-w-0 flex-1 text-[12px] text-red-600 dark:text-red-400">{sentence(recipientError || sendError)}</p>
                  {/* The choices under the reason, on a line of their own. */}
                  {(reuseChoice || crossChoice) && <div className="order-last basis-full">{reuseChoice}{crossChoice}</div>}
                  <PressDepth depth={0} aria-label="Dismiss" onClick={() => { setRecipientError(""); setSendError(""); }} className="h-8! w-8! shrink-0 border-0! px-0!">
                    <Icon path={CLOSE_ICON} className="size-[12px]" />
                  </PressDepth>
                </motion.div>
              )}
            </AnimatePresence>
            {/* Opened for a withdrawal: an address is pasted or scanned. */}
            {/* The address or invoice typed, in a box under the tiles. */}
            {inActivity ? (
              <div className="no-scrollbar flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-3">
                {withdrawInput === "scanning" ? (
                  <Scanner active={present} startOnMount onResult={async value => {
                    if (!(await resolve(value, { scanned: true }))) setWithdrawInput("typing");
                  }} />
                ) : (
                  <div className={withdrawInput === "typing" ? "flex shrink-0 justify-center" : "flex min-h-0 flex-1 items-center justify-center"}>
                    <ScanButton compact={withdrawInput === "typing"} onClick={() => { setRecipientError(""); setWithdrawInput("scanning"); }} />
                  </div>
                )}
                <div className="shrink-0">{typedForm}</div>
              </div>
            ) : typing && (
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto rounded-[12px] border border-black p-3 dark:border-white">
                {typedForm}
              </div>
            )}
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
                <p role="alert" className="text-[12px] text-red-600 dark:text-red-400">{recipientError}</p>
                <PressDepth onClick={loadUnlock}>Retry</PressDepth>
              </>
            ) : <p role="status">Checking the bridge</p>}
          </Slide>
        )}
        {mode === "pad" && inActivity && (
          <Slide key="withdraw-review" dir={side} className="withdraw-review flex min-h-0 flex-1 flex-col gap-1 px-3 pb-3 pt-[clamp(8px,calc(8dvh_-_30px),16px)]">
            <div className="flex shrink-0 items-center justify-between gap-2" inert={submitting || undefined}>
              <div className="min-w-0">
                <p className="break-words text-sm font-semibold leading-tight">{label(standing[at])}</p>
                {!onchainFee && (!recipient?.lightning || requested === null) && <p className="text-xs leading-tight">{details(standing[at])}</p>}
              </div>
            </div>
            {recipient?.lightning?.description && <p aria-label="Payment description" className="shrink-0 break-words text-xs leading-tight">{recipient.lightning.description}</p>}
            {onchainFee && <p className="shrink-0 text-xs leading-tight">{onchainFee}</p>}
            {reading && <p role="status">Reading request…</p>}
            {paymentError}
            {status && <Notice>{status}</Notice>}
            <div inert={submitting || undefined} className="flex min-h-0 flex-1 flex-col">
              <AmountLine amount={amount} price={price} sub={amount.hit ? <Notice>Not enough balance</Notice> : amount.inUsd ? formatBtc(sats) : formatUsd(sats, price) || ""} />
              {padKeys && <Keypad onPress={pressAmount} decimal={amount.inUsd} />}
            </div>
            <div className="shrink-0" inert={submitting || undefined}>
              {paymentTotal}
              {sendSlider}
            </div>
          </Slide>
        )}
      </AnimatePresence>
    </>
  );
}

// Tip on X's list, over the whole card as Send's contacts are: a field
// marked with the X logo and `@` at its top, focused, and under it the
// handles this wallet tipped before (`tipped`, with their saved profiles'
// names and pictures), filtered as it is typed (tips.js `tipSuggestions`:
// by the start of a handle first, then by a part of it or of a saved
// name, then by its letters in order; read from this browser, nothing
// asked of a server as it is typed), and first, for any handle typed that
// is not among them, a row tipping exactly that one. A handle too long, or
// with anything but letters, digits and _ after one `@`, is refused as it
// is, never cut down to one. A tap on a row, or Enter for the handle
// typed, picks it (`onPick`, lowercase). Paste a list, last, opens a list
// of handles to tip at once (`onTipBatch`, tip-batch.jsx).
function TipPicker({ query, onQuery, tipped, profiles, onTipBatch, onPick }) {
  const { rows, typed } = tipSuggestions(tipped, profiles, query, 50);
  const notHandle = query.trim() !== "" && !typed;
  const exact = typed && !rows.some((r) => r.handle === typed);
  const row = "flex w-full select-none items-center gap-3 border-b border-black px-3.5 py-2.5 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:border-white dark:focus-visible:bg-white/10 dark:active:bg-white/10";
  const tap = { touchAction: "manipulation", WebkitTapHighlightColor: "transparent" };
  return (
    <>
      <form onSubmit={(event) => { event.preventDefault(); if (typed) onPick(typed); }} className="shrink-0">
        <label className="flex h-11 min-w-0 items-center gap-1.5 rounded-[10px] border-2 border-black bg-white px-3 dark:border-white dark:bg-black">
          <XLogo className="size-[14px] shrink-0" />
          <span className="text-[15px] font-semibold">@</span>
          <input
            aria-label="X handle"
            value={query}
            onChange={(event) => onQuery(event.target.value)}
            autoFocus
            autoComplete="off"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            enterKeyHint="go"
            placeholder="handle"
            className="min-w-0 flex-1 bg-transparent text-[15px] text-black outline-none placeholder:text-black/40 dark:text-white dark:placeholder:text-white/40"
          />
        </label>
      </form>
      <BoxFrame view="tip-pick">
        <div className="no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto">
          {notHandle && <p role="alert" className="border-b border-black px-3.5 py-3 text-[13px] leading-snug text-red-600 dark:border-white dark:text-red-400">{namesErrorMessage({ namesCode: "handle" })}</p>}
          {exact && (
            <button type="button" onClick={() => onPick(typed)} className={row} style={tap}>
              <TipAvatar src={null} size={32} badge />
              <span className="min-w-0 flex-1 truncate text-[14px] font-medium">Tip @{typed}</span>
            </button>
          )}
          {rows.map((r) => (
            <button key={r.handle} type="button" onClick={() => onPick(r.handle)} aria-label={`Tip ${r.name ? `${r.name}, ` : ""}@${r.shown}`} className={row} style={tap}>
              <TipAvatar src={r.picture && NAMES?.pictureUrl ? NAMES.pictureUrl(r.handle) : null} size={32} badge />
              <span className="flex min-w-0 flex-1 flex-col">
                {r.name && <span className="truncate text-[14px] font-medium">{r.name}</span>}
                <span className={`truncate ${r.name ? "text-[12px]" : "text-[14px] font-medium"}`}>@{r.shown}</span>
              </span>
            </button>
          ))}
          {!rows.length && !exact && !notHandle && (
            <p className="m-auto max-w-[260px] px-4 py-6 text-center text-[14px] leading-relaxed">
              {query.trim() ? "No one you tipped before matches." : "Type the X handle of who to tip. Handles you tip show here next time."}
            </p>
          )}
          {onTipBatch && (
            <div className="mt-auto flex shrink-0 items-center border-t border-black px-1.5 py-1 dark:border-white">
              <TextAction icon={PASTE_ICON} onClick={onTipBatch}>Paste a list</TextAction>
            </div>
          )}
        </div>
      </BoxFrame>
    </>
  );
}

// Tip on X's row, under its pad: while the handle picked is read, that it
// is; once read, who it is as its X account was seen (`to.profile`,
// display only) and where the tip goes, or why it could not be read, with
// Try again; a handle X says does not exist is said so (the slide stays
// disabled); a handle whose wallet changed since this wallet kept its
// address offers to pay the new one (`onPayNewWallet`), only once the user
// asks. Its lines are small: the keypad shares the card.
function TipRow({ handle, reading, error, to, keyChanged, onRetry, onPayNewWallet, disabled }) {
  const missing = to?.profile?.state === "missing";
  return (
    <div inert={disabled || undefined} className="flex flex-col gap-1">
      {reading && <p role="status" className="px-1 text-[12px] leading-snug">Checking @{handle}…</p>}
      {error && !reading && (
        <div className="flex flex-wrap items-center gap-x-2 px-1">
          <p role="alert" className="text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>
          {keyChanged ? (
            <PressDepth depth={0} onClick={onPayNewWallet} className="h-6! border-0! px-0! text-[12px]! underline">
              {`Pay @${keyChanged.handle}'s new wallet`}
            </PressDepth>
          ) : (
            <PressDepth depth={0} onClick={onRetry} className="h-6! border-0! px-0! text-[12px]! underline">
              Try again
            </PressDepth>
          )}
        </div>
      )}
      {missing && <p role="alert" className="px-1 text-[12px] font-semibold leading-snug">{noXAccount(to.tip)}</p>}
      {to && !missing && (
        <div className="flex flex-col gap-0.5 px-1 text-[11.5px] leading-snug">
          <div className="flex min-w-0 items-center gap-2">
            <TipAvatar src={to.profile?.picture ?? null} size={24} badge />
            <div className="min-w-0 flex-1">
              {/* Who the slide tips: the account's name, then its handle. */}
              <p className="truncate text-[12px]">
                {to.profile?.name && <span className="font-semibold">{to.profile.name} </span>}
                @{shownHandle(to)}
              </p>
              <p className="truncate">{to.registered ? `Their wallet · ${shortAddress(to.tipAddress)}` : "No wallet yet · held by the tip service"}</p>
            </div>
          </div>
          {/* On a short screen the line over it says it: the keys, the
              row and the slide fit without scrolling. */}
          {!to.registered && <p className="[@media(max-height:640px)]:hidden">{escrowNotice()}</p>}
          {to.profile?.state === "unavailable" && <p>{PROFILE_UNCHECKED}</p>}
        </div>
      )}
    </div>
  );
}

// The post that unlocks withdrawals at a bridge with a post gate: the words
// to post, with this wallet's code, and the post's link back. The bridge
// reads the post through X and answers with tokens only this wallet can
// finish; it is told the post, not where a withdrawal will go.
function UnlockWithdrawals({ bridge, onUnlocked }) {
  const { gate, post_code: code, owner, view, payment } = bridge;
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
      // Claimed where the status was asked: for a waiting withdrawal
      // (`payment`), at the bridge it was made for.
      const tokens = await wallet.withdrawals.tokens(view, gate, post.trim(), payment);
      // Under the tabs' lock, as every write to a gate's record is.
      await tokenLock(() => withdrawalTokens.save(owner, gate, post.trim(), tokens));
      // A restored wallet knows which of them its withdrawals used.
      await settleWithdrawalTokens(view, gate);
      // One account earns one batch: with all of it used here, the post
      // has nothing more to give until the bridge's next campaign.
      if (!withdrawalTokens.left(owner, gate)) setError("This post's withdrawals are used up");
      else onUnlocked();
    } catch (e) {
      const said = uiError(e, "The post could not be checked");
      setError(sentence(said));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="flex flex-1 flex-col justify-center gap-4 px-1">
      <div className="text-center text-[14px]">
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

// A pad's refusal in the line under the figure: red, so it is not read as
// the figure's other currency.
function Notice({ children }) {
  return <span role="alert" className="font-medium text-red-600 dark:text-red-400">{children}</span>;
}

function CardError({ message }) {
  return message && <p role="alert" className="shrink-0 px-2 pb-2 text-[12px] text-red-600 dark:text-red-400">{sentence(message)}</p>;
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

// How a request of this wallet's own stands, as the wallet reads its
// history (`status`, from `request_status`): paid, part of it paid, or
// open, each only as the wallet said it. One the wallet could not read
// (null) is Status unavailable, never Open: a request it said was paid
// does not turn open because a later read failed. One not read yet
// (undefined) is Checking. A wallet restored from a backup that lacks a
// payment shows it as that history has it.
function requestState(status) {
  if (status === undefined) return "Checking";
  if (status?.status === "paid") return "Paid";
  // `received` is a decimal string, which may be past what a number holds
  // exactly: shown to the nearest it can be, as any amount is.
  if (status?.status === "partly_paid") return `${formatBtc(Number(status.received))} paid`;
  if (status?.status === "open") return "Open";
  return "Status unavailable";
}

// The amount typed on the number pad, in ₿ or, at `price`, in dollar cents.
// A key that would take it over `limit` (Send's balance) or a pad that is
// `fixed` (a request that names its amount) shakes the figure instead.
// The ₿ or $ last chosen on any pad, which every pad opens in: this
// browser's, kept across sessions, and no part of the wallet's backup.
const CURRENCY_KEY = "glass_currency";

// `restored`: the pad as it was left ({ amountStr, inUsd, sats }), in place
// of `initial`.
function useAmount({ price, initial = 0, restored = null, limit = () => false, fixed = false }) {
  const [amountStr, setAmountStr] = useState(() => restored?.amountStr ?? (initial ? String(initial) : ""));
  const [inUsd, setInUsd] = useState(() => restored?.inUsd ?? false);
  const [sats, setSats] = useState(() => restored?.sats ?? (initial || 0));
  const [scope, animate] = useAnimate();
  // The figure sits on the pane's clipped left edge, so it shakes to the
  // right of where it rests and back, never past that edge.
  const shake = () => animate(scope.current, { x: [0, 10, 0, 7, 0, 3, 0] }, { duration: 0.4 });
  // Set for a moment when a key was refused for the limit: the figure shakes
  // and what is available is emphasised.
  const [hit, setHit] = useState(false);
  const hitTimer = useRef(null);
  useEffect(() => () => clearTimeout(hitTimer.current), []);
  const overLimit = () => {
    setHit(true);
    clearTimeout(hitTimer.current);
    hitTimer.current = setTimeout(() => setHit(false), 1600);
    return shake();
  };
  // In dollars the text is dollars, a decimal point and at most two digits
  // after it ("12.5"), counted to the cent.
  const satsFrom = (value, usd) => {
    if (!usd) return parseInt(value) || 0;
    const cents = Math.round(Number(value || 0) * 100);
    return price ? Math.round((cents * 1e6) / price) : 0;
  };
  const press = (key) => {
    if (fixed) return shake();
    if (key === "del") {
      if (!amountStr) return shake();
      const value = amountStr.slice(0, -1);
      setAmountStr(value);
      setSats(satsFrom(value, inUsd));
      return;
    }
    // A decimal point, in dollars only, and once ("0." on an empty pad).
    if (key === ".") {
      if (!inUsd || amountStr.includes(".")) return shake();
      return setAmountStr((amountStr || "0") + ".");
    }
    const [whole, fraction] = amountStr.split(".");
    if (fraction !== undefined ? fraction.length >= 2 : whole.length >= (inUsd ? MAX_USD_WHOLE_DIGITS : MAX_SATS_DIGITS)) return;
    // No leading zeros: they would show as nothing and count as digits.
    const typed = fraction !== undefined ? amountStr + key : (whole + key).replace(/^0+(?=\d)/, "");
    const value = !inUsd && typed === "0" ? "" : typed;
    const next = satsFrom(value, inUsd);
    if (limit(next)) return overLimit();
    setAmountStr(value);
    setSats(next);
  };
  // An amount that rounds to $0.00 is 0 in dollars, not the satoshis typed
  // before: the pad never shows $0.00 over ₿ 1.
  const setCurrency = (usd, remember = true) => {
    if (!price || usd === inUsd) return;
    if (remember) writeJson(CURRENCY_KEY, usd ? "usd" : "btc");
    setInUsd(usd);
    if (!usd) return setAmountStr(sats ? String(sats) : "");
    const entry = dollarEntryFromSats(sats, price);
    setAmountStr(entry);
    if (!entry) setSats(0);
  };
  // A pad opens in the currency last chosen on any pad (a restored one too),
  // once there is a price to show dollars by.
  const applied = useRef(false);
  useEffect(() => {
    if (applied.current || !price) return;
    applied.current = true;
    const usd = readJson(CURRENCY_KEY, "btc") === "usd";
    // An amount already on the pad that is under a cent stays in ₿: in
    // dollars it would become 0 (`setCurrency`).
    if (usd && sats && !dollarEntryFromSats(sats, price)) return;
    setCurrency(usd, false);
  }, [price]);
  // Put an amount in ₿ on the pad, or clear it with 0; `keepCurrency`
  // shows it in dollars where the pad is in dollars.
  const set = (value, keepCurrency = false) => {
    const usd = keepCurrency && inUsd && !!price;
    setAmountStr(usd ? dollarEntryFromSats(value, price) : value ? String(value) : "");
    setInUsd(usd);
    setSats(value);
  };
  return { amountStr, inUsd, sats, scope, shake, hit, press, setCurrency, set };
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
            <Typed text={amount.inUsd ? formatDollarInput(amount.amountStr) : formatBtc(amount.sats)} />
          </Swap>
        </div>
        {/* One line tall whether or not it has anything to say, so the figure never moves. */}
        <div className="flex h-4 items-center gap-1 text-[12px] leading-4 text-black dark:text-white">{sub}</div>
      </div>
      {side}
      {price ? (
        <CurrencyToggle amount={amount} className="shrink-0" />
      ) : null}
    </div>
  );
}

const KEYS = ["1", "2", "3", "4", "5", "6", "7", "8", "9", ".", "0", "del"];

// Digits and delete, the keys 44 px tall wherever the pad shows, and in
// dollars (`decimal`) a decimal point left of 0, an empty place in ₿.
function Keypad({ onPress, decimal = false }) {
  const pad = useRef(null);
  useKeypadKeyboard(pad, onPress, decimal);
  return (
    // The keys are 44 px tall, and give up height (to 28 px) before a short
    // screen would cut the pad or what stands under it.
    <div ref={pad} className="grid min-h-[136px] grid-cols-3 grid-rows-[repeat(4,minmax(28px,44px))] gap-2">
      {KEYS.map((key) =>
        key !== "." || decimal ? (
          <PressDepth
            key={key}
            // The keys alone stand this deep; every other button 2 px.
            depth={4}
            aria-label={key === "del" ? "Delete" : key === "." ? "Decimal point" : key}
            onClick={() => onPress(key)}
            wrapperClassName="h-full"
            className="h-full! w-full text-[20px]! font-normal"
          >
            {key === "del" ? <Icon path={BACKSPACE_ICON} className="size-6" /> : key}
          </PressDepth>
        ) : (
          <span key="blank" />
        ),
      )}
    </div>
  );
}

// Request never shows the balance. It opens on the pad: in the top section
// the amount asked, large and centred (Any amount at ₿ 0), its other
// currency under it; in the pane a row with this wallet's open requests to
// contacts (counted in words, a tap listing them, greyed with none) and the
// ₿/$ toggle, the number pad, and three ways to ask for the amount on the
// pad. Show QR shows the request's code over the whole screen under
// "Requesting" and the amount, with Share (a phone or tablet) or Copy under
// it; a tap anywhere else closes it back to the pad. Share hands the
// request's link to the share sheet, and on a desktop is Copy, which copies
// it at once. Ask contact lists the contacts over the whole pane, a tap
// asking one at once, then Activity. A contact's Request (from the contact
// book) opens the same pad with Back (the ordinary pad, the amount kept)
// and Ask Alice in place of the three. The gear in the top section's corner
// (the ordinary pad's) puts the wallet's settings in the pane. Copy, Share
// and the code give a link that opens Send with the request.
// `shown`: the request asked on show, or null for the any-amount one.
// `onCloseCode`: where closing the code goes instead of back to the pad.
// `open`: the open requests sent to contacts (`contactRequestRows`' rows),
// each listed with who, when and how much; a tap shows one in its place
// (`RequestDetail`), Back under it back to the list. `claim`: Claim tips, a page of the settings (`WalletSettings`).
// The code's tile's padding in its card, the same on every side; the row of
// Share or Copy sits in the bottom one.
const CARD_PAD = 36;
// Send's landing tiles (Onboard, Paste, Scan, Contact) and Request's pad
// buttons (Show QR, Ask; Back and Ask from a contact): one look, the icon left
// of its label, with PressDepth's own depth.
const TILE_BUTTON = "h-14! w-full gap-2! text-[14px]! font-semibold!";
// Send's landing three in a row, and Request's Show QR and Ask: less
// padding and gap, one line each (on Send, a narrow phone drops the icons
// before a label would wrap).
const TILE_ROW3 = `${TILE_BUTTON} gap-1.5! px-2! whitespace-nowrap`;
const ROW3_ICON = "size-[22px] shrink-0 max-[359px]:hidden";
// Request's row: Share (Copy on a desktop, a check once copied) a key as
// wide as the nav bar's square buttons, its icon alone; then Show QR, what
// a request is mostly for (the payer in front of you scans it), filled as
// the selected tab is, and Ask, the two sharing the rest, one line each.
const SIDE_KEY = "h-14! w-11 px-0!";
const FILLED = "border-white! bg-black! text-white! dark:border-black! dark:bg-white! dark:text-black!";
const COUNT_WORDS = ["One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten", "Eleven", "Twelve"];

function openRequestsLabel(count) {
  if (!count) return "No open requests";
  return `${COUNT_WORDS[count - 1] ?? count} open request${count === 1 ? "" : "s"}`;
}

export function RequestPanel({ request, shown, checked = null, book, price, draft = null, header, onToggles, onFull, initialMode, onCloseCode, contact = null, onCreate, onReveal = async () => {}, onShow, onCourier, acceptCards, actions, onAsk, viewRef, name = null, claim = null, open = [] }) {
  // A tab that has started to leave names no request on show.
  const present = useIsPresent();
  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = present;
    return () => { active.current = false; };
  }, [present]);
  const setShown = (entry) => {
    if (active.current) onShow(entry?.request ?? null);
  };
  // "pad", "show" (the code over the whole screen, over the pad), "ask"
  // (the contacts to ask), "open" (the open requests) or "settings". The
  // code shows at once for a request Activity opened (`initialMode` "qr"),
  // its placeholder until the wallet has checked it.
  const firstView = !contact && initialMode === "qr" ? "show" : "pad";
  const page = useRef(firstView);
  const [view, setViewState] = useState(firstView);
  const setView = (next) => {
    page.current = next;
    setViewState(next);
  };
  // The contact the contact book's Request asked for (`contact`), on the pad.
  const [picked, setPicked] = useState(contact);
  const current = shown ? shown.request : request;
  if (viewRef) viewRef.current = { view, mode: picked ? "contacts" : "qr" };
  const { copy, status } = useCopyToClipboard();
  const share = async () => {
    try {
      await navigator.share({ url: uri });
    } catch {}
  };
  // The share sheet on phones and tablets; Copy on a desktop, whose share
  // sheet is no shorter a way to hand a request over.
  const canShare = !!navigator.share && matchMedia("(pointer: coarse)").matches;
  // A new amount asks a new request; with none, the any-amount request
  // shows again, once checked to be the stored wallet's (`onReveal`). One at
  // a time, each replacing the request the one before made, so edits made in
  // quick succession leave one request, not one each. A new request carries
  // no message: one made with a message keeps it, and the rest of the
  // wallet reads it as before.
  const made = useRef(undefined);
  const asking = useRef(Promise.resolve());
  const showOnly = (entry) => {
    made.current = undefined;
    setShown(entry);
  };
  const ask = (amount) => {
    const replaces = made.current === undefined ? shown?.request : made.current;
    const run = asking.current.then(async () => {
      let entry = null;
      if (amount) entry = await onCreate(amount, "", made.current === undefined ? replaces : made.current);
      else await onReveal();
      made.current = entry?.request ?? null;
      setShown(entry);
    });
    asking.current = run.catch(() => {});
    return run;
  };
  // The amount on the pad, and its currency, as Request was left (`draft`,
  // a holder the App keeps): another view or tab and back keeps them. Left
  // untouched, the request on show can be checked after the pad opened, and
  // the pad follows it until a key is pressed.
  const amount = useAmount({ price, initial: contact ? 0 : shown?.amount ?? 0, restored: contact ? null : draft?.current });
  const edited = useRef(!!contact || !!draft?.current);
  useEffect(() => {
    if (draft && (edited.current || amount.inUsd)) draft.current = { amountStr: amount.amountStr, inUsd: amount.inUsd, sats: amount.sats };
  }, [amount.amountStr, amount.inUsd, amount.sats]);
  useLayoutEffect(() => {
    if (edited.current) return;
    if (amount.sats !== (shown?.amount ?? 0)) amount.set(shown?.amount ?? 0, true);
  }, [shown?.request, shown?.amount]);
  // What the code asks while the wallet makes the request for it: shown
  // at once, with the placeholder in place of the code.
  const [taking, setTaking] = useState(null);
  const takeVersion = useRef(0);
  const [error, setError] = useState("");
  // A contact being asked (its id, `askingId`), and once asked, for a
  // moment, its row or Ask Alice reads Asked before Activity.
  const [askingId, setAskingId] = useState(null);
  const [asked, setAsked] = useState(false);
  useEffect(() => {
    if (!asked || !present) return;
    const timer = setTimeout(() => onAsk(null), 450);
    return () => clearTimeout(timer);
  }, [asked, present]);
  // A contact's Request while Request shows already: the pad for them.
  const lastContact = useRef(contact);
  useLayoutEffect(() => {
    if (contact === lastContact.current) return;
    lastContact.current = contact;
    if (!contact) return;
    edited.current = true;
    amount.set(0);
    setPicked(contact);
    setAskingId(null);
    setAsked(false);
    setError("");
    setView("pad");
  }, [contact]);
  // None once the tab starts to leave: this panel fades out with the
  // request it last rendered, and its top section, in the frame's, is
  // outside the pane that takes no taps while it leaves. The code comes off
  // the card and Copy has nothing to copy.
  const uri = !present || taking ? "" : current ? payUrl(current) : "";
  // Offered by the code's own view, and by the pad's, each alone: a press on
  // Copy that waited for the wallet is dropped once the other, a list or the
  // settings show instead.
  const offeredCode = useOffered(view === "show" ? uri : "", checked);
  const offeredPad = useOffered(view === "pad" && !picked ? uri : "", checked);
  // What Copy and Share ask the stored wallet for.
  const handed = () => current || "";
  const handOutFrom = (offered) => {
    if (!uri) return;
    if (canShare) handOut(handed, offered, () => share());
    else handOut(handed, offered, (checked) => copy(uri, offered, checked));
  };
  const handOutCode = () => handOutFrom(offeredCode);
  const askedAmount = taking?.amount ?? shown?.amount ?? 0;

  // The amount on the pad becomes the request on show, made once: false
  // where it is that already.
  const take = () => {
    if ((amount.sats || 0) === (askedAmount || 0)) return false;
    const version = ++takeVersion.current;
    setError("");
    setTaking({ amount: amount.sats });
    ask(amount.sats)
      .catch((e) => {
        if (takeVersion.current !== version) return;
        setError(uiError(e, "Could not save request"));
        // A failed save must not undo navigation made while it waited.
        if (page.current === "show") setView("pad");
      })
      .finally(() => {
        if (takeVersion.current === version) setTaking(null);
      });
    return true;
  };
  const showCode = () => {
    setView("show");
    take();
  };
  // Share or Copy on the pad: the request on show, at once, or for a new
  // amount the one made for it, once the wallet has made it (`handing`); a
  // key pressed meanwhile, or a failed save, hands out nothing.
  const [handing, setHanding] = useState(false);
  const handOutPad = () => {
    if (!take() && uri) return handOutFrom(offeredPad);
    setHanding(true);
  };
  useEffect(() => {
    if (!handing) return;
    // Left for another view meanwhile (the code, Ask contact, the settings).
    if (view !== "pad") return setHanding(false);
    if (taking) return;
    if (error) return setHanding(false);
    if (!uri || (shown?.amount ?? 0) !== amount.sats) return;
    setHanding(false);
    handOutFrom(offeredPad);
  }, [handing, taking, error, uri, shown?.amount, view]);
  const press = (key) => {
    edited.current = true;
    setHanding(false);
    amount.press(key);
  };
  // Ask contact's tap, and Ask Alice: a request for the pad's amount, sent
  // to the contact, under the view of the book that listed them.
  const askContact = async (contact) => {
    if (askingId !== null) return;
    setAskingId(contact.id);
    setError("");
    try {
      await onAsk(contact, amount.sats, "");
      setAsked(true);
    } catch (e) {
      setAskingId(null);
      setError(uiError(e, `Could not ask ${contact.name}`));
    }
  };
  // Back from a contact's pad: the ordinary pad, the amount kept.
  const back = () => {
    setPicked(null);
    setError("");
  };
  // A list, or back from one to the pad: what was said there stays there.
  const openList = (next) => {
    setError("");
    setView(next);
  };

  // The gear (told with `onToggles`) shows on the ordinary pad.
  useFrameToggles(onToggles, { settingsOn: view === "settings", gear: (view === "pad" || view === "show") && !picked }, () => setView("settings"));
  // The lists and the settings take the top section's room as well.
  const full = view === "ask" || view === "open" || view === "request" || view === "settings";
  // The open request shown (`view` "request"), as it was listed.
  const [openRow, setOpenRow] = useState(null);
  useLayoutEffect(() => { onFull?.(full); }, [full]);

  // The lists and the settings come in from the right and the pad back
  // from the left; with reduced motion they only fade.
  const reduced = useReducedMotion();
  const turn = reduced ? 0 : view === "pad" || view === "show" ? -1 : 1;
  // The amount asked, kept clear of the gear in its corner: it shrinks
  // rather than run under it. It is centred between the gear's row and the
  // pad's first row, moved down (`drop`) by half the room the pad leaves
  // above itself (`spare`, under the top section's 8 px margin and over the
  // pad's 8 px gap). "Requesting" stands well above it, off the centring,
  // at 22 px on one line, down to 16 px where a contact's long name needs
  // it; a name longer still wraps onto two balanced lines at 15 px, closer
  // to the amount, which keeps it under the gear's row on a short screen.
  const figure = useFit(44, (el) => el.closest("section"), 84);
  const labelText = picked ? `Requesting from ${picked.name}` : "Requesting";
  // Set once the top section is in the frame's header, which may come later.
  const [label, setLabel] = useState(null);
  useLayoutEffect(() => {
    const el = label;
    if (!el) return;
    const fit = () => {
      const room = el.closest("section").clientWidth - 32;
      Object.assign(el.style, { fontSize: "22px", whiteSpace: "nowrap", marginBottom: "", maxWidth: `${room}px` });
      const size = Math.floor((22 * room * 10) / el.scrollWidth) / 10;
      if (size >= 22) return;
      if (size >= 16) el.style.fontSize = `${size}px`;
      else Object.assign(el.style, { fontSize: "15px", whiteSpace: "normal", marginBottom: "8px" });
    };
    fit();
    document.fonts?.ready.then(fit);
    const watch = new ResizeObserver(fit);
    watch.observe(el.closest("section"));
    return () => watch.disconnect();
  }, [label, labelText]);
  const [spare, setSpare] = useState(null);
  const [drop, setDrop] = useState(0);
  useLayoutEffect(() => {
    if (!spare) return;
    const measure = () => setDrop(8 + spare.offsetHeight / 2);
    measure();
    const watch = new ResizeObserver(measure);
    watch.observe(spare);
    return () => watch.disconnect();
  }, [spare]);
  const top = (
    <section style={{ transform: `translateY(${drop}px)` }} className="absolute inset-0 flex flex-col items-center justify-center gap-1">
      {/* As high as the line under the amount is low, so the amount is the
          centre. */}
      <div className="h-5" />
      <div className="relative">
        {/* What the amount is, a label in full ink, smaller and lighter
            than the amount, where Send says whom it pays. */}
        <div ref={setLabel} className="absolute bottom-full left-1/2 mb-4 w-max -translate-x-1/2 text-center text-[22px] leading-tight text-balance">
          {labelText}
        </div>
      <div ref={amount.scope} className="tabular-nums">
        <div ref={figure} className="inline-flex whitespace-nowrap text-[44px] font-semibold leading-none tracking-tight">
          <Swap id={amount.inUsd ? "usd" : "btc"}>
            <Typed text={amount.inUsd ? formatDollarInput(amount.amountStr) : formatBtc(amount.sats)} />
          </Swap>
        </div>
      </div>
      </div>
      <div className="flex h-5 max-w-full items-center px-4 text-[14px]">
        <span className="truncate">
          <Swap id={error || (amount.sats ? "amount" : "any")}>
            {error ? <span className="text-red-600 dark:text-red-400">{error}</span> : amount.sats ? (amount.inUsd ? formatBtc(amount.sats) : formatUsd(amount.sats, price) || "") : "Any amount"}
          </Swap>
        </span>
      </div>
    </section>
  );
  return (
    <>
      {header && createPortal(top, header)}
      <div className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden">
        {error && (view === "open" || view === "settings") && <p role="alert" className="shrink-0 px-3 py-2 text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
        <AnimatePresence initial={false} mode="popLayout" custom={turn}>
          {view === "pad" || view === "show" ? (
            // At the pane's foot, by the thumb; what the screen has to spare goes above.
            <Slide key="pad" dir={turn} className="flex min-h-0 flex-1 flex-col justify-end gap-2">
              <div ref={setSpare} className="min-h-0 flex-1" />
              <div className="flex shrink-0 items-center gap-2">
                <PressDepth depth={0} onClick={() => openList("open")} disabled={!open.length} wrapperClassName="min-w-0 flex-1" className="h-10! w-full justify-between! gap-2! pl-3! pr-2! text-[14px]! font-semibold!">
                  <span className="truncate">{openRequestsLabel(open.length)}</span>
                  {open.length > 0 && <Icon path={CHEVRON_RIGHT_ICON} className="size-[20px] shrink-0" />}
                </PressDepth>
                {price ? <CurrencyToggle amount={amount} className="shrink-0" /> : null}
              </div>
              <Keypad onPress={press} decimal={amount.inUsd} />
              {picked ? (
                <div className="grid shrink-0 grid-cols-2 gap-2">
                  <PressDepth onClick={back} aria-label="Back to the request page" wrapperClassName="w-full" className={TILE_BUTTON}>
                    <Icon path={CHEVRON_LEFT_ICON} className="size-[22px] shrink-0" />
                    Back
                  </PressDepth>
                  <PressDepth onClick={() => askContact(picked)} disabled={askingId !== null} wrapperClassName="w-full" className={TILE_BUTTON}>
                    <Icon path={asked ? CHECK_ICON : PERSON_ICON} className="size-[22px] shrink-0" />
                    <span className="min-w-0 truncate">{asked ? "Asked" : `Ask ${picked.name}`}</span>
                  </PressDepth>
                </div>
              ) : (
                <div className="flex shrink-0 gap-2">
                  <PressDepth onClick={handOutPad} disabled={!present} aria-label={canShare ? "Share the request link" : "Copy the request link"} wrapperClassName="shrink-0" className={SIDE_KEY}>
                    <Icon path={canShare ? SHARE_ICON : status === "copied" ? CHECK_ICON : COPY_ICON} className="size-[24px]" />
                  </PressDepth>
                  <PressDepth onClick={showCode} wrapperClassName="min-w-0 flex-1" className={`${TILE_ROW3} ${FILLED}`}>
                    <Icon path={SHOW_QR_ICON} className="size-[22px] shrink-0" />
                    Show QR
                  </PressDepth>
                  <PressDepth onClick={() => openList("ask")} aria-label="Ask a contact" wrapperClassName="min-w-0 flex-1" className={TILE_ROW3}>
                    <Icon path={PERSON_ICON} className="size-[22px] shrink-0" />
                    Ask
                  </PressDepth>
                </div>
              )}
            </Slide>
          ) : view === "ask" ? (
            // The contacts to ask, the Faucet not among them: a tap asks one.
            <Slide key="ask" dir={turn} className="flex min-h-0 flex-1 flex-col gap-2">
              <BoxFrame view="ask">
                <ContactRows bottomDivider
                  contacts={book.contacts}
                  sent={book.sent}
                  empty={book.contacts.length === 0}
                  allContacts={book.contacts}
                  message={error ? { key: error, text: error, error: true, onDismiss: () => setError("") } : null}
                  panel={{ view: "list" }}
                  onPanel={() => {}}
                  actions={actions}
                  asked={asked ? askingId : null}
                  onRequestPick={(c) => askContact({ ...c, view: book.view })}
                />
              </BoxFrame>
              <FootButton icon={CHEVRON_LEFT_ICON} label="Back to the request" onClick={() => openList("pad")}>Back</FootButton>
            </Slide>
          ) : view === "open" ? (
            // The open requests, newest first: a tap shows one in their place.
            <Slide key="open" dir={turn} className="flex min-h-0 flex-1 flex-col gap-2">
              <BoxFrame view="open">
                <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">
                  {open.length ? (
                    <ul>
                      {open.map((row) => (
                        <li key={row.id} className="border-b border-black last:border-b-0 dark:border-white">
                          <button
                            type="button"
                            onClick={() => { setOpenRow(row); openList("request"); }}
                            className="flex w-full select-none items-center justify-between gap-3 px-3.5 py-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:focus-visible:bg-white/10 dark:active:bg-white/10"
                            style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
                          >
                            <span className="flex min-w-0 flex-col">
                              <span className="truncate text-[14px] font-medium">{row.name}</span>
                              <span className="truncate text-[12px]">{`Asked ${timeAgo(row.created)}`}</span>
                            </span>
                            <span className="flex shrink-0 flex-col items-end tabular-nums">
                              <span className="text-[14px] font-semibold">{row.amount ? formatBtc(row.amount) : "Any amount"}</span>
                              <span className="text-[12px]">{row.amount ? formatUsd(row.amount, price) || "" : ""}</span>
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <EmptyState icon={QR_ICON}>No open requests</EmptyState>
                  )}
                </div>
              </BoxFrame>
              <FootButton icon={CHEVRON_LEFT_ICON} label="Back to the request" onClick={() => openList("pad")}>Back</FootButton>
            </Slide>
          ) : view === "request" && openRow ? (
            // One open request, in the list's place; Back to the list.
            <Slide key="request" dir={turn} className="flex min-h-0 flex-1 flex-col gap-2">
              <BoxFrame view="request">
                <RequestDetail request={openRow} name={openRow.name} price={price}
                  pending={!!book.contacts.find((c) => c.id === openRow.contact)?.pending}
                  onCancel={() => actions.cancelRequest(openRow.contact, openRow.hash)} />
              </BoxFrame>
              <FootButton icon={CHEVRON_LEFT_ICON} label="Back to the open requests" onClick={() => openList("open")}>Back</FootButton>
            </Slide>
          ) : (
            <Slide key="settings" dir={turn} className="flex min-h-0 flex-1 flex-col gap-2">
              <WalletSettings actions={actions} acceptCards={acceptCards} onCourierChanged={async () => { await onCourier(); showOnly(null); }} handles={name} claim={claim} onClose={() => setView("pad")} />
            </Slide>
          )}
        </AnimatePresence>
      </div>
      {createPortal(
        <AnimatePresence>
          {present && view === "show" && (
            <FullscreenCard key="request-code" label="Request QR code" onClose={onCloseCode ?? (() => setView("pad"))}>
              <div className="flex shrink-0 flex-col items-center gap-1">
                {/* The amount halfway between the heading and the code. */}
                <h2 className="pb-11 text-[20px] font-medium">Requesting</h2>
                <span className="text-[44px] font-semibold leading-none tracking-tight">{askedAmount ? formatBtc(askedAmount) : "Any amount"}</span>
                <span className="h-5 text-[14px]">{askedAmount ? formatUsd(askedAmount, price) || "" : ""}</span>
              </div>
              {/* My contact's card: the code, and its Share or Copy as text under it. */}
              <div className="flex aspect-[10/11] w-full flex-col">
                <QrPanel text={uri} label={canShare ? "Share the request" : "Copy the request"} disabled={!uri} onClick={handOutCode}>
                  <TextAction icon={canShare ? SHARE_ICON : status === "copied" ? CHECK_ICON : COPY_ICON} onClick={handOutCode} disabled={!uri}>
                    {canShare ? "Share" : status === "copied" ? "Copied" : "Copy"}
                  </TextAction>
                </QrPanel>
              </div>
              <p role="alert" className="min-h-10 px-4 pt-2 text-center text-[13px] text-red-600 dark:text-red-400">{error}</p>
            </FullscreenCard>
          )}
        </AnimatePresence>,
        document.body,
      )}
    </>
  );
}

// What Request and Activity share of the contact book and the settings: the
// courier, and which view the contacts card shows. `onCourier` names the
// courier in the request on show; `onCourierChanged` runs once a new courier
// is taken.
//
// `wallet` is the view of the wallet whose contacts and settings show: what
// the contacts card shows is kept for the view it was opened under (a
// contact's page, an introduction or a form names that wallet's contacts),
// so another wallet installed starts at the list, and the courier is set
// for that wallet.
function usePeople(view) {
  const nameField = useRef(null);
  // What the contacts card shows (`ContactRows`); the form's name field is
  // focused in the tap that opens it.
  const [shown, setPanelState] = useState({ panel: { view: "list" }, wallet: view });
  const panel = sameShown(shown.wallet, view) ? shown.panel : { view: "list" };
  const setPanel = (next) => {
    flushSync(() => setPanelState({ panel: next, wallet: view }));
    if (NAMED_VIEWS.includes(next.view)) {
      nameField.current?.focus({ preventScroll: true });
      nameField.current?.scrollIntoView?.({ block: "nearest" });
    }
  };
  return { panel, setPanel, nameField };
}

// An on/off choice: a switch before its label, filled when on. `fit`: it
// gives way in a row too narrow for it, its label cut short.
function Switch({ on, onClick, label, fit, children }) {
  return (
    <PressDepth depth={0} onClick={onClick} aria-label={label} aria-pressed={on} wrapperClassName={fit ? "min-w-0" : "shrink-0"} className={`${TEXT_ACTION} gap-2.5! ${fit ? "max-w-full min-w-0" : ""}`}>
      <span aria-hidden className={`relative h-5 w-9 shrink-0 rounded-full border border-black transition-colors duration-150 dark:border-white ${on ? "bg-black dark:bg-white" : ""}`}>
        <motion.span
          initial={false}
          animate={{ x: on ? 16 : 0 }}
          transition={SPRING}
          className={`absolute left-[2px] top-[2px] size-3 rounded-full transition-colors duration-150 ${on ? "bg-white dark:bg-black" : "bg-black dark:bg-white"}`}
        />
      </span>
      {children}
    </PressDepth>
  );
}

// The pad's own button style, full width under a box (the settings, Request's
// lists): Close, or Back one step.
function FootButton({ icon, label, onClick, disabled, children }) {
  return (
    <PressDepth onClick={onClick} aria-label={label} disabled={disabled} wrapperClassName="w-full shrink-0" className="h-12! w-full gap-2! text-[14px]! font-semibold!">
      <Icon path={icon} className="size-[20px]" />
      {children}
    </PressDepth>
  );
}

// All three tabs mount the same menu in their pane: its box, and under it
// Close (`onClose`, back to what was under the settings) on the list, or
// Back, one step to the list, on a page under it (the backup mnemonic, the
// courier list, Claim tips). `handles`: the X handles linked, which the
// settings list (`SettingsList`'s `name`). `claim`: Claim tips, open as a
// page (`{ render, onBack }`, `render` taking what its Back up opens).
function WalletSettings({ actions, acceptCards, onCourierChanged, handles = null, claim = null, onClose }) {
  const view = useWalletView();
  const [page, setPage] = useState({ name: "settings", view });
  const open = (name) => setPage({ name, view });
  const name = claim ? "claim" : sameShown(page.view, view) ? page.name : "settings";
  const [courier, setCourier] = useState(() => wallet.courier());
  const [shareCard, setShareCard] = useState(null);
  useEffect(() => {
    let live = true;
    actions.shareCard().then(on => { if (live) setShareCard(on); }, () => {});
    return () => { live = false; };
  }, [actions, view]);
  const toggleShareCard = () => {
    if (shareCard === null) return;
    const next = !shareCard;
    setShareCard(next);
    actions.setShareCard(next).catch(() => setShareCard(!next));
  };
  const take = async (url) => {
    await wallet.setCourier(view, url);
    setCourier(wallet.courier());
    await onCourierChanged();
  };
  return (
    <>
      <BoxFrame view={name}>
        {name === "claim" ? (
          <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto">
            <section aria-label="Claim tips" className="flex flex-col gap-3 p-3.5">
              <h2 className="text-[14px] font-semibold">Claim tips</h2>
              {claim.render(() => open("backup"))}
            </section>
          </div>
        ) : name === "backup" ? (
          <BackupWords />
        ) : name === "courier" ? (
          <CourierList courier={courier} onPick={take} onAdd={async url => { await wallet.checkCourier(url); await take(url); }} />
        ) : (
          <SettingsList courier={courier} onCourier={() => open("courier")} acceptCards={acceptCards} onBackup={() => open("backup")} shareCard={shareCard} onShareCard={toggleShareCard} name={handles} />
        )}
      </BoxFrame>
      {name === "settings" ? (
        <FootButton icon={CLOSE_ICON} label="Close settings" onClick={onClose}>Close</FootButton>
      ) : (
        <FootButton icon={CHEVRON_LEFT_ICON} label="Back to settings" onClick={name === "claim" ? claim.onBack : () => open("settings")}>Back</FootButton>
      )}
    </>
  );
}

// A short message as the first row of a list card, above its rows: it opens
// to its height, so the rows move down with it, and closes the same way. A
// row like the others, in red for an error, with its × where it can be
// dismissed. `message`: `{ key, text, error, onDismiss, action }`, or none.
function CardMessage({ message }) {
  return (
    <div className="shrink-0">
      <AnimatePresence initial={false}>
        {message && (
          <Collapse key={message.key}>
            <div className="flex items-center gap-2 border-b border-black py-3 pl-3.5 pr-3 dark:border-white">
              <p role={message.error ? "alert" : "status"} className={`min-w-0 flex-1 text-[14px] font-medium leading-snug ${message.error ? "text-red-600 dark:text-red-400" : ""}`}>{message.text}</p>
              {message.action && (
                <PressDepth depth={2} onClick={message.action.onClick} className="h-8! shrink-0 text-[12px]!">{message.action.label}</PressDepth>
              )}
              {message.onDismiss && (
                <PressDepth depth={0} aria-label="Dismiss" onClick={message.onDismiss} className="h-8! w-8! shrink-0 border-0! px-0!">
                  <Icon path={CLOSE_ICON} className="size-[12px]" />
                </PressDepth>
              )}
            </div>
          </Collapse>
        )}
      </AnimatePresence>
    </div>
  );
}

// The contacts card's views with a name field: adding a contact, an
// introduction, a contact's page (rename, courier, requests sent).
const NAMED_VIEWS = ["add", "intro", "contact"];

// Shared contacts card. The balance header opens the public card. Add
// contact lives below the rows, and Contact list returns from either form.
// The host keeps the current view in panel. A tap on a contact opens
// its actions in place, one row at a time: Send, Request and Edit (its page, the
// "contact" view), the same on every tab; one still pending has them too.
// Request is greyed for a contact whose card names no courier: it takes no
// requests. `introductions` with no request come first, each opening its own
// view in the card to accept or dismiss; one that carries a request is
// Activity's. `faucet`: the faucet's row, `{ first, line, onSend, onRequest }`,
// first while it has something to pay and last otherwise, a contact too, with
// no Edit; its Request opens the faucet's page in a new tab instead of making
// a request. With `onPick` (Send, choosing a payee) a tap picks the contact
// at once, the faucet's pays its request, and the list ends in no +; a row
// names no courier there (nor that a contact has none, which only requests
// need), only its open requests or that it is still pending. With
// `onRequestPick` (Request's Ask contact) a tap asks the contact at once,
// and the list ends in no + either: a row names only the contact, one whose
// card names no courier greyed with why, and the one asked (`asked`, its
// id) reads Asked. `message` is
// the card's first row; a view's own takes its place while it shows.
// `allContacts`: every contact, which the form checks a new name against.
function ContactRows({ contacts, allContacts, inline = false, bottomDivider = false, introductions: all = [], sent = [], empty, faucet, message, panel, onPanel, nameField, actions, onSend, onRequest, onPick, onRequestPick, asked = null }) {
  // An introduction that carries a request is Activity's, among the history.
  const introductions = all.filter((intro) => !intro.requests.length);
  const [own, setOwn] = useState(null);
  const box = useBox();
  const [openId, setOpenId] = useState(null);
  useEffect(() => {
    setOwn(null);
    setOpenId(null);
  }, [panel.view]);
  const view = panel.view;
  const noMatches = !contacts.length && !introductions.length && !faucet;
  const toggle = (id) => () => setOpenId((now) => (now === id ? null : id));
  // Requests sent to a contact stay listed once settled; only open ones are counted.
  const openTo = (c) => sent.filter((r) => r.contact === c.id && r.state === "open").length;
  const picked = (key, title, meta, onClick) => (
    <li key={key} className="border-b border-black last:border-b-0 dark:border-white">
      <button
        type="button"
        onClick={onClick}
        disabled={!onClick}
        aria-label={onRequestPick ? `Ask ${title}` : `Pay ${title}`}
        aria-description={meta}
        className="wallet-contact-row flex w-full select-none flex-col items-start px-3.5 py-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 disabled:opacity-50 dark:focus-visible:bg-white/10 dark:active:bg-white/10"
        style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
      >
        <span className="w-full truncate text-[14px] font-medium">{title}</span>
        {meta && <span className="w-full truncate text-[12px]">{meta}</span>}
      </button>
    </li>
  );
  const faucetRow = faucet && onPick ? picked("faucet", "Faucet", faucet.line, faucet.onSend) : faucet && (
    <HistoryRow
      key="faucet"
      title="Faucet"
      meta={faucet.line}
      label="Faucet"
      open={openId === "faucet"}
      onToggle={toggle("faucet")}
      notes={<span className="text-[12px] leading-snug">Request opens the faucet&apos;s page in a new tab.</span>}
      actions={
        <>
          <BarAction icon={SEND_ICON} label="Send" name="Send to Faucet" onClick={faucet.onSend} disabled={!faucet.onSend} />
          <BarAction icon={OPEN_TAB_ICON} label="Request" name="Request from Faucet" onClick={faucet.onRequest} />
        </>
      }
    />
  );
  return (
    <div className={`flex min-h-0 flex-col overflow-hidden ${inline ? "" : `flex-1 ${box}`}`}>
      <CardMessage message={own ?? message} />
      <CardNotice />
      <div className={inline ? "no-scrollbar min-h-0 overflow-y-auto" : "relative min-h-0 flex-1"}>
        <AnimatePresence initial={false}>
          <Fade key={view === "add" ? "list" : view} className={inline ? "flex flex-col" : "absolute inset-0 flex flex-col"}>
            {view === "intro" ? (
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto p-3">
                <AddContact
                  introduction={panel.introduction}
                  contacts={allContacts}
                  nameField={nameField}
                  onMessage={setOwn}
                  onAccept={async (name) => {
                    await actions.acceptIntroduction(panel.introduction.mailbox, name);
                    onPanel({ view: "list" });
                  }}
                  onDismiss={async () => {
                    // The requests it carried when opened, none here: one
                    // that arrived since makes it Activity's, and the wallet
                    // refuses, deleting nothing.
                    await actions.dismissIntroduction(panel.introduction.mailbox, panel.introduction.requests.map((r) => r.hash));
                    onPanel({ view: "list" });
                  }}
                />
              </div>
            ) : view === "request" ? (
              <RequestDetail
                request={sent.find((r) => r.hash === panel.hash && r.contact === panel.contact.id) ?? { state: "cancelled", hash: panel.hash }}
                name={(allContacts.find((c) => c.id === panel.contact.id) ?? panel.contact).name}
                pending={(allContacts.find((c) => c.id === panel.contact.id) ?? panel.contact).pending}
                onCancel={() => actions.cancelRequest(panel.contact.id, panel.hash)}
              />
            ) : view === "contact" ? (
              <div className="no-scrollbar min-h-0 flex-1 overflow-y-auto p-3">
                <ContactDetail
                  contact={allContacts.find((c) => c.id === panel.contact.id) ?? panel.contact}
                  contacts={allContacts}
                  sent={sent.filter((r) => r.contact === panel.contact.id)}
                  courier={wallet.courier()}
                  nameField={nameField}
                  actions={actions}
                  onBack={() => onPanel({ view: "list" })}
                  onOpenRequest={(r) => onPanel({ view: "request", contact: panel.contact, hash: r.hash })}
                />
              </div>
            ) : (
              <div className="no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto">
      {introductions.map((intro) => (
        <div key={intro.mailbox} className="flex items-center gap-2 border-b border-black py-3 pl-3.5 pr-3 dark:border-white">
          <PressDepth
            depth={0}
            onClick={() => onPanel({ view: "intro", introduction: intro })}
            aria-label={`Review the introduction from ${shortAddress(intro.mailbox)}`}
            wrapperClassName="min-w-0 flex-1"
            className="wallet-contact-row h-auto! w-full flex-col! items-start! gap-0! border-0! px-0! text-left font-normal!"
          >
            <span className="w-full truncate text-[14px] font-medium">Someone wants to be your contact</span>
            <span className="w-full truncate text-[12px] tabular-nums">{[shortAddress(intro.mailbox), timeAgoAt(intro.timestamp)].filter(Boolean).join(" · ")}</span>
          </PressDepth>
        </div>
      ))}
      <ul className={`relative ${bottomDivider ? "border-current not-empty:border-b" : ""}`}>
        <AnimatePresence initial={false}>
          {faucet?.first && faucetRow}
          {contacts.map((c) => onRequestPick ? picked(c.id, c.name, !c.card_courier ? "Pays directly only: no requests" : asked === c.id ? "Asked" : null, c.card_courier && (() => onRequestPick(c))) : onPick ? picked(c.id, c.name, openTo(c) ? `${openTo(c)} open request${openTo(c) === 1 ? "" : "s"}` : c.pending ? "Added" : null, () => onPick(c)) : (
            <HistoryRow
              key={c.id}
              title={c.name}
              meta={!c.card_courier ? "Pays directly only: no requests" : openTo(c) ? `${openTo(c)} open request${openTo(c) === 1 ? "" : "s"}` : c.pending ? "Added" : hostOf(c.card_courier)}
              label={c.name}
              open={openId === c.id}
              onToggle={toggle(c.id)}
              actions={
                <>
                  <BarAction icon={SEND_ICON} label="Send" name={`Send to ${c.name}`} onClick={() => onSend(c)} />
                  <BarAction icon={QR_ICON} label="Request" name={`Request from ${c.name}`} onClick={() => onRequest(c)} disabled={!c.card_courier} />
                  <BarAction icon={EDIT_ICON} label="Edit" name={`Edit ${c.name}`} onClick={() => onPanel({ view: "contact", contact: c })} />
                </>
              }
            />
          ))}
          {faucet && !faucet.first && faucetRow}
        </AnimatePresence>
      </ul>
      {empty && noMatches ? (
        <EmptyState icon={PERSON_ICON}>No contacts yet. Add one with their contact card, or share yours so they can add you.</EmptyState>
      ) : noMatches ? (
        <EmptyState icon={PERSON_ICON}>No contact by that name</EmptyState>
      ) : null}
      {view === "add" ? (
        <div className="border-b border-black p-3 dark:border-white">
          <AddContact
            contacts={allContacts}
            initialCard={panel.card}
            nameField={nameField}
            onCancel={() => onPanel({ view: "list" })}
            onAdd={async (name, card) => {
              await actions.addContact(name, card);
              onPanel({ view: "list" });
            }}
          />
        </div>
      ) : !onPick && !onRequestPick && <AddArea label="Add contact" divider={!noMatches && !bottomDivider} onClick={() => onPanel({ view: "add" })} />}
              </div>
            )}
          </Fade>
        </AnimatePresence>
      </div>
    </div>
  );
}

// Settings, a page of Request: the courier the requests name (a page
// deeper), and Import, for the proof file a payer with no courier hands over.
// No notice shows in it: the settings say nothing of the activity.
function SettingsList({ courier, onCourier, acceptCards, onBackup, shareCard, onShareCard, name = null }) {
  const box = useBox();
  return (
    <div className={`no-scrollbar min-h-0 flex-1 overflow-y-auto ${box}`}>
      <div className="border-b border-black dark:border-white"><BackupWordsButton onClick={onBackup} /></div>
      {name && (
        // A column, so the rows' inline-flex faces sit on no line box and
        // stay clear of the divider under them.
        <div className="flex flex-col border-b border-black pb-1 dark:border-white">
          {name.links.length > 0 && (
            <p className="flex items-center gap-2 px-3.5 pt-3 text-[14px] font-semibold">
              <Icon path={PERSON_ICON} className="size-[20px]" />
              X handles
            </p>
          )}
          {name.links.map((entry) => (
            <PressDepth key={entry.id} depth={0} aria-label={`@${entry.handle}`} onClick={() => name.onOpen(entry)} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
              <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
                {`@${entry.handle}`}
                <Icon path={CHEVRON_RIGHT_ICON} className="size-[20px]" />
              </span>
              <span className="w-full truncate text-[12px]">{`Tips to @${entry.handle} arrive here`}</span>
            </PressDepth>
          ))}
          {!name.full && (
            <PressDepth depth={0} aria-label={name.links.length ? "Link another handle" : "Link X handle"} onClick={() => name.onOpen(null)} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
              <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
                <span className="flex items-center gap-2">
                  {name.links.length === 0 && <Icon path={PERSON_ICON} className="size-[20px]" />}
                  {name.links.length ? "Link another handle" : "Link X handle"}
                </span>
                <Icon path={CHEVRON_RIGHT_ICON} className="size-[20px]" />
              </span>
              <span className="w-full truncate text-[12px]">Sign in with X so tips to your handle come here</span>
            </PressDepth>
          )}
        </div>
      )}
      <div className="border-b border-black dark:border-white">
        <PressDepth depth={0} onClick={onCourier} wrapperClassName="w-full" className="h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal!">
          <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
            <span className="flex items-center gap-2">
              <Icon path={COURIER_ICON} className="size-[20px]" />
              Courier
            </span>
            <span className="flex items-center gap-1 text-[12px] font-normal">
              {courier.current ? hostOf(courier.current) : "No courier"}
              <Icon path={CHEVRON_RIGHT_ICON} className="size-[20px]" />
            </span>
          </span>
          <span className="w-full truncate text-[12px]">Where your requests say the proof should go</span>
        </PressDepth>
      </div>
      <div className="border-b border-black dark:border-white">
        <ImportProof />
      </div>
      <div className="flex flex-col items-start gap-1 border-b border-black pb-3 pl-2 pr-3.5 pt-1 dark:border-white">
        <Switch on={acceptCards.on} onClick={acceptCards.toggle} label="Accept contact cards with payments">
          Accept contact cards with payments
        </Switch>
        <p className="pl-[calc(0.5rem+1px)] text-[12px] leading-snug">A received payment that carries its payer’s contact card offers Add as contact. On by default.</p>
      </div>
      <div className="flex flex-col items-start gap-1 border-b border-black pb-3 pl-2 pr-3.5 pt-1 dark:border-white">
        <Switch on={shareCard === true} onClick={onShareCard} label="Attach my card by default">Attach my card by default</Switch>
        <p className="pl-[calc(0.5rem+1px)] text-[12px] leading-snug">Include your contact card by default when paying someone outside your contacts.</p>
      </div>
      <ThemeSetting />
    </div>
  );
}

// Light, Dark, or the device's (System): this browser's choice (theme.js).
function ThemeSetting() {
  const [theme, setTheme] = useState(readTheme);
  return (
    <div className="flex items-center justify-between gap-3 border-b border-black py-2.5 pl-3.5 pr-2.5 dark:border-white">
      <span className="text-[14px] font-medium">Appearance</span>
      <SegmentedControl
        label="Appearance"
        options={[{ value: "system", label: "System" }, { value: "light", label: "Light" }, { value: "dark", label: "Dark" }]}
        value={theme}
        onValueChange={(next) => {
          setTheme(next);
          saveTheme(next);
        }}
        className="w-52 shrink-0"
      />
    </div>
  );
}

// The add at the end of a list (the contacts, the couriers): the whole
// room the list leaves under its last row, 96 px at least, is one button,
// its + in the middle of that room and its label under it, so a tap
// anywhere there adds; a long list scrolls to it. `divider`: a line over
// it, where the row above draws none.
function AddArea({ label, divider = false, disabled = false, onClick }) {
  return (
    <button type="button" onClick={onClick} disabled={disabled}
      className={`flex min-h-24 w-full flex-1 select-none flex-col items-center justify-center gap-1 outline-none focus-visible:bg-black/5 active:bg-black/5 disabled:opacity-50 dark:focus-visible:bg-white/10 dark:active:bg-white/10 ${divider ? "border-t border-black dark:border-white" : ""}`}
      style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}>
      <Icon path={ADD_ICON} className="size-6" />
      <span className={HINT}>{label}</span>
    </button>
  );
}

// The couriers known to this browser, the current one inverted: this
// network's, any added here, and none, when each payer hands the proof
// over as a file, for Import. + under the last one opens the form to add
// one beneath them, in the same scrolling box, its field focused in the tap
// that opens it; Cancel closes it, back to +.
function CourierList({ courier, onPick, onAdd }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [adding, setAdding] = useState(false);
  const field = useRef(null);
  const box = useBox();
  const openAdd = () => {
    flushSync(() => setAdding(true));
    field.current?.focus({ preventScroll: true });
    field.current?.scrollIntoView?.({ block: "nearest" });
  };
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
          className={`h-auto! w-full flex-col! items-start! gap-0! border-0! px-3.5! py-3! text-left font-normal! ${on ? "bg-black! text-white! dark:bg-white! dark:text-black!" : ""}`}
        >
          <span className="flex w-full items-center justify-between gap-2 text-[14px] font-medium">
            <span className="truncate">{title}</span>
            {on && <Icon path={CHECK_ICON} className="size-[20px] shrink-0" />}
          </span>
          {hint && <span className="w-full truncate text-[12px]">{hint}</span>}
        </PressDepth>
      </div>
    );
  };
  return (
    <div className={`no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto ${box}`}>
      {courier.standard && <Row value={courier.standard} title={hostOf(courier.standard)} hint="This network's" />}
      {others.map((c) => (
        <Row key={c} value={c} title={hostOf(c)} />
      ))}
      <Row value={null} title="No courier" hint="Payers hand proofs over as files" />
      {error && <p className="px-3 py-2 text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      {adding ? (
        <div className="border-b border-black p-3 dark:border-white">
          <AddCourier
            inputRef={field}
            onCancel={() => setAdding(false)}
            onAdd={async (url) => {
              await onAdd(url);
              setAdding(false);
            }}
          />
        </div>
      ) : (
        <AddArea label="Add courier" disabled={busy} onClick={openAdd} />
      )}
    </div>
  );
}

// Add a courier, under the courier list: its URL, checked to answer as one
// before it is taken, with Paste at the field's end; Cancel and Add share the
// width under it.
function AddCourier({ inputRef, onAdd, onCancel }) {
  const [url, setUrl] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const type = (value) => {
    setUrl(value);
    setError("");
  };
  const paste = async () => {
    try {
      type((await navigator.clipboard.readText()).trim());
    } catch {}
  };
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
      <FloatingLabelInput
        inputRef={inputRef}
        label="Courier URL"
        value={url}
        onChange={type}
        type="url"
        autoComplete="off"
        hint={error}
        invalid={!!error}
        trailing={navigator.clipboard?.readText && (
          <PressDepth depth={0} type="button" aria-label="Paste a courier URL" onClick={paste} className="h-8! w-8! border-0! px-0!">
            <Icon path={PASTE_ICON} className="size-[16px]" />
          </PressDepth>
        )}
      />
      <div className="grid grid-cols-2 gap-2.5 pt-2">
        <PressDepth type="button" onClick={onCancel} aria-label="Cancel adding a courier" wrapperClassName="w-full" className="h-11! w-full">
          Cancel
        </PressDepth>
        <PressDepth type="submit" disabled={busy || !url.trim()} wrapperClassName="w-full" className="h-11! w-full">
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
// gift was paid to, over the whole screen as Request's code is: "Gift of" and
// the amount, the code, and Copy, Share (where the device shares) and Take
// back as text under it. Whoever holds the link can take the coins, and the
// giver can still spend them until it is taken. A tap anywhere but an
// action, or Escape, closes it.
// A gift link this wallet gave (a latest send), over Send's card: its
// amount, when, whether it was claimed, in words, and while it waits Show
// QR (its code over the whole screen), Copy link, Share (where the device
// has a share sheet) and Take back, which asks first ("Keep it" or "Take
// back" again) and stays here, saying it is under way, then Taken back or
// why not (`takeBack`).
function GiftDetail({ link, amount, created, price, given, canTakeBack, takeBack, onTakeBack, onShowQr }) {
  const [confirming, setConfirming] = useState(false);
  const { copy, status: copied } = useCopyToClipboard();
  const [shareError, setShareError] = useState("");
  const back = takeBack === "done";
  const claimed = given?.status === "claimed";
  const waiting = !claimed && !back && takeBack !== "busy";
  const status = back ? "Taken back: the coins are yours again" : takeBack === "busy" ? "Taking it back…" : claimed ? "Claimed" : "Not claimed yet";
  const share = async () => {
    try {
      await navigator.share({ url: link });
    } catch (error) {
      if (error.name !== "AbortError") setShareError(uiError(error, "Could not share"));
    }
  };
  return (
    <div className="no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto">
      <div className="flex flex-col items-center gap-1 border-b border-black px-4 py-5 text-center dark:border-white">
        <p className="text-[14px]">Gift link</p>
        <p className={`text-[36px] font-semibold leading-tight tracking-tight tabular-nums ${back ? "line-through" : ""}`}>{formatBtc(amount)}</p>
        <p className="text-[13px]">{formatUsd(amount, price) || ""}</p>
      </div>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 border-b border-black px-4 py-3 text-[14px] dark:border-white">
        <dt className="font-semibold">Made</dt><dd>{created ? timeAgo(created) : "At an unknown time"}</dd>
        <dt className="font-semibold">Status</dt><dd role="status">{status}</dd>
      </dl>
      {waiting && (
        <>
          <p className="border-b border-black px-4 py-3 text-[13px] leading-snug dark:border-white">Anyone with this link can claim the gift.</p>
          <div className="flex flex-wrap items-center justify-center gap-x-4 border-b border-black px-2 py-1.5 dark:border-white">
            <TextAction icon={SHOW_QR_ICON} onClick={onShowQr}>Show QR</TextAction>
            <TextAction icon={copied === "copied" ? CHECK_ICON : COPY_ICON} onClick={() => copy(link)}>{copied === "copied" ? "Copied" : "Copy link"}</TextAction>
            {navigator.share && <TextAction icon={SHARE_ICON} onClick={share}>Share</TextAction>}
          </div>
        </>
      )}
      {waiting && canTakeBack && (
        <div className="flex flex-col gap-2 px-4 py-3">
          {confirming ? (
            <>
              <p className="text-[13px] leading-snug">Take back this gift? Its link stops working and the coins come back to you.</p>
              <div className="grid grid-cols-2 gap-2.5">
                <PressDepth onClick={() => setConfirming(false)} wrapperClassName="w-full" className="h-11! w-full">Keep it</PressDepth>
                <PressDepth onClick={() => { setConfirming(false); onTakeBack(); }} aria-label="Confirm taking back the gift" wrapperClassName="w-full" className="h-11! w-full">Take back</PressDepth>
              </div>
            </>
          ) : (
            <PressDepth onClick={() => setConfirming(true)} wrapperClassName="w-full" className="h-11! w-full gap-2!">
              <Icon path={RESEND_ICON} className="size-[18px]" />
              Take back
            </PressDepth>
          )}
        </div>
      )}
      {(takeBack === "failed" || shareError) && (
        <p role="alert" className="px-4 py-3 text-[13px] leading-snug text-red-600 dark:text-red-400">{shareError || "Could not take the gift back. Check Activity before trying again."}</p>
      )}
    </div>
  );
}

function GiftQr({ link, amount, price, claimed, onTakeBack, onClose }) {
  const [confirming, setConfirming] = useState(false);
  const { copy, status: copyStatus } = useCopyToClipboard();
  const [status, setStatus] = useState("");

  const share = async () => {
    try {
      await navigator.share({ url: link });
    } catch (error) {
      if (error.name !== "AbortError") setStatus(uiError(error, "Could not share"));
    }
  };
  const copyLink = () => copy(link);
  return (
    <FullscreenCard label="Gift QR code" onClose={onClose}>
      <div className="flex shrink-0 flex-col items-center gap-1 tabular-nums">
        <h2 className="pb-11 text-[20px] font-medium">Gift of</h2>
        <span className="text-[44px] font-semibold leading-none tracking-tight">{formatBtc(amount)}</span>
        <span className="h-5 text-[14px]">{formatUsd(amount, price) || ""}</span>
      </div>
      <p role={status ? "alert" : "status"} className={`min-h-10 px-4 pt-2 text-center text-[13px] ${status ? "text-red-600 dark:text-red-400" : ""}`}>
        {claimed ? "This gift was already received." : status || "Anyone with this link can claim the gift."}
      </p>
      {!claimed && (
        <div className="flex aspect-[10/11] w-full flex-col">
          <QrPanel text={link} label="Copy gift QR link" onClick={copyLink}>
            {confirming && onTakeBack ? (
              <>
                <TextAction icon={CLOSE_ICON} onClick={() => setConfirming(false)}>Cancel</TextAction>
                <TextAction icon={RESEND_ICON} onClick={onTakeBack}>Confirm take back</TextAction>
              </>
            ) : (
              <>
                <TextAction icon={copyStatus === "copied" ? CHECK_ICON : COPY_ICON} label="Copy link" onClick={copyLink}>
                  {copyStatus === "copied" ? "Copied" : copyStatus === "error" ? "Retry copy" : "Copy"}
                </TextAction>
                {navigator.share && <TextAction icon={SHARE_ICON} onClick={share}>Share</TextAction>}
                {onTakeBack && <TextAction icon={RESEND_ICON} onClick={() => setConfirming(true)}>Take back</TextAction>}
              </>
            )}
          </QrPanel>
        </div>
      )}
    </FullscreenCard>
  );
}

// The receiver's side of a gift, opened from the giver's link: the wallet
// screen shows at once. A browser that has a wallet keeps it, and the gift
// account is swept into it, as an ordinary payment that needs the publisher.
// With none, the landing asks first, and `create` makes the wallet and then
// sweeps. A gift link pasted into Send is swept the same way, by `take`,
// into the wallet of Send's view (`view`); one opened is swept into the
// wallet open once it has opened, and the claim is that wallet's alone.
// Returns the banner text, or null, and these.
function useGift() {
  const [notice, setNotice] = useState(giftLink && !freshGift ? { title: "Opening your gift" } : null);

  const take = async (secret, view = null, takingBack = false) => {
    setNotice({ title: takingBack ? "Taking back the gift" : "Opening your gift" });
    try {
      await opened;
      const claimer = view ?? (await wallet.getBalance()).view;
      const { alreadyReceived } = await wallet.claimGift(claimer, secret, (stage) =>
        stage === "saved" ? (keptLandingGift() === secret && keepLandingGift(null), giftFromLink(location.href) === secret && clearProtocolPayload(["gift"])) : setNotice(
          stage === "waiting"
            ? {
                title: takingBack ? "Waiting to take back the gift" : "Waiting for your gift",
                description: "Your wallet will keep trying while it waits for the payment or proof.",
              }
            : stage === "receiving"
              ? { title: takingBack ? "Verifying the returned gift" : "Verifying your gift" }
              : { title: takingBack ? "Returning the gift to your wallet" : "Moving your gift into your wallet" },
        ),
      );
      if (keptLandingGift() === secret) keepLandingGift(null);
      setNotice({ title: alreadyReceived ? "This gift was already received" : takingBack ? "Gift returned to your wallet" : "Gift received" });
      return true;
    } catch (e) {
      setNotice({ title: takingBack ? "Could not take back the gift" : "Gift not received", description: uiError(e, "Could not open the gift") });
      return false;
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
  useEffect(() => {
    if (status === "claimed") keepLandingGift(null);
  }, [status]);
  return (
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">
        {status === "claimed" ? "This gift was already received" : status === "ready" ? `You've been sent ${formatBtc(gift.amount)}` : "You've been sent a gift"}
      </h1>
      {status === "claimed" && (
        <PressDepth onClick={() => { keepLandingGift(null); location.assign(`${location.origin}${location.pathname}`); }} className="h-11! w-full text-[15px]!">
          Open the app
        </PressDepth>
      )}
      {status === "not_ready" && (
        <>
          <p className="text-center text-[12px] leading-snug">This gift isn't ready yet, try again in a minute.</p>
          <PressDepth onClick={() => setAsks((n) => n + 1)} className="h-11! w-full text-[15px]!">
            Retry
          </PressDepth>
        </>
      )}
      {status === "ready" && inApp && (
        <p className="text-center text-[12px] leading-snug">
          This page opened inside the messenger. A wallet created here can be lost, along with the gift.
          {!android && " Tap Open in browser, then choose Safari in the sheet."}
        </p>
      )}
      {status === "ready" && (
        <AnimatePresence initial={false} mode="popLayout">
          <motion.div key={have ? "have" : "choose"} {...FADE} className="flex flex-col gap-3">
            {have ? (
              <>
                <p className="text-center text-[12px] leading-snug">Copy the link, then open your wallet in your browser, go to Send and paste it there.</p>
                <CopyPress value={giftUrl(secret)} label="Copy link" wrapperClassName="w-full" className="h-11! w-full text-[15px]!" />
                <BackAction onClick={() => setHave(false)} />
              </>
            ) : (
              <>
                {inApp && (
                  <PressDepth onClick={openInBrowser} className="h-11! w-full text-[15px]!">
                    Open in browser
                  </PressDepth>
                )}
                <PressDepth onClick={() => setHave(true)} className="h-11! w-full text-[15px]!">
                  I have a wallet on this device
                </PressDepth>
                <PressDepth onClick={onCreate} className="h-11! w-full text-[15px]!">
                  Create a new wallet here
                </PressDepth>
                {copied && <p className="text-center text-[12px] leading-snug">Link copied. Open your browser and paste it there.</p>}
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
      <p className="text-[12px] leading-relaxed text-black dark:text-white">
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
      {error && <p className="text-[12px] text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}

// The backup mnemonic, the wallet's 12 words read from its keyfile, a page
// of the settings (Hold for backup opens it): what the backup is, then the
// words centred in the room left, then Copy mnemonic and Save wallet file
// side by side. With the encrypted backup they restore the wallet; the
// wallet file restores it without the backup, as of when it was saved.
// Words that cannot be read are said so in their place.
//
// They are the words of the wallet the hold was made in (the view it was
// made under), and Save wallet file saves that wallet's file: another
// installed since refuses both, and the backup view closes for it.
function BackupWords() {
  const [held] = useState(useWalletView());
  const [words, setWords] = useState(null);
  const [error, setError] = useState("");
  // Why the file just saved may be behind: its app data could not be
  // brought level (`saveKeyfile`'s `stale`), or it could not be saved.
  const [fileNote, setFileNote] = useState(null);
  const saveFile = async () => {
    setFileNote(null);
    try {
      const { handed, stale } = await wallet.saveKeyfile(held);
      if (handed && stale === "both") setFileNote("Gift records this browser could not save yet, and more unclaimed gift links than a file holds, leave some links out of it. Free some browser storage so this wallet's gift records can finish restoring, send unclaimed links or paste one into Send to take its coins back, then save it again.");
      else if (handed && stale === "carried") setFileNote("Gift records this browser could not save yet fill this file, so some unclaimed gift links are left out of it. Free some browser storage so this wallet's gift records can finish restoring, then save it again.");
      else if (handed && stale === "budget") setFileNote("This wallet has more unclaimed gift links than a file holds, so some are left out of it. Send them, or take back those no longer needed (Take back in Activity, or paste one into Send), then save it again.");
      else if (handed && stale) setFileNote("This file may not hold your newest gift links and labels. Free some browser storage, then save it again.");
    } catch (e) {
      setFileNote(uiError(e, "Could not save the wallet file"));
    }
  };
  const { copy, status } = useCopyToClipboard();
  // Focus starts on the words as they open, for a keyboard or a screen reader.
  const shown = useRef(null);
  useEffect(() => {
    let live = true;
    shown.current?.focus({ preventScroll: true });
    opened.then(() => wallet.backupWords(held)).then(
      (mnemonic) => live && setWords(mnemonic.split(" ")),
      () => live && setError("Could not read the backup mnemonic"),
    );
    return () => void (live = false);
  }, []);
  return (
    <section ref={shown} tabIndex={-1} aria-label="Your backup mnemonic" className="no-scrollbar flex min-h-0 flex-1 flex-col overflow-y-auto outline-none">
      <div className="flex flex-col gap-2 px-3.5 pt-3.5">
        <p className="text-[12px] leading-snug">Your wallet is backed up automatically and encrypted on this network’s backup server. Your backup mnemonic restores it.</p>
        <p className="text-[12px] leading-snug">A wallet file is also available, but it becomes outdated after each ratchet.</p>
        <p className="text-[13px] font-bold leading-snug">Always write down your backup mnemonic. Anyone who has it can spend this wallet.</p>
      </div>
      <div className="flex min-h-0 flex-1 flex-col justify-center px-4 py-3">
        {error && <p role="alert" className="text-center text-[12px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
        {words && <MnemonicInput words={words} onChange={() => {}} readOnly />}
      </div>
      {fileNote && <p role="alert" className="px-3.5 text-[12px] leading-snug text-red-600 dark:text-red-400">{fileNote}</p>}
      <div className="grid shrink-0 grid-cols-2 gap-2.5 px-3 pb-3.5 pt-3">
        <PressDepth onClick={() => copy(words.join(" "))} disabled={!words} wrapperClassName="w-full" className="h-11! w-full">
          <Swap id={status} className="gap-2">
            <Icon path={status === "copied" ? CHECK_ICON : COPY_ICON} className="size-[18px]" />
            {status === "copied" ? "Copied" : "Copy mnemonic"}
          </Swap>
        </PressDepth>
        <PressDepth onClick={saveFile} wrapperClassName="w-full" className="h-11! w-full gap-2!">
          <Icon path={DOWNLOAD_ICON} className="size-[18px]" />
          Save wallet file
        </PressDepth>
      </div>
    </section>
  );
}

// The question a wallet restored here is asked once (tips.js,
// `RESTORE_KEY`): the X handles it linked, in one field, separated by
// commas or spaces as a pasted tip list is, each with or without its `@`
// (`typedHandles`, refused here when one is not a handle), or none. It has
// no ×: it is answered one way or the other, or, once an answer could not
// be saved (`onAnswer` rejects with the words to show), put off for this
// page with Not now (`onDefer`). `onAnswer` gets the handles, lowercase, or
// null. `unsaved`: the question itself is held by this page, not saved,
// which it says.
function RestoreHandle({ onAnswer, onDefer, unsaved = false }) {
  const [typed, setTyped] = useState("");
  const [error, setError] = useState("");
  // An answer could not be saved: Not now puts the question off for this
  // page, which asks it again after a reload.
  const [deferrable, setDeferrable] = useState(false);
  const [busy, setBusy] = useState(false);
  const answer = async (handle) => {
    setBusy(true);
    setError("");
    try {
      await onAnswer(handle);
    } catch (e) {
      setError(e?.message || RESTORE_SAVE_FAILED);
      setDeferrable(true);
    } finally { setBusy(false); }
  };
  const find = () => {
    const { handles, invalid, tooMany } = typedHandles(typed);
    if (invalid.length || !handles.length) return setError(namesErrorMessage({ namesCode: "handle" }));
    if (tooMany) return setError(RESTORE_TOO_MANY);
    answer(handles);
  };
  return (
    <div className="flex flex-col gap-3">
      <p className="text-[13px] leading-snug">If you linked X handles to this wallet, enter them so tips sent to them are found again. Separate several with commas or spaces.</p>
      {unsaved && <p className="text-[13px] leading-snug text-black/60 dark:text-white/60">{RESTORE_UNSAVED}</p>}
      <form onSubmit={(event) => { event.preventDefault(); if (!busy) find(); }}>
        <label className="flex h-10 items-center gap-1.5 rounded-[10px] border-2 border-black bg-white px-3 dark:border-white dark:bg-black">
          <XLogo className="size-[14px] shrink-0" />
          <span className="text-[14px] font-semibold">@</span>
          <input
            aria-label="X handles"
            value={typed}
            onChange={(event) => { setError(""); setTyped(event.target.value); }}
            autoComplete="off"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            enterKeyHint="go"
            placeholder="handle"
            className="min-w-0 flex-1 bg-transparent text-[14px] text-black outline-none placeholder:text-black/40 dark:text-white dark:placeholder:text-white/40"
          />
        </label>
      </form>
      {error && <p role="alert" className="text-[13px] leading-snug text-red-600 dark:text-red-400">{error}</p>}
      <div className="flex gap-2">
        <PressDepth onClick={find} disabled={busy}>Find my tips</PressDepth>
        <PressDepth onClick={() => answer(null)} disabled={busy}>I didn't link one</PressDepth>
        {deferrable && <PressDepth onClick={onDefer} disabled={busy}>Not now</PressDepth>}
      </div>
    </div>
  );
}

// One action of a row's expansion: an icon over a 12 px label, the same width
// as its neighbours. `name` is its accessible name where the label is short.
// The primary action is filled.
function BarAction({ icon, label, name, onClick, disabled, primary }) {
  return (
    <PressDepth
      depth={2}
      onClick={onClick}
      disabled={disabled}
      aria-label={name}
      wrapperClassName="min-w-0 flex-1"
      className={`h-auto! w-full flex-col! gap-1! px-1! py-2! text-[12px]! font-normal! ${primary ? "bg-black! text-white! dark:bg-white! dark:text-black!" : ""}`}
    >
      <Icon path={icon} className="size-[16px]" />
      <span className="w-full truncate text-center">{label}</span>
    </PressDepth>
  );
}

// Copy a gift's link, from its row's action bar; it says when it copied.
function CopyLinkAction({ value, disabled }) {
  const { copy, status } = useCopyToClipboard();
  return (
    <BarAction
      icon={status === "copied" ? CHECK_ICON : COPY_ICON}
      label={status === "copied" ? "Copied" : status === "error" ? "Failed" : "Copy link"}
      name="Gift link"
      onClick={() => copy(value)}
      disabled={disabled}
    />
  );
}

// A local name for a payee that is not a contact, in the expansion of a
// payment sent to it. It is kept with the wallet's payees, never as a
// contact; empty, it takes the name away. `field`: its field, which the tap
// that opens the form focuses.
function NameForm({ current, field, onSave, onDone }) {
  const [value, setValue] = useState(current ?? "");
  const save = (text) => {
    onSave(text.trim());
    onDone();
  };
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        save(value);
      }}
      className="flex flex-col gap-2"
    >
      <FloatingLabelInput label="Name" value={value} inputRef={field} onChange={setValue} maxLength={40} autoComplete="off" hintRow={false} />
      <div className="flex justify-end gap-2">
        {current && (
          <PressDepth depth={2} onClick={() => save("")} className="h-8! text-[12px]!">
            Remove name
          </PressDepth>
        )}
        <PressDepth depth={2} onClick={onDone} className="h-8! text-[12px]!">
          Cancel
        </PressDepth>
        <PressDepth depth={2} type="submit" disabled={!value.trim()} className="h-8! text-[12px]!">
          Save
        </PressDepth>
      </div>
    </form>
  );
}

// A history row: its title and one meta line on the left, what it is worth
// (or its state) on the right, the same height whatever the kind. A tap opens
// its `actions` in place (`open`, one row at a time) below a line: `notes`
// first, then an action bar, and under it `slide`, the slide that pays where a
// row can be paid at once. A row with nothing to do is not tappable. The
// expansion's height animates, and the row comes into view if it opened
// below the history's edge.
function HistoryRow({ ref, avatar, title, meta, right, label, current, muted, open, onToggle, onPress, notes, actions, sideActions, form, slide }) {
  const li = useRef(null);
  const setRef = (el) => {
    li.current = el;
    if (typeof ref === "function") ref(el);
    else if (ref) ref.current = el;
  };
  // A row with something to say but nothing to do still opens, to say it.
  const expandable = Boolean(actions || sideActions || notes);
  const content = (
    <>
      {avatar}
      <div className="min-w-0 flex-1">
        <div className={`truncate text-[14px] font-medium transition-opacity ${muted ? "opacity-60" : ""}`}>{title}</div>
        <div className={`truncate text-[12px] transition-opacity ${muted ? "opacity-80" : ""}`}>{meta || " "}</div>
      </div>
      {!sideActions && <div className={`shrink-0 text-right tabular-nums transition-opacity ${muted ? "opacity-60" : ""}`}>{right}</div>}
    </>
  );
  const reveal = (behavior = "smooth") => {
    const row = li.current;
    const scroller = row?.closest(".overflow-y-auto");
    if (!scroller) return;
    const shown = scroller.getBoundingClientRect();
    const at = row.getBoundingClientRect();
    if (at.bottom > shown.bottom) scroller.scrollBy({ top: at.bottom - shown.bottom, behavior });
    else if (at.top < shown.top) scroller.scrollBy({ top: at.top - shown.top, behavior });
  };
  // While a part opens, the box scrolls with it frame by frame, so its
  // actions come into view as they appear rather than after; closing
  // scrolls nothing.
  const heights = useRef({});
  const follow = (part) => (latest) => {
    const height = parseFloat(latest.height);
    if (height > (heights.current[part] ?? 0)) reveal("instant");
    heights.current[part] = height || 0;
  };
  return (
    <motion.li
      ref={setRef}
      // A row's height opens as it fades in and closes as it fades out, so
      // the rows below follow it down and up instead of sliding under it.
      initial={{ opacity: 0, height: 0, overflow: "hidden" }}
      animate={{ opacity: 1, height: "auto", transition: { height: SPRING, opacity: IN }, transitionEnd: { overflow: "visible" } }}
      exit={{ opacity: 0, height: 0, overflow: "hidden", transition: { height: SPRING, opacity: OUT } }}
      className={`border-b border-black last:border-b-0 dark:border-white ${sideActions ? "flex items-center" : ""}`}
    >
      {expandable || onPress ? (
        <button
          type="button"
          onClick={() => {
            onPress?.();
            if (expandable) onToggle();
          }}
          aria-expanded={expandable ? open : undefined}
          aria-label={label}
          aria-current={current ? "true" : undefined}
          className="flex min-w-0 w-full select-none items-start justify-between gap-3 px-3.5 py-3 text-left outline-none focus-visible:bg-black/5 active:bg-black/5 dark:focus-visible:bg-white/10 dark:active:bg-white/10"
          style={{ touchAction: "manipulation", WebkitTapHighlightColor: "transparent" }}
        >
          {content}
        </button>
      ) : (
        <div className="flex items-start justify-between gap-3 px-3.5 py-3">{content}</div>
      )}
      {!open && sideActions && right}
      {open && sideActions && <div className="flex w-24 shrink-0 gap-1 pr-1">{sideActions}</div>}
      <AnimatePresence initial={false}>
        {(actions || notes) && open && (
          <motion.div
            initial={{ height: 0, opacity: 0 }}
            animate={{ height: "auto", opacity: 1, transition: { height: SPRING, opacity: IN } }}
            exit={{ height: 0, opacity: 0, transition: { height: SPRING, opacity: OUT } }}
            onUpdate={follow("open")}
            onAnimationComplete={(state) => state.height === "auto" && reveal()}
            style={{ overflow: "hidden" }}
          >
            <div className="flex flex-col gap-2 border-t border-dotted border-black p-3 dark:border-white">
              {notes}
              <AnimatePresence initial={false}>
                {form && (
                  <motion.div
                    initial={{ height: 0, opacity: 0 }}
                    animate={{ height: "auto", opacity: 1, transition: { height: SPRING, opacity: IN } }}
                    exit={{ height: 0, opacity: 0, transition: { height: SPRING, opacity: OUT } }}
                    onUpdate={follow("form")}
                    onAnimationComplete={(state) => state.height === "auto" && reveal()}
                    style={{ overflow: "hidden" }}
                  >
                    {/* Padding inside the clip, so the field's ring is not cut. */}
                    <div className="p-0.5">{form}</div>
                  </motion.div>
                )}
              </AnimatePresence>
              {actions && <div className="flex gap-2">{actions}</div>}
              {slide}
            </div>
          </motion.div>
        )}
      </AnimatePresence>
    </motion.li>
  );
}

const SEND_ICON = "M120-160v-640l760 320-760 320Zm80-120 474-200-474-200v140l240 60-240 60v140Zm0 0v-400 400Z";
const UNLOCK_ICON = "M240-640h360v-80q0-50-35-85t-85-35q-50 0-85 35t-35 85h-80q0-83 58.5-141.5T480-920q83 0 141.5 58.5T680-720v80h40q33 0 56.5 23.5T800-560v400q0 33-23.5 56.5T720-80H240q-33 0-56.5-23.5T160-160v-400q0-33 23.5-56.5T240-640Zm0 480h480v-400H240v400Zm240-120q33 0 56.5-23.5T560-360q0-33-23.5-56.5T480-440q-33 0-56.5 23.5T400-360q0 33 23.5 56.5T480-280ZM240-160v-400 400Z";

const amountOf = (text, tone = "") => <div className={`text-[14px] font-medium ${tone}`}>{text}</div>;
const subOf = (text, tone = "") => <div className={`text-[12px] ${tone}`}>{text}</div>;

// A request asked: Show QR opens it on Request. It stays in the history, as
// a payment to it can still arrive.
function requestRow(entry, { status, onShow }) {
  const state = requestState(status);
  return {
    title: state === "Paid" ? "Request paid" : "You requested",
    meta: [timeAgo(entry.created), entry.memo].filter(Boolean).join(" · "),
    right: (
      <>
        {amountOf(entry.amount ? formatBtc(entry.amount) : "Any amount")}
        {subOf(<Swap id={state}>{state}</Swap>)}
      </>
    ),
    actions: <BarAction icon={SHOW_QR_ICON} label="Show QR" name="Show this request" onClick={onShow} />,
  };
}

// The ask of the faucet, among the history, until its payment shows there
// instead: Queued once the faucet has it, and Not queued, with why and
// Retry, when it never got there. Queued asks and recovery requests stay
// retryable: the faucet can lose an unpaid queue or stop proof delivery.
// A queued ask whose payment has not arrived after a few minutes reads
// No payment yet rather than Queued, so a stalled ask does not look fine.
// What the state means is in the expansion, above Retry. A row with nothing
// to retry opens only where it has something to say that its state on the
// right does not: why it failed, or why this browser cannot submit.
function useFaucetRow(entry, { busy, welcomeAvailable, coordinationAvailable, onRetry }) {
  const failed = entry.state === "failed";
  const recovering = entry.state === "recovering";
  const queued = entry.state === "queued";
  useFaucetStalled([entry]);
  const stalled = faucetAskStalled(entry);
  const uncertain = coordinationAvailable && faucetAskIsUncertain(entry, busy);
  const interrupted = entry.state === "interrupted" || (uncertain && !entry.provider);
  const restart = uncertain && entry.provider;
  const state = !coordinationAvailable && entry.state === "asked" ? "Submission unavailable" : restart ? (entry.claim ? "Claim not finished" : "Sign-in not finished") : interrupted ? "Check request" : failed ? "Not queued" : recovering ? "Recovery requested" : stalled ? "No payment yet" : entry.state === "queued" ? "Queued" : "Asking…";
  const note = "text-[12px] leading-snug";
  const retryable = coordinationAvailable && (failed || recovering || queued || interrupted || restart) && (!entry.unavailable || welcomeAvailable);
  return {
    title: "Asked Faucet",
    meta: timeAgo(entry.created),
    right: (
      <>
        {entry.amount ? amountOf(formatBtc(entry.amount)) : null}
        {subOf(<Swap id={state}>{state}</Swap>, failed ? "text-red-600 dark:text-red-400" : "")}
      </>
    ),
    notes: (retryable || !coordinationAvailable || (failed && entry.note)) && (
      <>
        {!coordinationAvailable && <span className={note}>Use HTTPS and an up-to-date browser to submit faucet requests.</span>}
        {failed && entry.note && <span className={`${note} text-red-600 dark:text-red-400`}>{entry.note}</span>}
        {interrupted && <span className={note}>Retry checks the same request; its payment may still arrive.</span>}
        {restart && <span className={note}>Ask again to continue.</span>}
        {queued && <span className={note}>{stalled ? "The payment hasn't arrived yet. Retry to ask the faucet again." : "Retry if the payment does not arrive; an earlier payment may still arrive."}</span>}
      </>
    ),
    actions: retryable ? <BarAction icon={RESEND_ICON} label={restart ? "Ask again" : "Retry"} onClick={onRetry} disabled={busy} /> : null,
  };
}

// A request between this wallet and a contact, among the history, with how it
// ended: a request sent reads "You asked <Name>" (Cancel while open, once the
// contact has accepted: no `onCancel` while it is pending) and a
// request received "<Name> requests" (Pay, or Decline, which tells them, while
// open). One that ended unpaid is greyed and says so, with nothing to do: it
// stays in the history as the record of how it ended. A sent request that
// was paid has no row of its own: the payment's row says so.
function contactRequestRow(row, { payment, onPay, onDecline, onCancel }) {
  const amount = row.amount ? formatBtc(row.amount) : "Any amount";
  // Being paid from its row (`payment`, see `payFromRow`): nothing to pay
  // again until that payment is known not to have been made.
  const sending = payment === "sending";
  const label = sending ? "Sending" : row.state === "open" && payment?.refused ? "Not sent" : row.label;
  const actions = row.muted || row.state !== "open" ? null : row.kind === "sent" ? (
    onCancel && <BarAction icon={CLOSE_ICON} label="Cancel request" name={`Cancel the request for ${amount}`} onClick={onCancel} />
  ) : (
    <>
      <BarAction icon={CLOSE_ICON} label="Decline" name="Decline this request" onClick={onDecline} />
      {row.request && <BarAction icon={SEND_ICON} label={sending ? "Sending…" : "Pay"} name="Pay this request" onClick={onPay} disabled={sending} primary />}
    </>
  );
  return {
    title: requestTitle(row),
    meta: [timeAgo(row.created), requestMeta(row)].filter(Boolean).join(" · "),
    muted: row.muted,
    right: (
      <>
        {amountOf(amount, row.muted ? "line-through" : "")}
        {subOf(<Swap id={label}>{label}</Swap>)}
      </>
    ),
    notes: row.state === "open" && payment?.refused ? <NotSent reason={payment.refused} /> : null,
    actions,
  };
}

function SentRequestHistoryRow({ row, onCancel, ...common }) {
  const present = useIsPresent();
  const request = present && row.state === "open" ? row.request : null;
  const offered = useOffered(request);
  const { copy, status } = useCopyToClipboard();
  const details = contactRequestRow(row, { onCancel });
  return (
    <HistoryRow {...common} {...details}
      meta={status === "copied" ? <span role="status">Copied</span> : details.meta}
      label={request ? `${details.title}, copy request` : undefined}
      onPress={request ? () => handOut(request, offered, checked => copy(payUrl(request), offered, checked)) : undefined} />
  );
}

// The slide that pays a request of a fixed amount from its row: sending money
// is always confirmed by a slide. `onPay` returns false when nothing was sent.
// `resetAfter` is for a form that reports its own failure.
function PaySlide({ amount, label, resetAfter, onPay }) {
  return <SlideToConfirm onConfirm={onPay} label={label ?? `Slide to pay ${formatBtc(amount)}`} confirmedLabel="Sending" resetAfter={resetAfter} />;
}

// Why a payment made from a row was not made, among the row's notes.
function NotSent({ reason }) {
  return <span role="alert" className="text-[12px] leading-snug text-red-600 dark:text-red-400">Not sent: {reason}</span>;
}

// A request from someone who is no contact yet, carried by an introduction to
// this wallet's public card: "Someone requests", until it is paid (the
// payment's row then stands for it) or dismissed. Its slide pays it without
// making them a contact; Add contact names them, and the form it opens adds
// them, or adds them and pays by its own slide. Dismiss deletes the
// introduction, with every request it carried, and tells them nothing: it
// names the requests the row was shown with, and the wallet refuses, deleting
// nothing, if another has arrived since, so the row is read again (every
// contact action refreshes) for the user to decide again.
// `payment`: how a payment made from the row stands (`payFromRow`): while it
// is being made the slide gives way to Sending…, so it is not slid for twice.
// `short`: the balance does not cover it, said in the slide's place.
function introducedRow({ introduction, request }, { adding, payment, short, onAdding, onPay, onPayNow, onDismiss }) {
  const amount = request.amount ? formatBtc(request.amount) : "Any amount";
  const more = introduction.requests.length - 1;
  const sending = payment === "sending";
  return {
    title: "Someone requests",
    meta: [timeAgoAt(request.timestamp), request.memo, shortAddress(introduction.mailbox)].filter(Boolean).join(" · "),
    right: (
      <>
        {amountOf(amount)}
        {subOf(sending ? "Sending" : payment?.refused ? "Not sent" : "Open")}
      </>
    ),
    notes: (
      <>
        <span className="text-[12px] leading-snug">
          Someone with the card <span className="tabular-nums">{shortAddress(introduction.mailbox)}</span> is not a contact. Pay them as they are, or add them as a contact, which trusts that card.
          {more > 0 ? ` Dismiss also removes their ${more} other request${more === 1 ? "" : "s"}.` : ""}
        </span>
        {payment?.refused && <NotSent reason={payment.refused} />}
      </>
    ),
    actions: (
      <>
        <BarAction icon={CLOSE_ICON} label="Dismiss" name="Dismiss this request" onClick={onDismiss} />
        <BarAction icon={ADD_ICON} label="Add contact" name="Add them as a contact" onClick={onAdding} />
        {!request.amount && <BarAction icon={SEND_ICON} label="Pay" name="Pay this request" onClick={onPay} primary />}
      </>
    ),
    slide: !request.amount ? null : sending ? (
      <PressDepth disabled wrapperClassName="w-full" className="h-10! w-full">Sending…</PressDepth>
    ) : adding ? null : short ? (
      <p className="text-center text-[12px]">Not enough balance</p>
    ) : (
      <PaySlide amount={request.amount} onPay={onPayNow} />
    ),
  };
}

// Add the sender of an introduced request as a contact under a name: Add
// contact only, or, for a request naming its amount, the slide that adds them
// and pays it (one for any amount: Add and pay, then Send's pad), unless the
// balance does not cover it (`short`). `field`: its name field, which the tap
// that opens the form focuses.
function IntroducedForm({ contacts, request, short, field, onAdd, onDone }) {
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  // Set at once, so a second confirmation in the same tap adds nothing.
  const adding = useRef(false);
  const named = () => {
    const value = name.trim();
    if (!value) setError("Give the contact a name");
    else if (nameTaken(contacts, value)) setError(`Another contact is called ${value}`);
    else return value;
    return null;
  };
  const add = (pay) => {
    if (adding.current) return false;
    const value = named();
    if (!value) return false;
    adding.current = true;
    setBusy(true);
    onAdd(value, pay).then(onDone, (e) => {
      adding.current = false;
      setError(uiError(e, "Could not add the contact"));
      setBusy(false);
    });
    return true;
  };
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        add(false);
      }}
      className="flex flex-col gap-2"
    >
      <FloatingLabelInput
        label="Name"
        value={name}
        inputRef={field}
        onChange={(value) => {
          setName(value);
          setError("");
        }}
        maxLength={40}
        autoComplete="off"
        hint={error}
        invalid={!!error}
      />
      <div className="flex justify-end gap-2">
        <PressDepth depth={2} onClick={onDone} className="h-8! text-[12px]!">
          Cancel
        </PressDepth>
        {!request.amount && (
          <PressDepth depth={2} onClick={() => add(true)} disabled={busy} className="h-8! text-[12px]!">
            Add and pay
          </PressDepth>
        )}
        <PressDepth depth={2} type="submit" disabled={busy} className="h-8! text-[12px]!">
          Add contact
        </PressDepth>
      </div>
      {request.amount > 0 && (short ? (
        <p className="text-center text-[12px]">Not enough balance</p>
      ) : (
        <PaySlide amount={request.amount} label={`Slide to add and pay ${formatBtc(request.amount)}`} resetAfter={1500} onPay={() => add(true)} />
      ))}
    </form>
  );
}

// A row of the history that the hook-free builders above do not cover, as a
// component so a faucet row can follow the stalled clock.
function FaucetHistoryRow({ ref, entry, context, ...row }) {
  return <HistoryRow ref={ref} {...useFaucetRow(entry, context)} {...row} />;
}

// The claim of tips sent to an X handle (`/#claim`, or Link X handle in
// the settings), a page of the settings: one Sign in with X, then the tips the service held
// for the handle, each as it arrives, and the backup once they are in.
// `state` is the claim's (`linkAndClaim` in tips.js) with `start`,
// `opening` (on the way to X), `confirm` (a sign-in this tab did not start,
// asked before it is linked, with what linking tells the tip service),
// `linked` (such a sign-in for an account linked here already: nothing to
// ask) and `declined` besides; each state a claim
// entered carries the wallet it was entered for (`session`). `faucet`: the
// outcome of a link offers the faucet's Get coins (`onGetCoins`), since
// linking pays nothing by itself (tips.js, `faucetAfterLink`).
function ClaimTips({ state, faucet = false, onSignIn, onLink, onReplace, onDecline, onRetry, onBackup, onGetCoins }) {
  const { step, handle } = state;
  const line = (text, role) => <p role={role} className={`text-[13px] leading-snug ${role === "alert" ? "text-red-600 dark:text-red-400" : ""}`}>{text}</p>;
  const signIn = (label = "Sign in with X") => (
    <PressDepth onClick={onSignIn} wrapperClassName="w-full" className="h-10! w-full">
      {label}
    </PressDepth>
  );
  return (
    <div className="flex flex-col gap-3">
      {step === "start" && (
        <>
          {line("Tips sent to your X handle wait at this network's tip service. Sign in with X to link your handle to this wallet and claim them.")}
          {state.message && line(state.message, "alert")}
          {signIn()}
        </>
      )}
      {step === "opening" && line("Opening X…", "status")}
      {step === "confirm" && (
        <>
          {line(`Signed in to X as @${handle}. Link @${handle} to this wallet and claim its tips?`)}
          {line(linkPrivacy(handle))}
          <div className="flex gap-2">
            <PressDepth onClick={onLink}>Link to this wallet</PressDepth>
            <PressDepth onClick={onDecline}>Not now</PressDepth>
          </div>
        </>
      )}
      {step === "linking" && line(`Linking @${handle}…`, "status")}
      {step === "bound" && (
        <>
          {line(`@${handle} is linked to another wallet. Link it to this one instead? Tips will come here from now on.`)}
          <div className="flex gap-2">
            <PressDepth onClick={onReplace}>Link it here</PressDepth>
            <PressDepth onClick={onDecline}>Not now</PressDepth>
          </div>
        </>
      )}
      {step === "declined" && line(handle ? `@${handle} stays linked as it was.` : "Nothing was linked.")}
      {(step === "linked" || step === "full") && line(state.message, step === "full" ? "alert" : "status")}
      {step === "changed" && line(state.message, "alert")}
      {step === "claiming" && line(`Looking for tips to @${handle}…`, "status")}
      {step === "claimed" && (
        <>
          <p className="text-[15px] font-semibold">{claimSummary(handle, state.rows, formatBtc)}</p>
          {state.rows.length > 0 && (
            <ul className="rounded-[12px] border border-black dark:border-white">
              {state.rows.map((row) => (
                <li key={row.escrow} className="flex items-center justify-between gap-3 border-b border-black px-3 py-2 last:border-b-0 dark:border-white">
                  {closedClaimRow(row) ? (
                    <span className="min-w-0 text-[14px] leading-snug">{closedClaimRow(row)}</span>
                  ) : (
                    <>
                      <span className="min-w-0">
                        <span className="block text-[14px] font-medium tabular-nums">{formatBtc(row.amount)}</span>
                        {row.message && <span className="block text-[12px] leading-snug">{row.message}</span>}
                      </span>
                      <span className="shrink-0 text-[12px]">
                        <Swap id={row.state}>{CLAIM_ROW_STATES[row.state] ?? row.state}</Swap>
                      </span>
                    </>
                  )}
                </li>
              ))}
            </ul>
          )}
          {claimActivityNote(state.rows) && line(claimActivityNote(state.rows))}
          {claimLanded(state.rows) && (
            <>
              {line("Your tips are in this wallet. Back it up so you don't lose them.")}
              <PressDepth onClick={onBackup} wrapperClassName="w-full" className="h-10! w-full">
                Back up this wallet
              </PressDepth>
            </>
          )}
          {faucet && (
            <>
              {line(FAUCET_AFTER_LINK)}
              <PressDepth onClick={onGetCoins} wrapperClassName="w-full" className="h-10! w-full">
                Get coins
              </PressDepth>
            </>
          )}
        </>
      )}
      {step === "failed" && (
        <>
          {line(state.message, "alert")}
          {signIn("Try again")}
        </>
      )}
      {step === "error" && (
        <>
          {line(state.message, "alert")}
          <PressDepth onClick={onRetry} wrapperClassName="w-full" className="h-10! w-full">
            Retry
          </PressDepth>
        </>
      )}
    </div>
  );
}

// A gift's row, as Activity lists it and Send's landing its unclaimed ones.
// A gift made on another network (before a restart of this one) keeps its
// row, but its link is not offered: opened here it names another address
// than the one the gift was paid to.
// Before the wasm is in, where a gift was made cannot be told
// (`undefined`): its row offers its link greyed, since on another network
// it names an address nothing was paid to.
function giftRow(g, { paying, giftFunding, givingGifts, takingBackGifts, walletIdentity, walletInstance }) {
  const here = wallet.givenHere(g);
  const funding = paying.find((t) => t.direction === "OUTGOING" && t.counterparty === g.address);
  // Whether it was paid is the wallet's to say (`giftFunding`, its whole
  // history read for the gift's address: true, false, null where it
  // could not be read, undefined before it is), or the courier's, which
  // holds the proof of one that was (`ready`, `claimed`). The browser
  // keeps no mark of its own: a gift is saved before it is paid, and only
  // the wallet knows whether it then was. Its link is offered only once
  // it was; its record and secret stay in this browser and its backup.
  const said = giftFunding[g.address];
  const giving = givingGifts.has(g.address);
  const takingBack = takingBackGifts.has(g.id);
  const funded = said === true || g.status === "ready" || g.status === "claimed";
  // A payment absent from a wallet's history says the gift was not paid
  // only if that wallet is the very copy that made it (`owner`, its
  // identity, and `instance`, its keyfile's): the records are this
  // browser's, the wallet open may be another, or an older copy of the
  // same seed whose history predates the payment, and a record from
  // before they named their wallet names none. Otherwise its payment is
  // unknown here.
  const refused = !funded && !giving && said === false
    && typeof g.owner === "string" && g.owner === walletIdentity
    && typeof g.instance === "string" && g.instance === walletInstance;
  const elsewhere = !funded && !giving && said === false && !refused;
  return {
    id: funding?.id ?? `gift-${g.id}`,
    direction: "OUTGOING",
    amount: g.amount,
    status: "GIFT",
    created: g.created,
    // Past the courier's 7 days its status may not be told any more: the
    // row stands as last known, and says the link may not work.
    memo: g.status === "claimed" ? "" : here === false ? "Its link no longer works here" : takingBack ? "Taking back the gift…" : giving ? "Sending the gift's payment." : refused ? "Not funded: the wallet sent nothing." : elsewhere ? "Not paid from this wallet: it may be another's. Its link waits for that." : !funded ? (said === null ? "Its payment could not be checked: the link is offered once it is." : "Checking its payment.") : giftOld(g) ? "Not claimed in 7 days: its link may no longer work." : "Not claimed yet. Copy the link to share it.",
    gift: g,
    giftHere: here,
    giftFunded: funded,
    giftRefused: refused,
    giftTakingBack: takingBack,
    canTakeBack: here === true && funded && !giving && g.status !== "claimed" && !!walletIdentity &&
      (g.owner ? g.owner === walletIdentity : said === true || !!funding),
  };
}

// Whether a gift's row offers its link: funded here, not received, and
// not refused.
const giftOffered = (tx) => tx.gift.status !== "claimed" && tx.giftHere !== false && !tx.giftRefused && tx.giftFunded;

// Queued payments first, newest first, then the wallet's history with the
// requests asked and sent to this wallet among it by time (the transfers
// kept in their order). A tap opens a row's actions; one row at a time,
// `initialOpen` (an id) open as the history first shows.
function History({ initialOpen = null, transfers: paying, queued, gifts, giftFunding = {}, givingGifts = new Set(), takingBackGifts = new Set(), walletIdentity = null, walletInstance = null, requests, requestStatus = {}, contactRows, introduced = [], contacts = [], rowPayments = {}, balance = null, paidRequests, price, nameOf, labelOf, contactOf, payAgainOf, contactCards, acceptCards = true, pendingContacts = new Set(), onAddContact, faucetBusy, welcomeAvailable, coordinationAvailable, onPay, onPayNow, onAcceptIntroduction, onDismissIntroduction, onResend, onTakeBackGift, onShowRequest, onDismissRequested, onCancelRequested, onRetryFaucet, onUnlockWithdrawals, onName, onTakeBack, profiles = {} }) {
  const [openId, setOpenId] = useState(initialOpen);
  const [naming, setNaming] = useState(null);
  // A name form's field, focused in the tap that opens it, keyboard and all
  // (iOS raises the keyboard only for a focus within the tap).
  const nameField = useRef(null);
  const openName = (id) => {
    flushSync(() => setNaming(id));
    if (id) nameField.current?.focus({ preventScroll: true });
  };
  // A gift row asks before moving its coins.
  const [confirming, setConfirming] = useState(null);
  // The gift whose code is over the whole screen (Show QR), by its id.
  const [qrGift, setQrGift] = useState(null);
  const waiting = [...queued].reverse().map((q) => ({
    id: q.id,
    direction: "OUTGOING",
    amount: q.amount,
    status: "QUEUED",
    created: q.created,
    queued: q,
  }));
  const given = [...gifts].reverse().map((g) => giftRow(g, { paying, giftFunding, givingGifts, takingBackGifts, walletIdentity, walletInstance }));
  // One payment, one row: a request of this wallet's own that was paid is
  // the payment's row, and the transfer that funds a gift is the gift's.
  const asked = new Map(requests.filter((entry) => !entry.faucet && requestStatus[entry.request]?.status === "paid").map((entry) => [entry.address, entry]));
  const transfers = paying
    .filter((t) => !(t.direction === "OUTGOING" && gifts.some((g) => g.address === t.counterparty)))
    .map((t) => (paidRequests[t.id] ? { ...t, paidRequest: paidRequests[t.id] } : t.direction === "INCOMING" && asked.has(t.counterparty) ? { ...t, ownRequest: asked.get(t.counterparty) } : t));
  const rows = [...transfers];
  const merged = new Set(transfers.filter((t) => t.ownRequest).map((t) => t.ownRequest.request));
  for (const row of [
    ...requests.filter((entry) => !merged.has(entry.request)).map((entry) => ({
      id: entry.faucet ? JSON.stringify(["faucet", entry.attempt ?? null, entry.request, entry.created]) : entry.request,
      created: entry.created, asked: entry,
    })),
    ...contactRows.map((entry) => ({ id: entry.id, created: entry.created, contactRequest: entry })),
    // Keyed by who sent it and what: two introductions may carry the same
    // signed request. A time the courier gave that is none sorts it last.
    ...introduced.map((item) => ({ id: `introduced:${item.introduction.mailbox}:${item.request.hash}`, created: isoTime(item.request.timestamp) ?? new Date(0).toISOString(), introduced: item })),
    ...given,
  ]) {
    const at = rows.findIndex((t) => t.created && t.created < row.created);
    rows.splice(at < 0 ? rows.length : at, 0, row);
  }
  const landing = paying.some((t) => t.direction === "OUTGOING" && t.status === "PENDING");
  const shownGift = qrGift !== null && given.find((tx) => tx.gift.id === qrGift);
  const toggle = (id) => () => {
    setNaming(null);
    setConfirming(null);
    setOpenId((now) => (now === id ? null : id));
  };
  return (
    <section>
      <ul className="relative">
        <AnimatePresence initial={false}>
          {[...waiting, ...rows].map((tx) => {
            const common = { open: openId === tx.id, onToggle: toggle(tx.id) };
            if (tx.asked?.faucet) {
              const context = { busy: faucetBusy, welcomeAvailable, coordinationAvailable, onRetry: () => onRetryFaucet(tx.asked) };
              return <FaucetHistoryRow key={tx.id} {...common} entry={tx.asked} context={context} />;
            }
            if (tx.asked) return <HistoryRow key={tx.id} {...common} {...requestRow(tx.asked, { status: requestStatus[tx.asked.request], onShow: () => onShowRequest(tx.asked) })} />;
            if (tx.contactRequest) {
              const entry = tx.contactRequest;
              if (entry.kind === "sent") return <SentRequestHistoryRow key={tx.id} {...common} row={entry}
                onCancel={pendingContacts.has(entry.contact) ? null : () => onCancelRequested(entry)} />;
              return <HistoryRow key={tx.id} {...common} {...contactRequestRow(entry, { payment: rowPayments[entry.request], onPay: () => onPay(entry.request, { requireUnpaid: true, listed: { received: { contact: entry.contact, hash: entry.hash } } }), onDecline: () => onDismissRequested(entry) })} />;
            }
            if (tx.introduced) {
              const { introduction, request } = tx.introduced;
              const adding = naming === tx.id;
              const short = balance !== null && request.amount > balance;
              return (
                <HistoryRow
                  key={tx.id}
                  {...common}
                  {...introducedRow(tx.introduced, {
                    adding,
                    payment: rowPayments[request.request],
                    short,
                    onAdding: () => openName(adding ? null : tx.id),
                    onPay: () => onPay(request.request, { requireUnpaid: true, listed: { introduced: { card: introduction.mailbox, hash: request.hash } } }),
                    onPayNow: () => onPayNow(request.request, request.amount, { listed: { introduced: { card: introduction.mailbox, hash: request.hash } } }),
                    onDismiss: () => onDismissIntroduction(introduction),
                  })}
                  form={adding ? <IntroducedForm contacts={contacts} request={request} short={short} field={nameField} onAdd={(name, pay) => onAcceptIntroduction(introduction, request, name, pay)} onDone={() => setNaming(null)} /> : null}
                />
              );
            }
            const incoming = tx.direction === "INCOMING";
            const contact = tx.counterparty && !tx.withdrawal ? contactOf(tx) : undefined;
            // Only a payment to a contact's card is paid again, at the card
            // that contact holds now.
            const again = !incoming && !tx.withdrawal ? payAgainOf(tx) : undefined;
            const nameable = !incoming && tx.recipientMailbox && !tx.withdrawal && !contact && !gifts.some((g) => g.address === tx.counterparty) && (nameOf(tx) === undefined || labelOf(tx) !== undefined);
            const confirmingGift = confirming?.id === tx.id ? confirming.action : null;
            let actions = null;
            if (tx.queued) {
              actions = <BarAction icon={RESEND_ICON} label="Send again" onClick={() => onResend(tx.queued)} disabled={landing} />;
            } else if (tx.gift) {
              // One the wallet never funded has no link to share. One with
              // neither its link nor Take back to offer has nothing to open.
              const unverified = tx.giftHere === undefined && !tx.giftRefused;
              const linked = giftOffered(tx);
              actions = confirmingGift === "takeBack" && tx.canTakeBack ? (
                <>
                  <BarAction icon={CLOSE_ICON} label="Cancel" onClick={() => setConfirming(null)} />
                  <BarAction icon={RESEND_ICON} label="Confirm take back" primary onClick={() => {
                    setConfirming(null);
                    onTakeBackGift(tx.gift);
                  }} />
                </>
              ) : linked || tx.canTakeBack ? (
                <>
                  {linked && <BarAction icon={SHOW_QR_ICON} label="Show QR" name="Show the gift's QR code" onClick={() => setQrGift(tx.gift.id)} disabled={unverified || tx.giftTakingBack} />}
                  {linked && <CopyLinkAction value={giftUrl(tx.gift.secret)} disabled={unverified || tx.giftTakingBack} />}
                  {tx.canTakeBack && (
                    <BarAction icon={RESEND_ICON} label="Take back" disabled={tx.giftTakingBack} onClick={() => setConfirming({ id: tx.id, action: "takeBack" })} />
                  )}
                </>
              ) : null;
            } else {
              const explorer = tx.nullifier && <BarAction key="explorer" icon={EXPLORE_ICON} label="Explorer" name="This payment's sigil in the explorer" onClick={() => location.assign(`/explorer#${tx.nullifier}`)} />;
              if (incoming) {
                // The sender's sigil: the explorer's block that carries it,
                // and its DA transaction once a node located it (only where
                // the block carries one publication). Who sent it stays unknown.
                // A payer that attached a card can be added as a contact, where
                // cards are accepted.
                const list = [
                  tx.anchor && <BarAction key="sigil" icon={EXPLORE_ICON} label="Sigil" name="The sender's sigil in the explorer" onClick={() => location.assign(`/explorer#block=${tx.anchor}${tx.txid ? `&tx=${tx.txid}` : ""}`)} />,
                  acceptCards && tx.payerCard && !contactCards.has(tx.payerCard) && <BarAction key="add" icon={PERSON_ICON} label="Add as contact" onClick={() => onAddContact(tx.payerCard)} />,
                ].filter(Boolean);
                actions = list.length ? list : null;
              } else {
                const list = [
                  explorer,
                  again && <BarAction key="again" icon={RESEND_ICON} label="Pay again" onClick={() => onPay(again.card)} />,
                  // Only the payer hands a proof on.
                  // A payment to the Lightning payout service carries its
                  // instructions as the coin's note, which no file handoff
                  // carries: it is handed over through the courier alone.
                  !tx.withdrawal && !tx.lightning && <ProofAction key={`proof-${tx.coin}`} id={tx.id} ready={tx.status === "COMPLETED"} handOver={tx.courier === null} />,
                  nameable && <BarAction key="name" icon={EDIT_ICON} label={labelOf(tx) ? "Rename" : "Name"} onClick={() => openName(tx.id)} />,
                  tx.withdrawal?.needsToken && <BarAction key="unlock" icon={UNLOCK_ICON} label="Unlock" onClick={() => onUnlockWithdrawals(tx)} />,
                  // An escrowed tip can be taken back, that tip alone; while
                  // its own payment is landing there is nothing to take back
                  // yet, which its note says.
                  tipRevocable(tx.tip) && <BarAction key="take-back" icon={RESEND_ICON} label="Take back" name={`Take back the tip to @${tx.tip.handle}`} onClick={() => { setOpenId(null); onTakeBack(tx.tip.handle, tx.tip.escrow); }} disabled={tx.status === "PENDING"} />,
                ].filter(Boolean);
                actions = list.length ? list : null;
              }
            }
            const right = (
              <>
                {amountOf(
                  <>
                    {tx.gift ? "" : incoming ? "+" : "-"}
                    {formatBtc(tx.amount)}
                  </>,
                  tx.queued || tx.gift ? "" : incoming ? "text-green-700 dark:text-[#4caf50]" : "text-red-600 dark:text-[#f44336]",
                )}
                {subOf(formatUsd(tx.amount, price))}
              </>
            );
            const label = historyLabel(tx, nameOf);
            const desc = historyDescription(tx);
            return (
              <HistoryRow
                key={tx.id}
                {...common}
                // A tip: its recipient's picture, kept as the tip service
                // relays it, with the X mark; neutral where none is known.
                avatar={tx.tip && (
                  <TipAvatar
                    src={savedProfile(profiles, String(tx.tip.handle).toLowerCase())?.picture && NAMES?.pictureUrl ? NAMES.pictureUrl(String(tx.tip.handle).toLowerCase()) : null}
                    size={34}
                    badge
                  />
                )}
                label={tx.queued ? "Queued payment" : undefined}
                title={<Swap id={label}>{label}</Swap>}
                meta={[tx.created && timeAgo(tx.created), desc, tx.tip && tipExpiry(tx.tip)].filter(Boolean).join(" · ")}
                right={right}
                notes={
                  tx.queued && landing ? <p className="text-[12px] leading-snug">The last payment is still landing</p>
                    : tipRevocable(tx.tip) && tx.status === "PENDING" ? <p className="text-[12px] leading-snug">The tip is still landing</p>
                    : confirmingGift === "takeBack" && tx.canTakeBack ? <p className="text-[12px] leading-snug">Move this gift back to your wallet if it is still unclaimed.</p>
                    : null
                }
                actions={actions}
                form={naming === tx.id && <NameForm current={labelOf(tx)} field={nameField} onSave={(text) => onName(tx, text)} onDone={() => setNaming(null)} />}
              />
            );
          })}
        </AnimatePresence>
      </ul>
      {createPortal(
        <AnimatePresence>
          {shownGift && (
            <GiftQr key={shownGift.id} link={giftUrl(shownGift.gift.secret)} amount={shownGift.amount} price={price} claimed={shownGift.gift.status === "claimed"}
              onTakeBack={shownGift.canTakeBack ? () => { setQrGift(null); onTakeBackGift(shownGift.gift); } : undefined}
              onClose={() => setQrGift(null)} />
          )}
        </AnimatePresence>,
        document.body,
      )}
    </section>
  );
}

// The disclosure switches of a payment to be made again (a refused send's
// Retry or Queue, a queued row's Send again): what the pad had, null where
// a switch was left alone, so the default it stands for still applies.
//
// A switch left alone shows what was reviewed (`reviewed`, the intent the
// last slide confirmed): whom it told, and whether it carried a card, so a
// payment made again discloses what was reviewed, not what a default
// changed since would. `reviewed` and `requireUnpaid` go with them, for
// Send to confirm the same intent again where nothing was changed.
export const choicesOf = (p) => {
  const chosen = p.choices ?? p;
  const reviewed = keptIntent(p.reviewed ?? p.slid);
  return {
    tell: chosen.tell ?? (reviewed ? reviewed.disclosure.tell !== null : null),
    attach: chosen.attach ?? (reviewed ? reviewed.disclosure.attach : null),
    reviewed, requireUnpaid: (reviewed?.requireUnpaid ?? p.requireUnpaid) === true,
    listed: reviewed ? reviewed.listed ?? null : p.listed ?? null,
  };
};

export function App() {
  // Whether Withdraw is offered can change once, when the bridge answers
  // without one of the two ways to withdraw (withdraw.js,
  // `createWithdrawRails`): drawn again then.
  const [, setWithdrawRails] = useState(0);
  useEffect(() => wallet.withdrawRails?.subscribe(() => setWithdrawRails((n) => n + 1)), []);
  const [metadataIdentity, setMetadataIdentity] = useState(() => metadata.identity);
  const [metadataRevision, setMetadataRevision] = useState(() => metadata.revision);
  const lastMetadataIdentity = useRef(metadata.identity);
  const lastMetadataGeneration = useRef(metadata.generation);
  const walletGeneration = useRef(0);
  const [cardOwner, setCardOwner] = useState(null);
  const [walletFrameKey, setWalletFrameKey] = useState(0);
  const renderedGeneration = walletGeneration.current;
  const [tipBatch, setTipBatch] = useState(null);
  const activeTipBatch = tipBatch?.generation === renderedGeneration ? tipBatch.names : null;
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
  // The view (wallet-view.js) the balance and history on screen were read
  // under: the cached one, which the app shows before the wallet opens,
  // until a history read gives the wallet's own. Every action on what the
  // screen shows takes it.
  const [walletView, setWalletView] = useState(() => keptView(cache.view));
  // The view shown, for work that outlives the render that started it.
  const shownView = useRef(walletView);
  shownView.current = walletView;
  const [price, setPrice] = useState(cache.price ?? 0);
  // `dir` is the side the pane comes in from: 1 from the right, -1 from the left.
  const [{ tab, dir }, setView] = useState({ tab: "activity", dir: 1 });
  // The contact book, the same on every tab: the contacts toggle beside the
  // tab bar opens it over the tab's pane, and moving to a tab closes it.
  const [bookOpen, setBookOpen] = useState(false);
  // Reduced motion: panes only fade.
  const shift = useReducedMotion() ? 0 : dir;
  const [sendStart, setSendStart] = useState({ address: "", key: 0 });
  // Each wallet session owns a draft holder. Exiting panes retain the old
  // holder, so their late effects cannot restore the replaced wallet's draft.
  const sendDraft = useRef({ current: null });
  // Request's pad as it was left (its amount and currency), for the wallet open.
  const requestDraft = useRef({ current: null });
  const [queued, setQueued] = useState(() => readJson(QUEUED_KEY, []));
  // Rows paid here must not become sendable again from stale hydration or an
  // earlier queued-add retry during this wallet session.
  const removedQueued = useRef(new Set());
  const shownQueued = shownList(QUEUED_KEY, queued).filter((entry) => !removedQueued.current.has(entry.id));
  // Written only on a change: each write wakes every other tab.
  // `view`, for a payment queued: the wallet whose review it carries, the
  // only one whose queue it is written to.
  const updateQueued = (operation, change, onSaved, view = null) => updateSavedList(setQueued, QUEUED_KEY, operation, (list) => {
    const next = change(list);
    return operation.startsWith("add:") ? next.filter((entry) => !removedQueued.current.has(entry.id)) : next;
  }, onSaved, view);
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
  // Another tab's change arrives as a storage event; a restore here writes
  // the gifts it puts back in this document, and says so by refreshing the
  // metadata (`syncAppData`).
  useEffect(() => {
    const sync = (event) => givenGiftStore.handlesStorageEvent(event) && syncGifts();
    addEventListener("storage", sync);
    const unsubscribe = metadata.subscribe(syncGifts);
    return () => {
      removeEventListener("storage", sync);
      unsubscribe();
    };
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
  // What `request` and the check hold now, for a check started outside a
  // render.
  const requestNow = useRef(request);
  requestNow.current = request;
  const requestCheckNow = useRef(null);
  requestCheckNow.current = requestCheck;
  // Set with its ref: a check started before the next render (a wallet event)
  // must see what was just set, not what the last render showed.
  const setCheck = (check) => {
    requestCheckNow.current = check;
    setRequestCheck(check);
  };
  // A payment came in since the request was taken: it may have paid it.
  const requestUsed = useRef(false);
  // Activity opens a code for this visit without changing the preferred mode.
  const [requestInitialMode, setRequestInitialMode] = useState(null);
  // A contact Send's or Activity's contacts card asked: Request opens on the
  // pad for it, for this visit.
  const [requestContact, setRequestContact] = useState(null);
  // The top section above the tab bar: Send puts the balance or the payments there.
  const [sendTop, setSendTop] = useState(null);
  // Request's top section: the amount it asks, which Request puts there.
  const [requestTop, setRequestTop] = useState(null);
  // Whether Send's and Request's cards take the top section's room too.
  const [sendFull, setSendFull] = useState(false);
  const [requestFull, setRequestFull] = useState(false);
  // Whether Send's and Request's settings show, whether their gear does,
  // and what it opens (`useFrameToggles`), for the frame's one SettingsGear.
  const [frameToggles, setFrameToggles] = useState({});
  const sendToggles = useCallback((t) => setFrameToggles((all) => ({ ...all, send: t })), []);
  const requestToggles = useCallback((t) => setFrameToggles((all) => ({ ...all, request: t })), []);
  const [failure, setFailure] = useState(null);
  const [metadataFailures, setMetadataFailures] = useState({});
  const updateSavedList = (set, key, operation, change, onSaved, view = null) => {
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
          title: "Could not save wallet data",
          detail: uiError(error, "Browser storage is unavailable"),
          action: () => {
            if (!current()) return;
            updateSavedList(set, key, operation, change, onSaved, view);
          },
        } };
      }), view);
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
    return changeLocally(key, operation, change, save, key === QUEUED_KEY && operation.startsWith("add:"));
  };
  const [backupFailure, setBackupFailure] = useState(null);
  const [publicationFailure, setPublicationFailure] = useState(null);
  const [giftNotice, setGiftNotice, takeGift, createGiftWallet] = useGift();
  const [payees, rememberPayees] = usePayees();
  // The wallet's contacts and introductions, the requests contacts sent it,
  // and the addresses of its cards and requests for each contact, as the last
  // refresh read them. They are the wallet's, not this browser's.
  // `view` is the view they were read under, which every contact call
  // takes: a book read under another view than the screen's is not shown.
  const [listedBook, setBook] = useState({ contacts: [], introductions: [], requested: [], sent: [], received: [], addresses: {}, view: null });
  const book = sameShown(listedBook.view, walletView) ? listedBook : { contacts: [], introductions: [], requested: [], sent: [], received: [], addresses: {}, view: walletView };
  const payeeOf = (address) => book.addresses[address] ?? payees[address];
  // What this browser keeps for `mailbox` (`payees`): a name given to it,
  // or the Faucet's marker. Anything else there is a contact id an earlier
  // version remembered, which names nobody.
  const keptAtMailbox = (mailbox) => {
    const kept = payees[`mailbox:${mailbox}`];
    return typeof kept === "string" ? kept : undefined;
  };
  // A name given to `mailbox`, or the Faucet's: what Send names a new
  // payment for where the wallet names no contact it goes to (`payee`,
  // `contactActions.recipient`). The app names no contact by a mailbox
  // itself: a request says who asked, not whose mailbox it is.
  const nameAtMailbox = (mailbox) => {
    const who = keptAtMailbox(mailbox);
    return who === "faucet" ? "Faucet" : who?.startsWith(LABEL_PREFIX) ? who.slice(LABEL_PREFIX.length) : undefined;
  };
  // Whom a transfer paid or came to. A received coin pays one of this
  // wallet's addresses, whose card or request says which contact it was
  // given to. A sent payment names the contact the wallet recorded it went
  // to when it paid (`payee`; or the contact whose card its mailbox is),
  // never one a later request to its mailbox names, else a name given to
  // the mailbox its handoff went to; never by its address, which anyone can
  // pair with a mailbox of their own.
  const payeeOfTransfer = (tx) => tx.direction === "OUTGOING"
    ? tx.payee ?? (tx.recipientMailbox ? keptAtMailbox(tx.recipientMailbox) : undefined)
    : payeeOf(tx.counterparty);
  const nameOfTransfer = (tx) => {
    const who = payeeOfTransfer(tx);
    return who === "faucet" ? "Faucet" : typeof who === "string" && who.startsWith(LABEL_PREFIX) ? who.slice(LABEL_PREFIX.length) : book.contacts.find((c) => c.id === who)?.name;
  };
  const labelOfTransfer = (tx) => {
    const who = payeeOfTransfer(tx);
    return typeof who === "string" && who.startsWith(LABEL_PREFIX) ? who.slice(LABEL_PREFIX.length) : undefined;
  };
  // The contact a transfer is named for.
  const contactOfTransfer = (tx) => book.contacts.find((c) => c.id === payeeOfTransfer(tx));
  // The contact Pay again pays, at its card as it is now: the one whose card
  // a sent payment paid (`payAgainTo`, the wallet's), never one it is named
  // for by a request, which says who asked, not whose mailbox it is.
  const payAgainOf = (tx) => (tx.direction === "OUTGOING" && tx.payAgainTo != null ? book.contacts.find((c) => c.id === tx.payAgainTo) : undefined);
  const shownRequested = book.requested;
  const hiddenRequests = useHiddenRequests();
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
  useStoredBy(QUEUED_KEY, setQueued, []);
  // The request asked that Request shows (its `request`), or null for the
  // any-amount one; picked there or from its row in Activity.
  const [shownRequest, setShownRequest] = useState(() => readJson(SHOWN_REQUEST_KEY, null));
  useStoredBy(SHOWN_REQUEST_KEY, setShownRequest, null);
  const [displaySelectedRequest, setDisplaySelectedRequest] = useState(false);
  const shownRequestNow = useRef(null);
  shownRequestNow.current = displaySelectedRequest ? shownRequest : null;
  const showRequest = (request) => {
    if (renderedGeneration !== walletGeneration.current || !metadata.identity || (metadataIdentity && !metadata.isCurrent(metadataIdentity))) return;
    setDisplaySelectedRequest(true);
    writeJson(SHOWN_REQUEST_KEY, request);
    setShownRequest(request);
  };
  // How this wallet's own requests stand, as the wallet reads its history
  // (`requestStatus`): kept for the view it was read under, and read again
  // with each history read.
  const [requestStatusShown, setRequestStatus] = useState({ view: null, of: {} });
  const requestStatus = sameShown(requestStatusShown.view, walletView) ? requestStatusShown.of : {};
  // Activity's requests: the faucet's asks, and a request of this wallet's
  // own (one only shown as a QR, copied or shared) once something is paid
  // to it; until then it is nobody's news but its code's. One the wallet
  // said was paid stays while a later read fails (Status unavailable), and
  // goes once it says nothing is (an older backup restored). Requests asked
  // of a contact are their own rows (`contactRequests`), shown from the
  // start.
  const paidRequestsSeen = useRef(new Set());
  for (const [request, status] of Object.entries(requestStatus)) {
    if (status?.status === "paid" || status?.status === "partly_paid") paidRequestsSeen.current.add(request);
    else if (status) paidRequestsSeen.current.delete(request);
  }
  const historyRequests = requests.filter((entry) => entry.faucet || paidRequestsSeen.current.has(entry.request));
  const requestsNow = useRef(requests);
  requestsNow.current = requests;
  // The wallet's saved lists could not be read: its metadata did not
  // activate (browser storage refused the read or the registry write), so
  // its binding is unavailable and nothing it keeps (the requests asked
  // among them) shows. Checked whenever the binding changes; Retry loading
  // asks for the saved requests through the wallet's lock, which activates
  // the metadata again first, and the lists are read again once it has.
  // Kept until a binding made afterwards reads, so a retry while storage
  // is still broken leaves the action in place.
  const [dataFailure, setDataFailure] = useState(null);
  const readable = () => {
    try {
      metadata.bind().getItem(REQUESTS_KEY);
      return true;
    } catch {
      return false;
    }
  };
  useEffect(() => {
    if (!metadataIdentity) return setDataFailure(null);
    try {
      requestHistory.read();
      setDataFailure(null);
    } catch (e) {
      setDataFailure(uiError(e, "Browser storage unavailable"));
    }
  }, [requestHistory]);
  // The update answers at once where the binding reads again (no change to
  // save), and through the wallet's lock where it does not: awaited either
  // way, so the banner goes, or says why, in both.
  const retryData = async () => {
    try {
      await requestHistory.update((list) => list);
      setDataFailure(null);
    } catch (e) {
      setDataFailure(readable() ? null : uiError(e, "Browser storage unavailable"));
    }
  };
  const readRequestStatus = (view) => {
    const own = requestsNow.current.filter((entry) => !entry.faucet).map((entry) => entry.request);
    // A read that fails, while the wallet it was for is still the one
    // shown, leaves none of them as they last read: each is unavailable
    // (null), never a stale Open or Paid. One for another view says nothing
    // of the rows on screen.
    const unread = () => {
      if (!sameView(shownView.current, view)) return;
      const of = Object.fromEntries(own.map((request) => [request, null]));
      setRequestStatus((now) => (sameView(now.view, view) ? { view, of: { ...now.of, ...of } } : { view, of }));
    };
    wallet.requestStatus(view, own).then((of) => setRequestStatus((now) => (sameView(now.view, view) && JSON.stringify(now.of) === JSON.stringify(of) ? now : { view, of })), unread);
  };
  const requestActions = createRequestActions({ wallet, ready: opened, history: requestHistory, view: walletView });
  const readyRequestContext = useRef(null);
  const requestContextWaiters = useRef(new Set());
  useLayoutEffect(() => {
    readyRequestContext.current = { owner: metadataIdentity, generation: renderedGeneration, view: walletView, actions: requestActions, faucet: faucetContext };
    const waiters = [...requestContextWaiters.current];
    requestContextWaiters.current.clear();
    for (const resolve of waiters) resolve();
    // A new view (another copy of the wallet read) makes new actions, bound to it.
  }, [metadataIdentity, renderedGeneration, requestHistory, faucetContext, walletView]);
  // Initial loading may finish after a tap. Wait for the matching committed
  // context and wallet view before creating an address through the history binding.
  const requestContextWhenReady = async (owner, generation) => {
    await opened;
    for (;;) {
      const active = metadata.identity;
      if (generation !== walletGeneration.current || (owner && owner !== active)) throw new Error("Wallet changed; retry with the current wallet");
      const context = readyRequestContext.current;
      if (active && context?.owner === active && context.generation === generation &&
          context.view?.identity === active && context.view.generation === metadata.generation) return context;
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
  // The contact calls, each for the wallet the book shown was read under
  // (`book.view`) and followed by a refresh so the screen shows them.
  const contactActions = useMemo(() => {
    const contactBook = wallet.contactBook;
    const { view } = book;
    const act = (call) => async (...args) => {
      await opened;
      const result = await call(view, ...args);
      await refreshRef.current?.();
      return result;
    };
    return {
      publicCard: async () => { await opened; return contactBook.publicCard(view); },
      rotatePublicCard: async () => { await opened; return contactBook.rotatePublicCard(view); },
      addContact: act(contactBook.add),
      rename: act(contactBook.rename),
      acceptIntroduction: act(contactBook.acceptIntroduction),
      dismissIntroduction: act(contactBook.dismissIntroduction),
      sendRequest: act(contactBook.sendRequest),
      cancelRequest: act(contactBook.cancelRequest),
      dismissRequest: act(contactBook.dismissRequest),
      // Asked of `of` where a screen pinned to a wallet (Send) names it.
      recipient: async (request, of = view) => { await opened; return contactBook.recipient(of, request); },
      shareCard: async () => { await opened; return contactBook.shareCard(view); },
      setShareCard: act(contactBook.setShareCard),
      setContactCourier: act(contactBook.setCourier),
    };
  }, [book.view]);
  const seen = useRef(null);
  const seenMail = useRef(null);
  // The balance shown from the cache is replaced by the wallet's first
  // reading without rolling to it: a change while the page was closed is
  // not news. Later changes roll.
  const [balanceRead, setBalanceRead] = useState(false);
  const live = useRef({});
  // What Request shows: only its code ends when it is paid.
  const requestView = useRef({ view: "pad", mode: "qr" });
  live.current = { tab, nameOf: (address) => nameOfTransfer({ direction: "INCOMING", counterparty: address }), requestView };
  // A payment that came in while the user was elsewhere than Activity: it
  // waits for Activity's history (`shownNotice`), and goes NOTICE_MS after
  // it shows there.
  const [notice, setNotice] = useState(null);

  // Everything the screen holds for the wallet it showed, retired once
  // another is shown: a new wallet frame (Send, Request and the rows
  // remount), no draft, pending change, failure banner or its action (Queue,
  // Retry) carried over, and every `current()` check of the old generation
  // fails from here on. For a new owner or metadata generation, and for
  // another copy of the same seed (a new keyfile instance), whose contacts,
  // addresses and history may differ although its identity is the same.
  const retireShown = () => {
    walletGeneration.current++;
    seen.current = null;
    sendDraft.current = { current: null };
    requestDraft.current = { current: null };
    removedQueued.current.clear();
    localChanges.current.clear();
    setPendingChanges(new Map());
    setWalletFrameKey(walletGeneration.current);
    setCardOwner(null);
    setRequest("");
    requestUsed.current = false;
    requestOwner.current = null;
    requestOpening.current++;
    setSendStart((prev) => ({ address: "", key: prev.key + 1 }));
    setView({ tab: "activity", dir: 1 });
    setFailure(null);
    setMetadataFailures({});
    // The claim and everything it offers (its Retry, Link, a code from a
    // sign-in, the backup it asks for) belong to the wallet before, as do
    // its tips' states and sync timings: a claim of that wallet still
    // running is refused its next step and shows nothing.
    setClaimView(null);
    setClaimOpen(false);
    setTipBatch(null);
    setBackupAsked(false);
    setTipBook({ tips: [] });
    tipsChecked.current = freshTipChecks();
  };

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
      setWalletView(keptView(cached.view));
      seen.current = null;
      if (switched) retireShown();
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
  // When the last refresh began, and the latest tips' sync, for the
  // fallback timer (below).
  const refreshedAt = useRef(0);
  const checkTipsRef = useRef(null);

  // An introduction whose every request the wallet calls settled has
  // nothing left to decide: it is dismissed, which tells its sender nothing.
  // The wallet checks again in the call that deletes its entries, for
  // exactly the requests listed: one that arrived since keeps it. Asked from
  // each history read, and held back only while the same dismissal is in
  // flight, so a refusal (false) or a failure is asked again by the next
  // read, even one that lists the same.
  // Asked of the wallet the read was made under (`view`).
  const dismissing = useRef(new Set());
  const dismissSettled = (view, introductions) => {
    for (const introduction of introductions) {
      if (!introduction.requests.length || !introduction.requests.every((request) => request.settled)) continue;
      const hashes = introduction.requests.map((request) => request.hash);
      const key = JSON.stringify([view, introduction.mailbox, [...hashes].sort()]);
      if (dismissing.current.has(key)) continue;
      dismissing.current.add(key);
      wallet.contactBook.dismissSettledIntroduction(view, introduction.mailbox, hashes)
        .then((dismissed) => { if (dismissed) return refreshRef.current?.(); })
        .catch(() => {})
        .finally(() => dismissing.current.delete(key));
    }
  };

  // Where each gift this wallet made stands, until it is claimed: looked up
  // from the refresh, at most every GIFT_CHECK_MS however often that runs,
  // and never in its way. One look at a time: a refresh while one is under
  // way (slow, with many gifts) skips it, so no gift is asked about twice.
  const giftsChecked = useRef(0);
  const giftsChecking = useRef(false);
  const checkGifts = async () => {
    if (giftsChecking.current || Date.now() - giftsChecked.current < GIFT_CHECK_MS) return;
    giftsChecked.current = Date.now();
    giftsChecking.current = true;
    try {
      await checkEachGift();
    } finally {
      giftsChecking.current = false;
    }
  };
  const checkEachGift = async () => {
    for (const g of readGifts()) {
      if (g.status === "claimed") continue;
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
    refreshedAt.current = Date.now();
    try {
      await opened;
      const owner = metadata.identity;
      const generation = walletGeneration.current;
      const { available, view: balanceView } = await wallet.getBalance();
      const { transfers: history, mailboxPayments, requested: asking, contacts: listed, introductions, sentRequests: sent = [], receivedRequests: received = [], publicationFailure: publication, view } = await wallet.getHistory(20);
      const known = await contactAddresses(listed, wallet.parseRequest);
      if (!metadata.isCurrent(owner) || generation !== walletGeneration.current) return;
      // A read that straddled another wallet's arrival is not shown: the
      // next one, all of one wallet, is.
      if (!sameView(balanceView, view)) return;
      setPublicationFailure(publication);
      // The wallet lists a contact's request once, newest last; Activity shows the newest first.
      const next = { contacts: listed, introductions, requested: [...asking].reverse(), sent, received, addresses: known, mailboxPayments, view };
      // A request, a contact's or one an introduction carried, or an
      // introduction with none, not seen before: a notice, which leaves the
      // tab as it is. A request's opens Activity's history, where it is. A
      // contact's request is keyed by the wallet's id for it, one an
      // introduction carried by the introduction's mailbox and its hash, as
      // Activity's rows are: two senders may forward the same signed request.
      // One the wallet says this wallet paid is no new request, as Activity
      // shows none for it.
      const introduced = introductions.flatMap((i) => i.requests.filter((r) => !r.paid).map((r) => ({ ...r, fromName: "Someone", introducer: i.mailbox })));
      const mailKey = (q) => (q.introducer ? `introduced:${q.introducer}:${q.hash}` : `request:${q.id ?? q.hash}`);
      const mail = new Set([...[...asking, ...introduced].map(mailKey), ...introductions.filter((i) => !i.requests.length).map((i) => `introduction:${i.mailbox}`)]);
      if (seenMail.current?.owner === owner) {
        const fresh = [...mail].filter((id) => !seenMail.current.ids.has(id));
        const requests = [...asking, ...introduced].filter((q) => fresh.includes(mailKey(q)));
        const text = requests.length === 1
          ? `${requests[0].fromName ?? "A contact"} requests ${requests[0].amount ? formatBtc(requests[0].amount) : "a payment"}`
          : requests.length ? `${requests.length} new payment requests` : fresh.length ? "Someone wants to be your contact" : null;
        if (text && live.current.tab !== "activity") setNotice({ text, key: Date.now() });
      }
      seenMail.current = { owner, ids: mail };
      setBook((previous) => JSON.stringify(previous) === JSON.stringify(next) ? previous : next);
      ensureAlice({ key: JSON.stringify(view), contacts: listed, add: async (name, card) => { await wallet.contactBook.add(view, name, card); refreshRef.current?.(); } });
      dismissSettled(view, introductions);
      // Another copy of the wallet shown (the same seed and metadata, a new
      // keyfile instance): a switch like any other, which the metadata
      // cannot see.
      const before = shownView.current;
      if (before && !sameView(before, view) && before.identity === view.identity && before.generation === view.generation) retireShown();
      shownView.current = view;
      setWalletView(view);
      setBalance(available);
      setBalanceRead(true);
      // Unchanged history keeps its array, so the rows do not render again.
      setTransfers((prev) => (JSON.stringify(prev) === JSON.stringify(history) ? prev : history));
      writeCache({ balance: available, transfers: history, view });
      setBackupFailure(wallet.backupError());
      readGiftFunding(view);
      checkGifts();
      checkWithdrawals(view);
      checkLightning(view);
      readRequestStatus(view);
      checkTipsRef.current?.(view);
      // A payment being sent again has gone once nothing sent is pending.
      if (!history.some((t) => t.direction === "OUTGOING" && t.status === "PENDING")) setFailure((f) => (f?.resending ? null : f));
      // A payment to the request on screen ends it: show it arriving in
      // Activity. Any other arrival leaves the tab and shows a notice.
      const fresh = trackReceivedTransfers(history, seen);
      if (fresh.length) {
        const { tab: at, requestView, nameOf: nameNow } = live.current;
        const shown = shownRequestNow.current ?? requestNow.current;
        const address = at === "request" && shown ? (await wallet.parseRequest(shown).catch(() => null))?.address : null;
        const { activity, notice: text } = routeReceived(fresh, { tab: at, ...requestView.current, address }, nameNow);
        if (address && fresh.some((tx) => tx.counterparty === address)) requestUsed.current = true;
        if (activity) showTab("activity");
        if (text) setNotice({ text, key: Date.now() });
      }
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
  // The escrowed tips this wallet sent (`GlassWallet.tips`), so Activity
  // shows their state; every tip's label is its payment's own (`tipHandle`).
  const [tipBook, setTipBook] = useState({ tips: [] });
  // The X handles this wallet is linked to and those it is owed payouts
  // under (`{ links, owed }`, tips.js `tipHandles`), as saved: Request's
  // settings list the links, and Activity labels a received tip with the
  // handle kept for its account.
  const [tipEntries, setTipEntries] = useState(() => (NAMES ? savedTipHandles() : tipHandles(null, null)));
  const showTipEntries = () => setTipEntries((prev) => {
    const next = savedTipHandles();
    return JSON.stringify(prev) === JSON.stringify(next) ? prev : next;
  });
  useStoredBy(NAME_KEY, showTipEntries, null);
  useStoredBy(OWED_KEY, showTipEntries, null);
  // Received tips are labelled from the wallet's own record of the
  // addresses it handed the names service (`tipVia`, durable), with the
  // handle this browser keeps for the account, else "Tip via X".
  const tipAccounts = useMemo(() => accountHandles(tipEntries), [tipEntries]);
  const shownTransfers = useMemo(() => {
    const marked = needingToken.length ? transfers.map((t) => (t.withdrawal && needingToken.includes(t.id) ? { ...t, withdrawal: { ...t.withdrawal, needsToken: true } } : t)) : transfers;
    return NAMES ? markReceivedTips(markTips(marked, tipBook.tips), tipAccounts) : marked;
  }, [transfers, needingToken, tipBook, tipAccounts]);
  const contactRequests = useMemo(
    () => contactRequestRows({ sent: book.sent, received: book.received, requested: shownRequested, transfers: shownTransfers, mailboxPayments: book.mailboxPayments, hidden: hiddenRequests }),
    [book.sent, book.received, shownRequested, shownTransfers, book.mailboxPayments, hiddenRequests],
  );
  // The requests introductions carried, Activity's until paid: the wallet
  // says which it has paid (a payment to one's address, landed or not, which
  // stands for it in the history) and which are settled, every payment to
  // them confirmed (`settled`, the check its dismissal makes).
  const introduced = useMemo(
    () => book.introductions.flatMap((introduction) => introduction.requests.filter((request) => !request.paid).map((request) => ({ introduction, request }))),
    [book.introductions],
  );
  // The question a wallet restored here is asked about its X handle, as
  // saved for the wallet open (tips.js, `RESTORE_KEY`): `RestoreHandle`
  // shows while it is open (`restoreOpen`).
  const [restoreAsk, setRestoreAsk] = useState(() => (NAMES ? shownRestore(walletView) : null));
  // Whether it is one this page holds unsaved (`restoreUnsaved`).
  const [restoreHeld, setRestoreHeld] = useState(() => (NAMES ? restoreUnsaved(walletView) : false));
  // For the wallet the screen shows (its view, `shownView`).
  const showRestore = () => {
    setRestoreAsk(shownRestore(shownView.current));
    setRestoreHeld(restoreUnsaved(shownView.current));
  };
  useStoredBy(RESTORE_KEY, showRestore, null);
  useEffect(() => {
    if (NAMES) showRestore();
  }, [walletView]);
  // The wallet generation whose question the user put off for this page
  // (Not now, offered once an answer could not be saved): it is shown
  // again after a reload.
  const [restoreDeferred, setRestoreDeferred] = useState(null);
  // The profiles of the handles this wallet tipped (`PROFILES_KEY`), as
  // saved: Send's suggestions and Activity's pictures.
  const [savedProfiles, setSavedProfiles] = useState(() => (NAMES ? readJson(PROFILES_KEY, {}) : {}));
  useStoredBy(PROFILES_KEY, setSavedProfiles, {});
  const xProfiles = useMemo(() => tipProfiles(savedProfiles), [savedProfiles]);
  const tipped = useMemo(() => (NAMES ? tippedHandles(shownTransfers, xProfiles) : []), [shownTransfers, xProfiles]);
  // A tip made: its handle's profile kept in the wallet it was read for
  // (`view`), and shown if that is still the wallet open. Kept only once
  // the wallet says the payment was made, so a tip that failed unpaid
  // leaves no suggestion. Best effort: a profile not saved only leaves the
  // handle without its name.
  const keepTipProfile = (view, profile) => {
    if (!isView(view)) return;
    saveTipProfile(view, profile).then(() => setSavedProfiles(readJson(PROFILES_KEY, {})), () => {});
  };
  // Change this wallet's tip handles (`updateTipHandles`) in the wallet
  // `view` is bound to, and show the link saved. Every write of them is
  // made here, decided on the pair as saved: nothing about them is kept in
  // memory to be written later, so a failed write is dropped, and made again
  // only by whatever asks for it again (the next top-up, the claim's retry).
  const changeTipHandles = async (view, change) => {
    const saved = await updateTipHandles(view, change);
    // The current wallet's, whichever that is by now.
    showTipEntries();
    return saved;
  };
  // The tips' sync, from the refresh: at most every TIP_CHECK_MS it has the
  // wallet bring its escrowed tips up to date (`refresh_tips`: final tips
  // handed to the service, claims, take-backs cut short, expired tips taken
  // back) and collect the payouts the service keeps for this wallet's claims
  // (`collect_payouts`) under the linked handle and under every handle
  // linked to it before, until the service owes it none there (for the
  // linked handle, only when its listing of waiting tips shows a payout,
  // or by the claim the sync makes of them, `claimInBackground`); every
  // TOP_UP_MS it tops the linked handle's bundles up when few are left
  // unused. Collection also runs on the first refresh after a claim
  // (`collectNow`), which credits the claim's handoffs, so the service is
  // told at once; and, while a payout collected is still arriving
  // (`arriving`: its coin pending its sigil, or its sweep not signed yet),
  // on refreshes at most every PAYOUT_CHECK_MS, so the wallet event of its
  // landing brings the acknowledgement within seconds.
  // The wallet work begun on is bound to, by `token`, its view token
  // (wallet-view.js: the wallet the screen shows, by default): one wallet,
  // its identity and keyfile instance (`sameWallet`), whatever its metadata
  // generation does meanwhile (unknown while the registry cannot be saved,
  // known once it can). It gives the names calls (client-wallet.js,
  // `names.as`), each bound to the latest view shown of that wallet, so
  // refused once another wallet or another copy of this one is open;
  // whether that wallet is still the one shown (`current`); and a binding of
  // its metadata made when asked (`view()`), for the storage as it is then.
  // Null while no read has named the wallet shown yet.
  const walletSession = (token = shownView.current) => {
    if (!token) return null;
    const generation = walletGeneration.current;
    // Before any read has named the wallet shown, the token is the latest
    // known of it.
    const current = () => generation === walletGeneration.current && (!shownView.current || sameWallet(shownView.current, token));
    const live = () => (sameWallet(shownView.current, token) ? shownView.current : token);
    return {
      token,
      view: () => metadata.bind(token.identity),
      names: new Proxy({}, { get: (_, call) => (...args) => NAMES.as(live())[call](...args) }),
      current,
    };
  };
  // A wallet installed in the tab starts these afresh (the switch, below),
  // so a sync of the wallet before cannot time or skip the next one's.
  const freshTipChecks = () => ({ checked: 0, collected: 0, toppedUp: 0, low: null, collectNow: false, arriving: false, tried: {} });
  const tipsChecked = useRef(freshTipChecks());
  // A wallet restored here whose user answered which X handles it linked
  // (`RestoreHandle`), on each tips' check until it is done, across
  // reloads: each typed handle is asked of the service (`ownAccount`: the
  // account it names, held by the key this wallet derives for that
  // account), so a handle is this wallet's only when the service names a
  // key of this wallet's for it. For each such account, and each account
  // the restored keyfile records (`savedAccounts`) whatever its handle
  // names now, typed or not, even when none was typed, it takes up the
  // addresses the account's uploads named (`recover`), so it watches every
  // address a sender may have been given for it though its backup
  // predates the uploads, and collects every payout the service keeps for
  // the account's key under any handle (`collectOwed`): this browser may
  // not know a handle the wallet claimed under, and a payout to an address
  // past the uploads' is found from its claim's hint. A handle with a
  // payout still arriving is collected on as owed from then on. The handles
  // held are linked, as many as the cap leaves room for, and collected on
  // and topped up as a claim's link is; the user is told once which typed
  // handles are not this wallet's, and which the cap left out. The question
  // ends in the same transaction (`updateRestore`), so a failure anywhere
  // leaves it for the next check, with nothing said.
  const finishRestore = async (session) => {
    const { view, token, names, current } = session;
    try {
      // The question that stands, as the page shows it: an earlier
      // restore's owed recovery waits while a later one's question is open.
      const handles = restoreRecovery(restoreFor(view(), token).shown);
      if (!handles) return;
      const found = [];
      const strangers = [];
      for (const handle of handles) {
        const id = await names.ownAccount(handle);
        if (isAccountId(id)) found.push({ handle, id });
        else strangers.push(handle);
      }
      // The accounts to recover: those the typed handles name, and every
      // one the restored keyfile records, whoever holds its handle now (a
      // tip paid to an address its uploads named, and the payouts its key
      // is owed, are this wallet's still). Only `found` is linked.
      const accounts = [...new Set([...found.map(({ id }) => id), ...(await names.savedAccounts()).filter(isAccountId)])];
      // Every payout the service keeps for each account's key, whatever
      // handle its tip was claimed under: this browser may know none of
      // them. One still arriving keeps its handle collected on.
      const payouts = [];
      for (const id of accounts) {
        await names.recover(id);
        const owed = await names.collectOwed(id);
        notePayouts(owed, session);
        payouts.push(...owed.map((payout) => ({ ...payout, account: id })));
      }
      let over = [];
      const done = await updateRestore(view(), token, (saved) => restoreDone(saved, handles), (saved) => {
        over = restoreOverCap(saved, found);
        return restoredHandles(saved, found, payouts);
      });
      if (payouts.some((p) => p.state === "credited")) setTimeout(() => refreshRef.current?.(), 0);
      if (!done || !current()) return;
      showTipEntries();
      showRestore();
      const notes = [strangers.length ? notLinkedMessage(strangers) : "", over.length ? overCapMessage(over) : ""].filter(Boolean);
      if (notes.length) {
        setFailure({
          key: Date.now(),
          title: strangers.length + over.length > 1 ? "X handles not linked" : "X handle not linked",
          detail: notes.join(" "),
          ...(over.length ? {} : { actionLabel: "Link X handle", action: () => { setFailure(null); openClaim(); } }),
        });
      }
    } catch {}
  };
  // The restore's question answered for the wallet it was shown for
  // (`shown`, the tab's wallet generation then): the handles typed, or null
  // for none. Refused, with nothing saved, once another wallet is
  // installed. A save that fails leaves the question open and rejects with
  // words to show (`RESTORE_SAVE_FAILED`): `RestoreHandle` then offers Not
  // now, which puts the question off for this page.
  const answerRestore = async (handles, shown) => {
    let session = null;
    try {
      await opened;
      if (shown !== walletGeneration.current) return;
      session = walletSession();
      if (!session) return;
      await updateRestore(session.view(), session.token, (saved) => restoreAnswered(saved, handles));
      if (!session.current()) return;
      showRestore();
      // Taken up on the next refresh, not a sync interval later.
      if (handles?.length) {
        tipsChecked.current.checked = 0;
        setTimeout(() => refreshRef.current?.(), 0);
      }
    } catch (e) {
      // Another wallet installed meanwhile: its own question shows.
      if (!session?.current() || e?.walletChanged) return;
      throw new Error(RESTORE_SAVE_FAILED, { cause: e });
    }
  };
  // `token`: the view of the read that asked for it (`refresh`), else the
  // wallet shown.
  const checkTips = async (token = shownView.current) => {
    if (!NAMES) return;
    try {
      const now = Date.now();
      // One wallet throughout: every read and write of its tip handles, and
      // every call to the names service, is bound to the wallet this sync
      // began for (`session`, by its view), and refused (ending the sync)
      // once another copy is open.
      const session = walletSession(token);
      if (!session) return;
      const { view, names, current } = session;
      // A restore's question this page holds unsaved is written as soon as
      // storage takes it, on every refresh until then.
      if (NAMES.heldAsk?.(token)) {
        await updateRestore(view(), token).catch(() => {});
        if (current()) showRestore();
      }
      const asking = confirmReceived(session);
      if (asking) await asking;
      const checks = tipsChecked.current;
      const due = now - checks.checked >= TIP_CHECK_MS;
      const arrivingDue = checks.arriving && now - checks.collected >= PAYOUT_CHECK_MS;
      if (due || checks.collectNow || arrivingDue) {
        checks.collectNow = false;
        checks.collected = now;
        if (due) {
          checks.checked = now;
          await finishRestore(session);
          const changes = await names.refresh();
          // Activity shows a take-back's or a claim's change at once. A tip
          // escrowed with another tip service changed nothing: Activity
          // already says so (`tipState`).
          if (changes.some((c) => c.type !== "failed" && c.type !== "other_service")) setTimeout(() => refreshRef.current?.(), 0);
        }
        const handles = readTipHandles(view());
        let arriving = false;
        for (const entry of payoutEntries(handles)) {
          // Each linked handle's tips waiting at the service are listed,
          // one listing a check, and claimed when one is due
          // (`claimInBackground`); its payouts are then the claim's own
          // collection, or, with none claimed, collected as any handle's
          // only when the listing shows one.
          const linked = linkedAccount(handles, entry.id)?.handle === entry.handle;
          const found = due && linked ? await claimInBackground(session, entry) : null;
          const payouts = found?.payouts ?? (found && !found.waiting.some((t) => t.payout) ? [] : await names.collect(entry.handle, entry.id).catch(async (e) => {
            // Owed nothing there: that entry alone leaves the owed list,
            // as saved when it is written (`settled`); kept if that fails.
            if (releases(e)) await changeTipHandles(view(), (saved) => settled(saved, entry)).catch(() => {});
            return [];
          }));
          notePayouts(payouts, session);
          if (payouts.some((p) => p.state === "arriving")) arriving = true;
          // A payout credited: Activity and the claim show it at once.
          if (payouts.some((p) => p.state === "credited")) setTimeout(() => refreshRef.current?.(), 0);
        }
        checks.arriving = arriving;
      }
      const book = await names.list();
      if (current()) setTipBook((prev) => (JSON.stringify(prev) === JSON.stringify(book) ? prev : book));
      const { links } = readTipHandles(view());
      if (links.length && now - checks.toppedUp >= TOP_UP_MS) {
        checks.toppedUp = now;
        checks.low ??= topUpLow((await names.status()).max_bundles);
        for (const entry of links) {
          await names.topUp(entry.handle, entry.id, checks.low).catch(async (e) => {
            // Another wallet holds the handle now, or none does: this one
            // is linked there no more, and collects it as owed. The top-up
            // says so only once this wallet has taken up the addresses the
            // account's uploads named; any other failure (the service out
            // of reach, say) leaves the link as it is. If the unlink cannot
            // be saved, the link stays, collected on, and the next top-up
            // asks again.
            if (e?.namesCode === "key" || e?.namesCode === "not_registered") {
              await changeTipHandles(view(), (saved) => unlinked(saved, entry)).catch(() => {});
            }
          });
        }
      }
    } catch {}
  };
  // The tips' sync of a linked entry (`{ handle, id }`): it lists the tips the service
  // holds for it (`waiting_tips`) and, when one is due (tips.js,
  // `claimableTips`: waiting, not expired, and not waiting out an earlier
  // failure), claims them as the page does (`claim_tips`), in the
  // session the sync began for: so a tip that reaches the service after
  // the page's claim looked (one sent before the link that the service
  // did not hold yet, or one escrowed while the handle had no unused
  // bundle) comes in without the page. One claim at a time per wallet (`oneClaim`): none is made while another, the
  // page's or this one's, is in flight, nor while the page is open on
  // anything but the outcome of a claim for this handle, which it then
  // shows moving. Returns the listing and the claim's collection
  // (`payouts`, null when nothing was claimed), or null when the listing
  // failed: refused because another wallet holds the handle now, or none
  // does, the top-up this sync runs unlinks it (as it always does).
  const claimInBackground = async (session, { handle, id }) => {
    const { names, current } = session;
    const checks = tipsChecked.current;
    let waiting;
    try {
      waiting = await names.waitingTips(handle, id);
    } catch (e) {
      if (releases(e)) checks.toppedUp = 0;
      return null;
    }
    const now = Date.now();
    const due = claimableTips(waiting, checks.tried, now);
    const shown = claimViewRef.current;
    const pageBusy = claimOpenRef.current && !(shown?.step === "claimed" && sameSession(shown.session, session) && shown.handle === handle && shown.id === id);
    if (!due.length || claimTurn.current || pageBusy || !current()) return { waiting, payouts: null };
    let claims = null;
    try {
      claims = await oneClaim(() => names.claimTips(handle, id));
    } catch (e) {
      if (current() && !e?.walletChanged) checks.tried = afterBackgroundClaim(checks.tried, null, due, now);
      return { waiting, payouts: null };
    }
    if (!current()) return { waiting, payouts: claims.payouts };
    checks.tried = afterBackgroundClaim(checks.tried, claims, due, now);
    if (claims.attempts.some((a) => releases({ namesCode: a.namesCode }))) checks.toppedUp = 0;
    showBackgroundClaim(session, { handle, id }, waiting, claims);
    return { waiting, payouts: claims.payouts };
  };
  // A background claim's outcome, told as a page's claim the user closed
  // is: its rows kept in the claim's state (`claimView`) with the page
  // left as it is, so the "Your tips arrived" banner and its backup prompt
  // show once a tip is in. Rows shown already move by its answers
  // (`withClaim`); with the page closed and its banner dismissed, only
  // those not settled are kept, and the banner is offered again for the
  // tips this claim brings. With the page open on this handle's claim,
  // its rows move as it is watched.
  const showBackgroundClaim = (session, { handle, id }, waiting, claims) => {
    const open = claimOpenRef.current;
    const fresh = !open && backupAskedRef.current;
    const brought = claims.attempts.some((a) => a.claimed !== null && a.claimed !== undefined);
    setClaimView((prev) => {
      const same = !!prev?.rows && sameSession(prev.session, session) && prev.handle === handle && prev.id === id;
      if (open) {
        if (!same) return prev;
        const rows = withClaim(prev.rows, waiting, claims);
        return rows === prev.rows ? prev : { ...prev, rows };
      }
      const rows = withClaim(same ? (fresh ? prev.rows.filter((r) => !rowSettled(r)) : prev.rows) : [], waiting, claims);
      if (!rows.some((r) => r.state === "arriving" || r.state === "confirmed")) return prev;
      return { step: "claimed", handle, id, linked: true, rows, session };
    });
    if (!open && brought) setBackupAsked(false);
    // As after the page's claim: collect at once, so the service is told.
    if (claims.attempts.length) {
      tipsChecked.current.collectNow = true;
      setTimeout(() => refreshRef.current?.(), 0);
    }
  };
  checkTipsRef.current = checkTips;
  // Takes back the one tip a row shows, by its escrow, in the wallet whose
  // row it is: refused, with nothing said, once another is installed.
  const takeBackTip = async (handle, escrow) => {
    const shown = walletGeneration.current;
    let session = null;
    try {
      await opened;
      if (shown !== walletGeneration.current) return;
      session = walletSession();
      if (!session) return;
      await session.names.takeBack(handle, escrow);
      if (session.current()) tipsChecked.current.checked = 0;
    } catch (e) {
      if (!session?.current() || e?.walletChanged) return;
      setFailure({
        key: Date.now(),
        title: `Could not take back the tip to @${handle}`,
        detail: e?.giftCode === "AlreadySwept" ? "It was claimed, or taken back from another copy of this wallet." : e?.giftCode === "NothingToSweep" ? "The tip has not landed yet. Try again in a moment." : namesErrorMessage(e, handle),
      });
    }
    refresh();
  };

  // The claim of tips to an X handle, as `ClaimTips` shows it (null:
  // closed); kept after the page closes while its tips arrive, so the
  // backup is still asked for once they are in.
  const [claimView, setClaimView] = useState(null);
  const [claimOpen, setClaimOpen] = useState(false);
  // The claim's rows move only by tips.js `claimRowAfter`. Besides the
  // claim's own answers, two things move them, both for the wallet session
  // the claim was made in: the payouts any collection of this tab finds
  // (`collect_payouts`, `collect_owed`), and the wallet's own word on which
  // of the rows' payout coins it holds (`received`). The wallet's saved
  // state is shared by every tab, and each call reads the latest, so a
  // payout another tab credited (and told the service, which then lists it
  // no more) is still seen here. The wallet is asked on each refresh only
  // while a row with a known coin is not confirmed: never once every row is
  // settled. Never by a payment to the address a claim named, which another
  // copy of the wallet may have issued too.
  const claimViewRef = useRef(null);
  claimViewRef.current = claimView;
  const claimOpenRef = useRef(false);
  claimOpenRef.current = claimOpen;
  const sameSession = (a, b) => !!a && !!b && sameWallet(a.token, b.token);
  const moveClaimRows = (session, move) => {
    if (!session.current()) return;
    setClaimView((prev) => {
      if (!prev?.rows || !sameSession(prev.session, session)) return prev;
      const rows = move(prev.rows);
      return rows === prev.rows ? prev : { ...prev, rows };
    });
  };
  const notePayouts = (payouts, session) => {
    moveClaimRows(session, (rows) => withPayouts(rows, payouts));
  };
  // Null, asking nothing, when no row needs it.
  const confirmReceived = (session) => {
    const shown = claimViewRef.current;
    const coins = shown?.rows && sameSession(shown.session, session) ? coinsToCheck(shown.rows) : [];
    if (!coins.length) return null;
    return session.names.received(coins).then((held) => moveClaimRows(session, (rows) => withReceived(rows, held)), () => {});
  };
  const [backupAsked, setBackupAsked] = useState(false);
  const backupAskedRef = useRef(false);
  backupAskedRef.current = backupAsked;
  // The claim of this tab in flight (the page's, or the sync's,
  // `claimInBackground`), or null: one at a time. The page's waits for
  // the sync's to end; the sync makes none while one is in flight.
  const claimTurn = useRef(null);
  const oneClaim = async (run) => {
    while (claimTurn.current) await claimTurn.current.catch(() => {});
    const running = run();
    claimTurn.current = running;
    try {
      return await running;
    } finally {
      if (claimTurn.current === running) claimTurn.current = null;
    }
  };
  // The wallet's side of a claim (tips.js, `claim`), bound to the wallet it
  // begins in (`session`): its handle is saved there (`keep`, through a
  // binding of the wallet's metadata made as it saves) before anything is claimed, and nothing is saved, registered or claimed once
  // another wallet is installed, the refusal saying so (`walletChanged`)
  // rather than blaming storage.
  const namesSide = ({ view, names, current }) => NAMES && {
    register: names.register,
    // Whether linking the account would take the wallet past the cap, as
    // saved now: then nothing is registered.
    full: async (id) => linkFull(readTipHandles(view()), id),
    keep: (handle, id, link) => changeTipHandles(view(), (saved) => {
      const entry = { handle, id };
      if (link && linkFull(saved, id)) throw Object.assign(new Error(LINK_CAP_MESSAGE), { linkFull: true });
      return link ? linkedTo(saved, entry) : collecting(saved, entry);
    }).catch((e) => {
      if (e?.linkFull) throw e;
      if (!current()) throw walletChangedError(e);
      throw e;
    }),
    topUp: async (handle, id) => names.topUp(handle, id, topUpLow((await names.status()).max_bundles)),
    waitingTips: names.waitingTips,
    claimTips: names.claimTips,
  };
  // The claim's states as `session`'s wallet enters them, each carrying it,
  // so what a state offers next (Retry, Link, Link it here) acts for that
  // wallet alone. A state entered once another wallet is installed is not
  // shown: the switch has closed the claim (below). `registered`: the claim
  // follows this wallet's registration of the handle (a link, not a check
  // of one linked before), which its states carry.
  const claimState = (session, registered = false) => (state) => {
    if (!session.current()) return;
    // The claim credited the handoffs it was answered with: collect at
    // once, so the service is told, rather than a sync interval later.
    if (state.step === "claimed") {
      tipsChecked.current.collectNow = true;
      setTimeout(() => refreshRef.current?.(), 0);
    }
    setClaimView({ ...state, ...(registered ? { registered: true } : {}), session });
  };
  // A claim begun on the wallet shown when it was asked for (`shown`, the
  // tab's wallet generation then), or for `session`, a state's own.
  const claimSessionFor = async (shown, session) => {
    await opened;
    if (session) return session.current() ? session : null;
    if (shown !== walletGeneration.current) return null;
    // A claim link or a sign-in's return opens before any read has named
    // the wallet shown: the first read names it then.
    const token = shownView.current ?? (await wallet.getHistory(1)).view;
    return shown === walletGeneration.current ? walletSession(token) : null;
  };
  const linkClaim = async (code, handle, id, replace, session = null, shown = walletGeneration.current) => {
    const bound = await claimSessionFor(shown, session);
    if (!bound) return;
    await oneClaim(() => linkAndClaim(namesSide(bound), { code, handle, id, replace }, claimState(bound, true)));
  };
  // `link`: the handle is saved as linked, as when the save after its
  // registration failed and the claim is retried; `registered`, the retry
  // of a claim that followed a registration.
  const checkClaim = async (handle, id, link = false, session = null, shown = walletGeneration.current, registered = false) => {
    const bound = await claimSessionFor(shown, session);
    if (!bound) return;
    await oneClaim(() => claimTips(namesSide(bound), handle, claimState(bound, registered), { linked: true, link, id }));
  };
  // The claim of a linked entry (`{ handle, id }`, a Settings row), or,
  // with none, the sign-in that links another handle: a page of the
  // settings it was opened from (`claimPage`).
  const openClaim = (entry = null) => {
    setClaimOpen(true);
    // The entry as saved now: another tab may have changed it.
    const linked = entry && savedTipHandles().links.find((e) => e.id === entry.id && e.handle === entry.handle);
    if (linked) checkClaim(linked.handle, linked.id).catch(() => {});
    else setClaimView({ step: "start" });
  };
  // The sign-in is marked with the wallet it was begun for (its view token,
  // public values), so its return is linked straight away only to that
  // wallet: the return's calls are bound to that view (the claim link's
  // effect, below).
  const signInWithX = async () => {
    const shown = walletGeneration.current;
    setClaimView({ step: "opening" });
    let session = null;
    try {
      await opened;
      if (shown !== walletGeneration.current) return;
      session = walletSession(shownView.current ?? (await wallet.getHistory(1)).view);
      if (shown !== walletGeneration.current) return;
      const url = await session.names.loginUrl();
      if (!session.current()) return;
      try { sessionStorage.setItem(SIGN_IN_KEY, JSON.stringify({ view: session.token, names: NAMES.origin })); } catch {}
      location.assign(url);
    } catch (e) {
      if (session && !session.current()) return;
      setClaimView({ step: "start", message: namesErrorMessage(e) });
    }
  };
  // Retry acts for the wallet the failed state was entered in, and only
  // while it is still the one installed: otherwise the claim is closed.
  const retryClaim = () => {
    const state = claimView;
    const session = state?.session ?? null;
    if (session && !session.current()) {
      setClaimView(null);
      setClaimOpen(false);
      return;
    }
    if (state?.retry?.code) linkClaim(state.retry.code, state.handle, state.id, state.retry.replace, session).catch(() => {});
    else if (state?.handle && state?.id) checkClaim(state.handle, state.id, !!state.retry?.link, session, walletGeneration.current, state.registered === true).catch(() => {});
    else setClaimView({ step: "start" });
  };
  const shownClaim = claimView;
  const claimArrived = !!shownClaim?.rows && claimLanded(shownClaim.rows);
  // After a post is claimed for a waiting withdrawal: claim it now.
  const claimAfterUnlock = () => {
    withdrawalsChecked.current = { checked: 0, retried: 0 };
    refreshRef.current?.();
  };
  // For the wallet the history was read under (`view`), throughout: if
  // another is installed meanwhile, the rest of this check is refused and
  // left for the next one. It runs wherever the network names a bridge, even while Withdraw is not
  // offered (`configured`, withdraw.js), so a withdrawal already spent is
  // still claimed.
  const checkWithdrawals = async (view) => {
    if (!wallet.withdrawals.configured) return;
    try {
      const before = await wallet.withdrawals.states(view);
      const now = Date.now();
      if (!withdrawalCheckDue(before, now, withdrawalsChecked.current)) return;
      withdrawalsChecked.current = { checked: now, retried: now };
      const list = await claimWithdrawals({
        list: (token, payment) => wallet.withdrawals.list(view, token, payment),
        // The gate of the bridge `withdrawal` was made for, which its
        // tokens must be of.
        gate: async (withdrawal) => {
          const status = await wallet.withdrawals.status(view, withdrawal.id);
          if (!status.gate) return null;
          await settleWithdrawalTokens(view, status.gate);
          return { gate: status.gate, owner: ownerOf(view) };
        },
        tokens: withdrawalTokens,
        lock: tokenLock,
        hold: tokenHold,
      });
      const stuck = list.filter((w) => w.needs_token).map((w) => String(w.id));
      setNeedingToken((prev) => (prev.join() === stuck.join() ? prev : stuck));
      // Activity shows a change at once; the next check is a while off.
      if (list.some((w) => before.some((b) => b.id === w.id && b.state !== w.state))) setTimeout(() => refreshRef.current?.(), 0);
    } catch {}
  };

  // Ask the Lightning payout service where open Lightning payments stand, every
  // `LIGHTNING_CHECK_MS` while one is recorded, sending or being paid back,
  // apart from the withdrawals' check. Activity shows a change at once.
  // For the wallet the history was read under (`view`), as the withdrawals'
  // check is: if another is installed meanwhile, the rest is refused and
  // left for the next check.
  const lightningChecked = useRef(0);
  // One scan at a time: a slow service's scan is not overlapped by the
  // next, which would ask again for the same payouts.
  const lightningScanning = useRef(false);
  const checkLightning = async (view) => {
    if (!view || lightningScanning.current) return;
    lightningScanning.current = true;
    try {
      const before = await wallet.lightning.list(view, false);
      const now = Date.now();
      if (!before.some((p) => openLightning(p.state)) || now - lightningChecked.current < LIGHTNING_CHECK_MS - 1000) return;
      lightningChecked.current = now;
      const after = await wallet.lightning.list(view, true);
      const changed = after.length !== before.length || after.some((p, i) => p.state !== before[i]?.state || p.reason !== before[i]?.reason);
      if (changed) setTimeout(() => refreshRef.current?.(), 0);
    } catch {
    } finally {
      lightningScanning.current = false;
    }
  };
  const checkLightningRef = useRef(null);
  checkLightningRef.current = checkLightning;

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
    // The fallback refresh, at most a minute apart; while a handle is
    // linked, its tips' sync (`checkTips`) on the same timer whenever it
    // is due, so a tip waiting for it is claimed within half a minute.
    const poll = setInterval(() => {
      // Bridge availability can recover independently of wallet history.
      wallet.withdrawRails?.recheck();
      const now = Date.now();
      if (now - refreshedAt.current >= WALLET_FALLBACK_POLL_MS) refresh();
      else if (NAMES && refreshedAt.current && now - tipsChecked.current.checked >= TIP_CHECK_MS && savedTipHandles().links.length) checkTipsRef.current?.();
    }, NAMES ? TIP_CHECK_MS / 2 : WALLET_FALLBACK_POLL_MS);
    // An open Lightning payment settles in seconds, sooner than the wallet
    // has reason to refresh: it is asked about on its own clock, for the
    // wallet Activity last showed.
    const lightningPoll = setInterval(() => checkLightningRef.current?.(shownView.current), LIGHTNING_CHECK_MS);
    return () => {
      cancelled = true;
      unsubscribe();
      clearInterval(poll);
      clearInterval(lightningPoll);
      clearTimeout(timer);
    };
  }, [screen, refresh]);

  // Panes slide in from the side of the tab they belong to.
  const showTab = useCallback((next) => {
    const order = (value) => TABS.findIndex((t) => t.value === value);
    setBookOpen(false);
    setView((prev) => ({ tab: next, dir: order(next) < order(prev.tab) ? -1 : 1 }));
  }, []);

  // `amount` and `queued` (its id) when a queued payment is sent again.
  // `withdraw`: Send opened for a Bitcoin address, from Activity's Withdraw.
  // `unlock`: straight to the post that unlocks withdrawals, for a claim
  // waiting on a token.
  // `choices`: the disclosure switches as a payment being made again had
  // them (`{ tell, attach }`, null where left alone), so Retry, Send again
  // and Queue keep what the user chose.
  // `choices` (`choicesOf`) also carries the intent the payment was last
  // confirmed as (`reviewed`), and whether its request must still be open
  // (`requireUnpaid`, a request paid from its Activity row).
  const openSend = useCallback((address = "", amount = 0, queued = null, withdraw = false, unlock = false, choices = {}) => {
    if (queued && removedQueued.current.has(queued)) return;
    // Remove only retired queue items: the other scheduled payments and
    // the selected survivor keep their place in Send.
    sendDraft.current.current = filterSendDraft(sendDraft.current.current, (p) => !p.queued || !removedQueued.current.has(p.queued));
    setSendStart((prev) => ({ address, amount, queued, withdraw, unlock, tell: choices.tell ?? null, attach: choices.attach ?? null, reviewed: choices.reviewed ?? null, requireUnpaid: choices.requireUnpaid === true, listed: choices.listed ?? null, key: prev.key + 1 }));
    showTab("send");
  }, [showTab]);

  // The claim link, or the X sign-in back: the claim opens in Activity's
  // settings (the wallet opens on Activity).
  useEffect(() => {
    if (screen !== "wallet" || !pendingClaim) return;
    const intent = pendingClaim;
    pendingClaim = null;
    setClaimOpen(true);
    if (intent.start) return setClaimView({ step: "start" });
    const { returned, started } = intent;
    if (returned.outcome !== "signed_in") return setClaimView({ step: "failed", outcome: returned.outcome, message: signInMessage(returned.outcome) });
    // The code goes only to the names service that issued it: the one this
    // tab's sign-in was started at, or the one a faucet opt-in's link names.
    // With the app's names service another by now, or none named, nothing
    // is sent; signing in again issues a code here.
    const issuer = started ? started.names : returned.service;
    if (!issuer || issuer !== NAMES.origin) {
      const outcome = issuer ? "other_service" : "not_started_here";
      return setClaimView({ step: "failed", outcome, message: signInMessage(outcome) });
    }
    const shown = walletGeneration.current;
    (async () => {
      const session = await claimSessionFor(shown, null);
      if (!session) return;
      // A sign-in this tab did not start (a link from elsewhere: the
      // faucet's opt-in, say) is linked only once the user says so, to the
      // wallet shown then (`session`), and not asked at all when its
      // account is linked here already under that handle, or when the
      // wallet links as many handles as it can.
      if (!started) {
        let saved = tipHandles(null, null);
        try { saved = readTipHandles(session.view()); } catch {}
        if (linkedAccount(saved, returned.id)?.handle === returned.handle) return setClaimView({ step: "linked", handle: returned.handle, message: alreadyLinkedMessage(returned.handle), session });
        if (linkFull(saved, returned.id)) return setClaimView({ step: "full", handle: returned.handle, message: LINK_CAP_MESSAGE, session });
        return setClaimView({ step: "confirm", handle: returned.handle, id: returned.id, code: returned.code, session });
      }
      // One this tab started for another wallet (another, or another copy
      // of this one, was installed while X signed in) is not linked to
      // this one: signing in again links the handle here. The calls of the
      // link are bound to that view as well, so a copy installed after this
      // check is refused (`walletChanged`).
      if (!sameWallet(started.view, session.token)) {
        return setClaimView({ step: "failed", outcome: "other_wallet", message: signInMessage("other_wallet") });
      }
      await linkClaim(returned.code, returned.handle, returned.id, false, session);
    })().catch(() => {});
  }, [screen]);

  useEffect(() => {
    if (screen !== "wallet" || !pendingProtocolPayment) return;
    const payment = normalizeScannedPayment(pendingProtocolPayment);
    pendingProtocolPayment = null;
    if (payment) openSend(payment);
  }, [screen, openSend]);

  // A contact card's link: the contact book, its card in Add contact, once
  // the wallet's view is known (the book's panel is that view's, `usePeople`).
  useEffect(() => {
    if (screen !== "wallet" || !walletView || !pendingProtocolContact) return;
    const card = pendingProtocolContact;
    pendingProtocolContact = null;
    setBookOpen(true);
    people.setPanel({ view: "add", card });
  }, [screen, walletView]);

  // Put on Request what one check of the stored wallet allows: `held`, the
  // request it showed before, if the wallet verified is the one that issued
  // it, else a request that wallet issued ahead, else one made now. No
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
      // may replace it, and with it any address handed out here. Nothing
      // shows meanwhile, and the check is made again once the wallet has
      // opened. A wallet that does not open shows no address.
      if (!walletIsOpen()) {
        // Once, and only when the opening awaited did open a wallet: one
        // that ended with none open (`unlocked: false`) has already
        // settled, and would bring this check straight back, over and over.
        if (!again) {
          const result = await walletOpened();
          if (opening !== requestOpening.current) return;
          if (result?.unlocked !== false) return showChecked(held, opening, true);
        }
        throw new Error("The wallet is not open yet");
      }
      owner = check.owner;
      holds = check.holds;
      if (held && owner && owner === requestOwner.current && holds(held)) next = held;
      else {
        // A request that cannot be taken (its cache could not be written)
        // is made under the wallet's lock, for the wallet this check did
        // verify: the owner stands, so a request of another wallet's is
        // not taken for it.
        try {
          next = check.take() || "";
        } catch {}
        if (!next && typeof owner === "string") {
          try {
            const made = await wallet.createLightningInvoice();
            if (made.owner === owner) next = made.encoded_invoice;
          } catch {}
          if (opening !== requestOpening.current) return;
        }
      }
    } catch {
      if (opening !== requestOpening.current) return;
      owner = undefined;
      holds = () => false;
      next = "";
    }
    if (next !== held) requestUsed.current = false;
    requestOwner.current = next ? owner : null;
    // Noted at once: a check made again before the next render (the wallet
    // changed in another tab) must test the address just selected, not find
    // none and keep it for the owner's sake.
    requestNow.current = next;
    setRequest(next);
    setCheck({ owner: owner ?? null, holds });
  };

  // While Request is open, look again at the wallet stored here, and at the
  // destination on show: the request, or the saved request picked to show. When the
  // wallet is no longer the one Request was checked for, or its keyfile no
  // longer holds that destination (an older file of it restored), what shows
  // is replaced as on a new opening; a saved request no longer held stops
  // showing. A request is never left on screen for a wallet that is not
  // verified to be here.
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
    if (hide && (request || shownRequestNow.current)) setCheck(null);
    let check = { owner: undefined, holds: () => false };
    try {
      check = await wallet.checkStored();
    } catch {}
    if (opening !== requestOpening.current) return;
    const { owner, holds } = check;
    const keep =
      typeof owner === "string" && owner === checked.owner
        ? !request || holds(request)
        : !request && (owner === undefined || (owner === null && checked.owner === null));
    if (keep) {
      setCheck(typeof owner === "string" ? { owner, holds } : { owner: checked.owner, holds: () => false });
      return;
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

  const openRequest = (initialMode = null, contact = null) => {
    setDisplaySelectedRequest(initialMode === "qr");
    setRequestInitialMode(initialMode);
    // Asked under the view of the book that listed it.
    setRequestContact(contact && { ...contact, view: contact.view ?? book.view });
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
  // signed on a fresh address and sent to them authenticated. They show it
  // under the contact until paid or cancelled there. With no contact, the
  // ask is over: back to Activity.
  // The contact's id is the book's that listed it, and the request is sent
  // by that book's wallet (`contact.view`): never another's contact of
  // that id.
  const askContact = async (contact, amount, memo) => {
    if (!contact) return showTab("activity");
    await opened;
    await wallet.contactBook.sendRequest(contact.view, contact.id, amount || null, memo);
    await refreshRef.current?.();
  };

  // The faucet's ask stays on record until an actual payment answers it;
  // admission and proof recovery alone do not establish receipt.
  const offers = useFaucetOffers(wallet.FAUCET, WELCOME_RETRY);
  const { asks: faucetAsks, address: faucetContactAddress, welcomed, busy: faucetBusy, coordinationAvailable: canCoordinateFaucet, onAsk: askFaucet, onDestination: faucetDestination, onReturn: returnToFaucet, notice: faucetNotice, dismissNotice: dismissFaucetNotice, claims: faucetClaims } = useFaucetAsks({
    offers, requests, welcome: savedWelcome, transfers, context: faucetContext, view: walletView,
    openContext: async () => (await requestContextWhenReady(metadataIdentity, renderedGeneration)).faucet,
  });
  const faucetTab = useFaucetTab({
    scope: faucetContext.token, onAsk: askFaucet, onDestination: faucetDestination, onReturn: returnToFaucet,
    offers, asks: faucetAsks, welcomed, busy: faucetBusy,
    coordinationAvailable: canCoordinateFaucet, claims: faucetClaims, notice: faucetNotice,
    tipsFull: tipEntries.links.length >= MAX_LINKED_HANDLES,
  });

  // Get coins: the faucet's page in a new tab, and, opened from Activity, a
  // notice that it is there (elsewhere it would only say so later).
  const openFaucet = () => {
    if (faucetTab.open() && tab === "activity") setNotice({ text: "Faucet opened in a new tab", key: Date.now() });
  };

  // The faucet's own request, from its status: Send's Faucet row pays it, so
  // coins can go back to the faucet.
  const faucetPayRequest = offers.status?.request ?? null;
  const faucetState = { offers, welcomed, claims: faucetClaims };
  // The faucet as a contact on Send's and Activity's contacts cards (Request
  // makes its own row, filtered with its contacts).
  const [parsedFaucet, setParsedFaucet] = useState(null);
  const faucetPayMailbox = parsedFaucet?.request === faucetPayRequest ? parsedFaucet.mailbox : null;
  useEffect(() => {
    if (!faucetPayRequest) return;
    let active = true;
    wallet.parseRequest(faucetPayRequest).then(({ mailbox }) => { if (active) setParsedFaucet({ request: faucetPayRequest, mailbox }); }, () => {});
    return () => { active = false; };
  }, [faucetPayRequest]);
  const faucetContact = wallet.FAUCET
    ? {
        first: faucetPays(faucetState),
        line: faucetLine({ ...faucetState, welcomedAgo: welcomed ? timeAgo(welcomed) : "" }),
        request: faucetPayRequest,
        // Its request's mailbox, by which Send tells a payment to it.
        mailbox: faucetPayMailbox,
        onSend: faucetPayRequest ? () => openSend(faucetPayRequest) : null,
        onRequest: openFaucet,
      }
    : null;

  // The canonical address identifies the welcome and the Faucet's label in
  // Activity. Every address asked for the faucet is labelled, as are the ones
  // it paid before, and the faucet's own request's mailbox (`mailbox:<hex>`,
  // which names a payment sent), so a payment to it reads Faucet.
  useEffect(() => {
    if (screen !== "wallet" || !wallet.FAUCET || !faucetContactAddress || !faucetContext.current()) return;
    const addresses = [faucetContactAddress, faucetPayMailbox && `mailbox:${faucetPayMailbox}`, ...requests.filter((entry) => entry.faucet).map((entry) => entry.address)].filter(Boolean);
    const missing = addresses.filter((address) => payees[address] !== "faucet");
    if (missing.length) rememberPayees(Object.fromEntries(missing.map((address) => [address, "faucet"])));
  }, [screen, faucetContext, faucetContactAddress, faucetPayMailbox, requests, payees, rememberPayees]);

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
      detail: "A queued payment was already sent. Nothing was sent.",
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
      if (!current()) throw Object.assign(new Error("This wallet was replaced"), { walletChanged: true });
      const ids = removed();
      if (ids.length) throw Object.assign(new Error("Scheduled payment changed"), { removedQueued: ids });
    };
    const ids = removed();
    if (ids.length) return { accepted: false, ...rejectRemoved(ids, false) };
    setFailure(null);
    // The wallet the payment is made in: the one its review decided its
    // payee under (each intent's `view`; a withdrawal names its bridge
    // status's and a Lightning payment its payout terms', each asked of
    // Send's wallet). Never the screen's wallet now: one installed since the
    // review is not the one the payment was confirmed in, and the payment is
    // refused in it (`bound`).
    const view = scheduled[0]?.reviewed?.view ?? payment.withdraw?.view ?? payment.lightning?.view ?? payment.tip?.view ?? null;
    if (!view) return { accepted: false, reason: "The wallet is still opening" };
    const context = { holder, saved, current, removed, beforePay, rejectRemoved, report, view };
    const operation = payment.withdraw ? sendWithdrawal(payment.withdraw, report)
      : payment.lightning ? sendLightning(payment.lightning, report)
      : payment.tip ? sendTip(payment.tip, context)
      : sendPayments(scheduled, !!payment.batch, context);
    // An unexpected error cannot establish that no payment was made.
    operation.catch((e) => report({ key: Date.now(), title: "Could not send payment", detail: uiError(e, "Could not send payment") }, "unknown"));
    return { accepted: true };
  };

  // A request paid from its Activity row, by the request: "sending" from its
  // slide on, so the row offers no second slide for a payment still being
  // made, whatever row shows the request by then; `{ refused }`, the reason,
  // once `send` reports that no payment was made, which the row says and
  // which leaves the request payable. A payment that may have been made
  // stays "sending" until its transfer is listed and the row gives way to it.
  //
  // Both are the view's (`view`, the book's that listed the row) that made
  // the payment, which it is made in: kept for that view, and shown only
  // while the screen shows it, so another wallet's rows, another copy of
  // the same seed's included, start with none held.
  const [rowPaymentsShown, setRowPayments] = useState({ view: null, rows: {} });
  const rowPayments = sameShown(rowPaymentsShown.view, walletView) ? rowPaymentsShown.rows : {};
  const payingRows = useRef({ view: null, rows: new Set() });
  // `listed`, where the row was (payment-intent.js): that listing must
  // still hold the request open when the wallet pays it.
  const payFromRow = (view, request, amount, { listed = null, ...to } = {}) => {
    if (!sameShown(payingRows.current.view, view)) payingRows.current = { view, rows: new Set() };
    const paying = payingRows.current.rows;
    if (paying.has(request)) return false;
    const mark = (state) => setRowPayments((now) => (sameShown(now.view, view) ? { view, rows: { ...now.rows, [request]: state } } : { view, rows: { [request]: state } }));
    const refuse = (refusal) => {
      paying.delete(request);
      mark({ refused: refusal?.reason || "Payment was not started" });
    };
    // A row shows no switch: its payment carries no card, whatever the
    // sharing setting says, and tells nobody; its request must still be
    // open when the wallet pays it, so a row another tab paid is not paid
    // again.
    let reviewed;
    try {
      reviewed = makeIntent({ to: request, amount, disclosure: { tell: null, attach: false }, view, requireUnpaid: true, listed });
    } catch (e) {
      refuse({ reason: uiError(e, "Payment was not started") });
      return false;
    }
    const result = send({ address: request, amount, tell: false, attach: false, reviewed, ...to }, refuse);
    if (result.accepted !== true) {
      refuse(result);
      return false;
    }
    paying.add(request);
    mark("sending");
    return true;
  };

  const latestDraftPayment = (item, holder) => {
    const entry = item.intent && holder.current?.list.find(p => p.intent === item.intent);
    return entry ? { ...item, amount: entry.amount, choices: choicesOf(entry) } : item;
  };

  // Queueing transfers the attempt's draft entries into the optimistic
  // queue, including when its durable save needs retrying. An entry is the
  // attempt's own by its intent token alone, so a later independent draft
  // stays, even one for the same payee and amount; a new payee read onto an
  // entry gives it a new token. An amount changed on the pad since the
  // refusal is the one queued, with the switches as that entry has them, so
  // the entry never stays behind as a second payment of the same intent.
  // What a queued row keeps of `payment` besides its request and amount:
  // its switches, as reviewed where left alone (`choicesOf`), and the
  // intent its slide confirmed, under the queue id `id`, where that is the
  // amount queued: Send again shows the switches, and its slide, with
  // nothing changed, pays that intent. A row an older build saved has
  // neither, and its Send again is a review like any other.
  const queuedTerms = (payment, id) => {
    const { reviewed, requireUnpaid, listed, ...choices } = choicesOf(payment);
    const kept = reviewed && reviewed.amount === payment.amount && reviewed.to === payment.address ? makeIntent({ ...reviewed, id }) : null;
    return { ...Object.fromEntries(Object.entries(choices).filter(([, v]) => v !== null)), ...(kept ? { reviewed: kept } : {}), ...(requireUnpaid ? { requireUnpaid } : {}), ...(listed ? { listed } : {}) };
  };
  // The queue written is that of the wallet the payments were reviewed in
  // (`view`): Queue does nothing once the screen has moved on (`current`;
  // another copy of the wallet shown retires it, `retireShown`), and the
  // write itself is refused under the wallet lock if another is open by
  // then (`updateQueued`'s view).
  const queuePayments = (items, { holder, current, view }) => {
    const created = new Date().toISOString();
    const ids = items.map((p) => p.queued ? null : randomToken(8));
    let edits, owners;
    return function queue() {
      if (!current()) return;
      if (!edits) {
        const payments = items.map(item => latestDraftPayment(item, holder));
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
            value: { ...(expected ?? previous?.value), id, address: payment.address, amount: payment.amount, ...queuedTerms(payment, id), created: expected?.created ?? previous?.value.created ?? created, edit: randomToken(8) },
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
            ? { ...saved, address: edit.value.address, amount: edit.value.amount, tell: edit.value.tell, attach: edit.value.attach, reviewed: edit.value.reviewed, edit: edit.value.edit }
            : saved;
        });
        return [...updated, ...edits.filter((edit) => owns(edit) && edit.create && !list.some((p) => p.id === edit.id)).map((edit) => edit.value)];
      }, () => {
        // Once saved, the durable row is the only record of these terms.
        // A row another tab then pays is not created again by a
        // later Queue that still carries its ID.
        for (const edit of edits) if (owns(edit)) owners.delete(edit.id);
      }, view);
    };
  };

  // The driver classifies each attempt while holding its wallet turn. Both
  // singleton and batch recovery use that evidence, never a separate global
  // history count that another tab could advance between wallet calls.
  const sendPayments = async (scheduled, batch, context) => {
    const { holder, saved, current, removed, beforePay, rejectRemoved, report, view } = context;
    let items = scheduled;
    let attempted = false;
    const total = items.reduce((sum, p) => sum + p.amount, 0);
    const title = batch ? `Sending ${formatBtc(total)} to ${items.length} payees` : `Sending ${formatBtc(total)}`;
    const complete = () => items.forEach((p) => completeQueued(p.queued));
    try {
      await opened;
      if (!current()) return;
      beforePay();
      attempted = true;
      // Queued sends are paid under their queue ids: the wallet keeps each
      // with its payment, so one this tab paid and could not mark done (it
      // closed first, or the queue's write failed) is not paid again.
      // Only a contact can be told who paid (the opt-in on the pad).
      // Each payment is the intent its slide confirmed (`reviewed`): the
      // wallet carries out its disclosure or refuses it, and pays its id
      // once, whatever attempt asks.
      if (batch) await wallet.payMany(view, items.map((p) => p.reviewed), { beforePay });
      else await wallet.pay(view, items[0].reviewed, { beforePay });
      if (!current()) return;
      complete();
      refresh().then(() => current() && wallet.deliverPending());
      return;
    } catch (e) {
      if (!current() || e?.walletChanged) return;
      if (attempted && Array.isArray(e?.paidIntents) && e.paidIntents.length) {
        // Paid before, under these intents' ids (the one each slide
        // confirmed, a queued row's under its queue id): those payments are
        // done, and a queued one's row is too. Nothing was paid now, so the
        // others in this send are not paid either: they go back to Send,
        // without the payments already sent, to review and send again.
        const paid = new Set(e.paidIntents);
        const done = items.filter((p) => paid.has(p.reviewed?.id));
        for (const p of done) if (p.queued) completeQueued(p.queued);
        // A draft entry is one already sent by the intent it was last slid
        // for, or as the very entry of a payment done.
        const sent = (entry) => paid.has((entry.reviewed ?? entry.slid)?.id) || done.some((p) => p.intent && entry.intent === p.intent);
        refresh();
        if (done.length === items.length) {
          report({ key: Date.now(), title: "Already sent", detail: `${batch ? "These payments were" : "This payment was"} sent earlier, and ${batch ? "are" : "is"} in Activity.`, actionLabel: "Refresh", action: () => current() && refresh() }, "made");
          return;
        }
        // Named by payee alone: the draft's amount may have been changed
        // since the row was paid, and Activity shows what was paid.
        const named = done.map((p) => `the payment to ${p.recipient?.payee?.name || (p.recipient?.mailbox && nameAtMailbox(p.recipient.mailbox)) || shortAddress(p.recipient?.address || p.address)}`).join(", ");
        return report({
          key: Date.now(),
          title: "Some payments already sent",
          detail: `Already sent earlier, and in Activity: ${named}. Nothing was sent now. Review the other payments and send them again.`,
          actionLabel: "Review payments",
          action: () => {
            if (!current()) return;
            holder.current = filterSendDraft(holder.current ?? saved, (p) => !sent(p));
            setFailure(null);
            openSend();
          },
        }, "not-made", { removedQueued: done.map((p) => p.queued).filter(Boolean), sentPayments: done.map((p) => p.id) });
      }
      const outcome = attempted ? e?.paymentOutcome ?? "unknown" : "not-made";
      if (outcome === "made") {
        complete();
        report(e?.publisherCode === "PersistenceRequired" ? null : { key: Date.now(), landing: true, resending: true, title }, "made");
        refresh();
        return;
      }
      // An earlier payment was cut short after it was signed (a closed tab,
      // say), and the wallet refuses this one, once, making nothing: the
      // earlier one is in Activity and carries on from there. The banner
      // warns of it and offers this one nowhere, as a withdrawal is not
      // offered: it may be the same. What this attempt made is the
      // wallet's to say (`outcome`, "not-made" for this refusal), so the
      // request it was for is released, as for any payment not made.
      if (e?.paymentInterrupted) {
        refresh();
        report({
          key: Date.now(),
          title: "Check Activity before sending again",
          detail: "An earlier payment was interrupted and is already in Activity. Nothing new was sent.",
        }, outcome, { paymentInterrupted: true });
        return;
      }
      const ids = removed();
      if (outcome === "not-made" && ids.length) return rejectRemoved(ids);
      const landing = /not in the ledger yet/.test(e?.message);
      const detail = uiError(e, "Could not send payment");
      if (outcome !== "not-made") {
        report({ key: Date.now(), title: "Payment outcome unavailable", detail, actionLabel: "Refresh", action: () => current() && refresh() }, "unknown");
      } else if (e?.disclosureChanged) {
        // Whom it tells, or whether a card goes, is not what the slide
        // confirmed: nothing was sent, and the pad shows the terms again,
        // decided anew for every payee, for another slide.
        report({
          key: Date.now(),
          title: "Review the payment again",
          detail,
          actionLabel: "Review payment",
          action: () => {
            if (!current()) return;
            setFailure(null);
            if (batch) {
              holder.current = undecideSendDraft(holder.current ?? saved);
              return openSend();
            }
            const payment = latestDraftPayment(items[0], holder);
            openSend(payment.address, payment.amount, payment.queued, false, false, { ...choicesOf(payment), reviewed: null });
          },
        }, outcome, { disclosureChanged: true });
      } else if (e?.requestAlreadySettled) {
        // Another tab paid or dismissed a request paid from its row (or a
        // batch named it twice): nothing was sent, and there is nothing to
        // send again.
        report({ key: Date.now(), title: "Already paid or dismissed", detail, actionLabel: "Refresh", action: () => current() && refresh() }, outcome);
      } else {
        const queueable = batch || (landing && !items[0].queued);
        const queue = queueable ? queuePayments(items, context) : null;
        report({
          key: Date.now(),
          landing,
          title: landing ? "Last payment still landing" : `${title} failed`,
          detail: landing ? "" : detail,
          actionLabel: queueable ? "Queue" : "Retry",
          action: queue ?? (() => {
            if (!current()) return;
            setFailure(null);
            const payment = latestDraftPayment(items[0], holder);
            openSend(payment.address, payment.amount, payment.queued, false, false, choicesOf(payment));
          }),
        }, outcome, queue && landing ? { queue } : {});
      }
    }
    if (current()) refresh();
  };

  // A tip to an X handle: its kept address when the handle has a wallet,
  // else escrow (`GlassWallet.tip`), by the route the user confirmed on the
  // pad. If the handle resolves elsewhere now (it linked a wallet since,
  // so the tip would no longer be revocable), nothing is paid
  // (`route_changed`): a pad still open reads the handle again and shows
  // where the tip goes now (`routeChanged`); once Send has closed, the
  // failure's Check again opens it on the handle. Classified as any
  // payment is.
  // The tip is paid only by the wallet its route was read for (`view`,
  // the pad's): another copy installed since pays nothing and says
  // nothing, as any payment refused in a wallet changed since its review
  // (`walletChanged`).
  const sendTip = async ({ handle, amount, registered, address, profile }, { current, beforePay, report, view }) => {
    const made = () => profile && keepTipProfile(view, profile);
    let attempted = false;
    try {
      await opened;
      if (!current()) return;
      attempted = true;
      await NAMES.as(view).tip(handle, amount, { beforePay, route: registered ? "registered" : "escrow", address: registered ? address : null });
      made();
      if (!current()) return;
      tipsChecked.current.checked = 0;
      refresh().then(() => current() && wallet.deliverPending());
      return;
    } catch (e) {
      if (!current() || e?.walletChanged) return;
      const outcome = attempted ? e?.paymentOutcome ?? "unknown" : "not-made";
      const title = `Tipping @${handle} ${formatBtc(amount)}`;
      if (outcome === "made") {
        made();
        report(e?.publisherCode === "PersistenceRequired" ? null : { key: Date.now(), landing: true, resending: true, title }, "made");
        refresh();
        return;
      }
      // An earlier payment cut short after it signed: nothing was made
      // now, and the tip is offered nowhere, as for any payment.
      if (e?.paymentInterrupted) {
        refresh();
        report({
          key: Date.now(),
          title: "Check Activity before sending again",
          detail: "An earlier payment was interrupted and is already in Activity. Nothing new was sent.",
        }, outcome, { paymentInterrupted: true });
        return;
      }
      const landing = /not in the ledger yet/.test(e?.message);
      const detail = e?.namesCode ? namesErrorMessage(e, handle) : uiError(e, "Could not send the tip");
      if (outcome !== "not-made") {
        report({ key: Date.now(), title: "Tip outcome unavailable", detail, actionLabel: "Refresh", action: () => current() && refresh() }, "unknown");
      } else {
        report({
          key: Date.now(),
          landing,
          title: landing ? "Last payment still landing" : `${title} failed`,
          detail: landing ? "" : detail,
          // For a refusal that reaches Activity (Send closed before it
          // came, or was left since), opening Send again resolves the
          // handle afresh: the user sees where the tip goes now before
          // confirming it.
          actionLabel: e?.namesCode === "route_changed" ? "Check again" : "Retry",
          action: () => {
            if (!current()) return;
            setFailure(null);
            openSend(`@${handle}`, amount);
          },
        }, outcome, { routeChanged: e?.namesCode === "route_changed" });
      }
    }
    if (current()) refresh();
  };

  // Withdraw to a Bitcoin address through the bridge, with the next kept
  // token the bridge will take (`withdrawWithTokens`). Once the coin is made
  // the token went with it (the wallet keeps it for the claim), so it stays
  // used whether or not the bridge has the claim yet; the claim not yet with
  // the bridge is made from Activity's background check.
  const sendWithdrawal = async ({ to, amount, gate, owner, view, reuse }, report) => {
    try {
      await opened;
      await withdrawWithTokens({
        withdraw: (token) => wallet.withdrawals.withdraw(view, to, amount, token, reuse === true),
        used: (token) => wallet.withdrawals.used(view, token),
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
      if (e?.walletChanged) return;
      // An earlier payment or withdrawal was cut short after it was signed
      // (a closed tab, say), and the wallet refuses this one, once, making
      // nothing. The earlier one is in Activity and carries on from there.
      // This attempt is not offered again: the wallet would not refuse it
      // a second time, so both could be paid. Send closes as after a
      // handoff.
      if (e?.paymentInterrupted) {
        refresh();
        report({
          key: Date.now(),
          title: "Check Activity before withdrawing again",
          detail: "An earlier payment or withdrawal was interrupted and is already in Activity. Nothing new was sent.",
        }, "unknown");
        return;
      }
      // The wallet could not confirm from storage whether this withdrawal
      // was kept (`reviewPayment`). It may still be in the stored wallet, so
      // it is not offered again either: both could be paid.
      // Any other attempt whose outcome the wallet could not say
      // (`withdrawalOutcome` "unknown": its answer lost, or this tab's turn
      // failing after it was asked) is not offered again either.
      if (e?.reviewPayment || e?.withdrawalOutcome === "unknown") {
        refresh();
        report({
          key: Date.now(),
          title: "Check Activity before withdrawing again",
          detail: e?.reviewPayment
            ? "The wallet could not confirm whether this withdrawal was saved. Reload, then check Activity before withdrawing again."
            : "The wallet could not tell whether this withdrawal was made. Check Activity before withdrawing again.",
        }, "unknown");
        return;
      }
      const landing = /not in the ledger yet/.test(e?.message);
      report({
        key: Date.now(),
        landing,
        title: landing ? "Last payment still landing" : e?.noTokens ? "No withdrawals left" : e?.scriptReused ? "Address already used" : `Withdrawing ${formatBtc(amount)} failed`,
        // The wallet refuses a second withdrawal to one Bitcoin address
        // before it spends anything (`scriptReused`) unless the user
        // chose to reuse it. Send warns of such an address first, so this
        // is one another tab withdrew to meanwhile: Retry opens Send on it
        // again, where the warning and its choice now show. A refusal that
        // finds Send still open takes it back to that step itself.
        detail: landing ? "" : e?.noTokens ? "This post's withdrawals are used up. Nothing was sent." : e?.scriptReused ? `${ADDRESS_USED_WARNING} Nothing was sent.` : uiError(e, "Could not withdraw"),
        actionLabel: "Retry",
        action: () => {
          setFailure(null);
          openSend(to, amount);
        },
      }, "not-made", e?.scriptReused ? { scriptReused: true } : {});
    }
  };

  // Pay Lightning through the Lightning payout service: an ordinary payment to the
  // service's quote, which pays the Lightning address or invoice within
  // seconds or pays the coins back. Once the payment is made, Activity
  // follows it (`checkLightning`).
  const sendLightning = async ({ to, amount, view, metadata, feeCap, budget }, report) => {
    try {
      await opened;
      const payment = await wallet.lightning.pay(view, to, amount, metadata, feeCap, budget);
      if (payment.recovered) {
        report({ key: Date.now(), title: "Earlier payment found", detail: "Activity shows the earlier payment for this amount. You can start a separate payment from Send." }, "unknown");
      }
      lightningChecked.current = 0;
      refresh().then(() => wallet.deliverPending());
    } catch (e) {
      // Another wallet was installed before this one's turn came: nothing
      // was spent, and the wallet on screen now did not ask for this.
      if (e?.walletChanged) return;
      // An earlier attempt of these terms whose outcome was never heard,
      // asked under address details that changed since: nothing was made
      // now, and a separate payment is started only on the payer's word.
      if (e?.earlierIntent) {
        report({ key: Date.now(), title: "Check the earlier Lightning payment", detail: e.message,
          actionLabel: "Start a separate payment", action: async () => {
            try {
              await wallet.lightning.forgetAttempt(view, e.earlierIntent);
              setFailure(null);
              openSend(to, amount);
            } catch (error) {
              if (!error?.walletChanged) report({ key: Date.now(), title: "Could not start a separate payment", detail: uiError(error) }, "unknown");
            }
          },
        }, "unknown");
        refresh();
        return;
      }
      // What this attempt made is the wallet's to say (`paymentOutcome`):
      // a payment it made is followed from Activity, whatever went wrong
      // after it, and one whose outcome is unknown is not offered again.
      const outcome = e?.paymentOutcome ?? "unknown";
      if (outcome === "made") {
        refresh();
        return;
      }
      if (outcome !== "not-made") {
        report({ key: Date.now(), title: "Payment outcome unavailable", detail: uiError(e, "Could not pay over Lightning"), actionLabel: "Refresh", action: () => refresh() }, "unknown");
        refresh();
        return;
      }
      const landing = /not in the ledger yet/.test(e?.message);
      report({
        key: Date.now(),
        landing,
        title: landing ? "Last payment still landing" : `Paying ${formatBtc(amount)} over Lightning failed`,
        detail: landing ? "" : uiError(e, "Could not pay over Lightning"),
        actionLabel: "Retry",
        action: () => {
          setFailure(null);
          openSend(to, amount);
        },
      }, "not-made");
    }
  };

  // The gift link for `amount`: the gift account is paid at once, and the
  // background cycle delivers its proof like any payment's.
  // In the wallet of Send's view (`view`), where funding was confirmed: refused (`walletChanged`) if another is open by now.
  // Whether each gift was paid, as the wallet `view` names reads its whole
  // history (`giftsFunded`), with every read of it: kept for that view, and
  // shown only while the screen shows it. A read that fails, for the view
  // still shown, leaves each unknown (null), never as it last read.
  const [giftFundingShown, setGiftFunding] = useState({ view: null, of: {} });
  const giftFunding = sameShown(giftFundingShown.view, walletView) ? giftFundingShown.of : {};
  const giftsNow = useRef(gifts);
  giftsNow.current = gifts;
  const readGiftFunding = (view) => {
    const addresses = giftsNow.current.filter((g) => g.status !== "claimed" && typeof g.address === "string").map((g) => g.address);
    if (!addresses.length) return;
    const answered = (of) => setGiftFunding((now) => (sameView(now.view, view) && JSON.stringify(now.of) === JSON.stringify(of) ? now : { view, of }));
    wallet.giftsFunded(view, addresses).then(
      (paid) => answered(Object.fromEntries(addresses.map((address) => [address, paid.includes(address)]))),
      () => { if (sameView(shownView.current, view)) answered(Object.fromEntries(addresses.map((address) => [address, null]))); },
    );
  };
  // The gifts this tab is paying now, by address: shown as being sent, not
  // as unfunded, while the wallet is still making the payment.
  const [givingGifts, setGivingGifts] = useState(() => new Set());
  // Take the same gift-claim path as a recipient, with the sending wallet's
  // view pinned. Only a verified receipt or an already-claimed result ends
  // the gift's eligibility, and a failed claim retains its recovery state.
  const takingBack = useRef(new Set());
  const [takingBackGifts, setTakingBackGifts] = useState(() => new Set());
  // Whether the gift came back (false where it could not be taken back).
  const takeBackGift = async (entry, view) => {
    if (!sameView(view, shownView.current) || takingBack.current.has(entry.id)) return false;
    const gift = readGifts().find((g) => g.id === entry.id && g.address === entry.address);
    if (!gift || gift.status === "claimed" || wallet.givenHere(gift) !== true || (gift.owner && gift.owner !== view.identity)) return false;
    takingBack.current.add(gift.id);
    setTakingBackGifts(new Set(takingBack.current));
    try {
      if (await takeGift(gift.secret, view, true)) {
        try {
          givenGiftStore.advance(gift.id, "claimed");
        } catch {
          // The wallet has settled the claim. A subsequent status read can
          // still update the row when local storage becomes writable again.
        }
        syncGifts();
        return true;
      }
      return false;
    } finally {
      takingBack.current.delete(gift.id);
      setTakingBackGifts(new Set(takingBack.current));
      refreshRef.current?.();
    }
  };

  const sendGift = async (amount, view) => {
    await opened;
    // Kept before it is paid: a reload before the link is copied would
    // otherwise strand the coins.
    // Keep the saved entry on any error: the payment may already be signed
    // or submitted, and a failed recovery read cannot establish otherwise.
    // An unfunded attempt stays listed in Activity as Not funded.
    // Whether it was then paid is the wallet's to say: Activity asks it on
    // the refresh that follows, made or not (`readGiftFunding`).
    let giving = null;
    let secret;
    try {
      secret = await wallet.giveGift(view, amount, (fresh) => {
        // Persist this gift before paying. A storage error aborts the payment.
        // The address its secret names here marks the network it is made on:
        // on another, the same link would name an address nothing was paid to.
        giving = wallet.giftAddress(fresh);
        // The copy of the wallet that pays it (`owner`, `instance`): only
        // its history can say the gift was not paid.
        givenGiftStore.add({ secret: fresh, address: giving, amount, owner: view?.identity ?? null, instance: view?.instance ?? null, created: new Date().toISOString() });
        setGivingGifts((now) => new Set(now).add(giving));
        syncGifts();
      });
    } finally {
      if (giving) setGivingGifts((now) => { const next = new Set(now); next.delete(giving); return next; });
      refresh().then(() => secret && wallet.deliverPending());
    }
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

  // A wallet Create takes starts afresh once it is known to be the unused
  // one made here: another tab may have taken this browser's wallet first
  // (or restored one), and then it opens here with all that tab keeps.
  // The boot's own change of screen (`switchBootScreen`), whether it came
  // before this mounted or after.
  useEffect(() => {
    showBootScreen = (next) => {
      if (next === "wallet") {
        setBalance(null);
        setTransfers([]);
      }
      setScreen(next);
    };
    if (bootScreen) showBootScreen(bootScreen);
    return () => void (showBootScreen = null);
  }, []);

  const started = (taking) => {
    replaceOpened(taking);
    taking.then((fresh) => {
      if (!fresh) return;
      milestone("wallet_created");
      writeCache({ balance: wallet.DEMO_STARTING_BALANCE, transfers: [] });
      forget();
      askFaucet({ first: true });
    }, () => {});
  };
  useEffect(() => {
    if (earlyCreate || claimCreate) started(opened);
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
    // The restore asked about the wallet's X handle (client-wallet.js).
    showRestore();
    setBalance(null);
    setTransfers([]);
    if (replaced) forget();
    setRequest("");
    setScreen("wallet");
  };

  // Activity's second views, as Request has them: the contacts card, and the
  // settings pages (with the courier deeper), shown in place of the history
  // card by the toggles in the foot row. They end with the tab.
  // What Activity's card shows, kept for the view it was opened under: the
  // backup words and a contact's page are that wallet's, so another wallet
  // installed starts at its history.
  const [activityShown, setActivityShown] = useState(() => ({ panel: "history", wallet: walletView }));
  const activityView = sameShown(activityShown.wallet, walletView) ? activityShown.panel : "history";
  // `payment`: for the "unlock" panel, the waiting withdrawal it unlocks,
  // whose bridge's gate the post's tokens are claimed under.
  const setActivityView = (panel, payment = null) => setActivityShown({ panel, wallet: walletView, payment });
  // The history row Request's list of open requests opened: open as
  // Activity first shows.
  const [openedRow, setOpenedRow] = useState(null);
  // The backup words, in Activity's card, as Hold for backup shows them:
  // what a claim's tips ask for once they are in.
  const showBackup = () => {
    setBackupAsked(true);
    setActivityView("backup");
    showTab("activity");
  };
  useEffect(() => {
    if (tab !== "activity") {
      setActivityView("history");
      setOpenedRow(null);
    }
  }, [tab]);
  // Claim tips ends with the settings it showed in: a move to another tab
  // closes it.
  const claimTab = useRef(tab);
  useEffect(() => {
    if (claimTab.current === tab) return;
    claimTab.current = tab;
    setClaimOpen(false);
  }, [tab]);
  const changeCourier = async () => {
    const shown = request;
    if (!shown) return;
    const renamed = await wallet.nameCourier(shown);
    setRequest((now) => (now === shown ? renamed : now));
  };
  const acceptCards = useAcceptCards();
  // The X handles linked, listed in the settings (`SettingsList`).
  const settingsName = NAMES ? { links: tipEntries.links, onOpen: openClaim, full: tipEntries.links.length >= MAX_LINKED_HANDLES } : null;
  // Claim tips, a page of the settings of Request where it was opened from
  // there, else of Activity's, with Back to their list; its Back up opens
  // the backup mnemonic there.
  const claimPage = NAMES && claimOpen && shownClaim ? {
    onBack: () => {
      setClaimOpen(false);
      if (tab === "activity") setActivityView("settings");
    },
    render: (backup) => (
      <ClaimTips
        state={shownClaim}
        faucet={faucetAfterLink(shownClaim, { faucet: wallet.FAUCET, status: offers.status, providers: offers.providers, claims: faucetClaims, asks: faucetAsks })}
        onGetCoins={() => {
          setClaimOpen(false);
          openFaucet();
        }}
        onSignIn={signInWithX}
        onLink={() => linkClaim(shownClaim.code, shownClaim.handle, shownClaim.id, false, shownClaim.session).catch(() => {})}
        onReplace={() => linkClaim(shownClaim.code, shownClaim.handle, shownClaim.id, true, shownClaim.session).catch(() => {})}
        onDecline={() => setClaimView({ step: "declined", handle: shownClaim.handle })}
        onRetry={retryClaim}
        onBackup={() => {
          setBackupAsked(true);
          setClaimOpen(false);
          if (tab === "activity") setActivityView("settings");
          backup();
        }}
      />
    ),
  } : null;
  // The open requests Request lists: those sent to contacts, still open.
  const openRequests = contactRequests.rows.filter((row) => row.kind === "sent" && row.state === "open");
  const people = usePeople(walletView);
  const activityWithdraw = activityView === "withdraw" || activityView === "unlock";
  const activitySettings = activityView === "settings" || (!!claimPage && tab === "activity");
  const courierChanged = async () => { await changeCourier(); showRequest(null); };

  const selectTab = (next) => {
    if (next === "request") openRequest();
    else if (next === "send") openSend();
    else showTab(next);
  };

  // Activity shows one banner at a time: the newest raised takes the place
  // of the one on show, which shows again once the newer one is gone, so no
  // recovery action is lost behind another notice. Of several raised in one
  // go, the first listed here shows first.
  const bannerOrder = useRef([]);
  const bannerRaises = useRef(0);
  const [bannerPick, setBannerPick] = useState(null);
  const banners = [
    faucetTab.error && (
      <CollapsibleBanner key="faucet-tab" title={faucetTab.title} description={faucetTab.error}
        onDismiss={faucetTab.dismiss} dismissLabel="Dismiss" />
    ),
    faucetNotice && (
      <CollapsibleBanner key="faucet" title={faucetNotice.title} description={faucetNotice.description}
        onDismiss={dismissFaucetNotice} dismissLabel="Dismiss" />
    ),
    claimArrived && !claimOpen && !backupAsked && (
      <CollapsibleBanner
        key="tips-arrived"
        title="Your tips arrived"
        description="Back up this wallet so you don't lose them."
        action={<PressDepth className="h-8!" onClick={showBackup}>Back up</PressDepth>}
        onDismiss={() => setBackupAsked(true)}
        dismissLabel="Dismiss"
      />
    ),
    giftNotice && (
      <CollapsibleBanner
        key="gift"
        title={giftNotice.title}
        description={giftNotice.description}
        icon={<Icon path={QR_ICON} className="size-[20px]" />}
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
            <Icon path={HOURGLASS_ICON} className="size-[20px]" />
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
    dataFailure && (
      <CollapsibleBanner
        key="wallet-data"
        title="Wallet data not loaded"
        description={`This wallet's saved requests, labels and queued payments could not be read: ${dataFailure}. Free some browser storage, then retry.`}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
        action={<PressDepth className="h-8!" onClick={retryData}>Retry loading</PressDepth>}
      />
    ),
    publicationFailure && (
      <CollapsibleBanner
        key="publication"
        title="Publication paused"
        description={publicationFailure}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
        action={<PressDepth className="h-8!" onClick={async () => {
          try {
            await wallet.retryPublication(walletView);
          } catch (e) {
            setFailure({ key: Date.now(), title: "Could not retry publication", detail: uiError(e, "Publication failed") });
          }
          refresh();
        }}>Retry publication</PressDepth>}
      />
    ),
    backupFailure && (
      <CollapsibleBanner
        key="backup"
        // A backup made whose app data could not be brought level first.
        title={/^backed up, but/.test(backupFailure) ? "Backup may be incomplete" : "Not backed up"}
        description={/moved on/.test(backupFailure) ? "Another copy of this wallet has moved on since, so this one was not backed up over it." : backupFailure.charAt(0).toUpperCase() + backupFailure.slice(1)}
        icon={<span className="text-[13px] font-semibold text-red-600 dark:text-red-400">!</span>}
        dismissible={false}
      />
    ),
  ].filter(Boolean);
  const raised = banners.map((b) => String(b.key));
  // One that went and came back is raised anew, as one never seen is.
  if (raised.some((key) => !bannerOrder.current.includes(key))) bannerRaises.current += 1;
  bannerOrder.current = [...bannerOrder.current.filter((key) => raised.includes(key)), ...raised.filter((key) => !bannerOrder.current.includes(key)).reverse()];
  // Wallet data that did not load comes before any other: its Retry loading
  // must be within reach before whatever else failed is tried again. And a
  // banner that offers nothing to do and cannot be dismissed (the backup's
  // warning) never takes the place of one that does: it would hold a
  // recovery action, a paused publication's Retry, out of reach until it
  // went by itself. It shows once nothing else is raised.
  // The others stay one tap away (`bannerTurn`, the Next under the banner),
  // so a recovery action is never out of reach behind one that cannot be
  // settled yet; a banner raised since the tap shows first again.
  const passive = (b) => !b.props.action && b.props.dismissible === false;
  const age = (b) => -bannerOrder.current.indexOf(String(b.key));
  const rank = (b) => (b.key === "wallet-data" ? 0 : passive(b) ? 2 : 1);
  const turns = [...banners].sort((a, b) => rank(a) - rank(b) || age(a) - age(b));
  const picked = bannerPick && bannerPick.raises === bannerRaises.current ? turns.find((b) => String(b.key) === bannerPick.key) : null;
  const banner = picked ?? turns[0] ?? null;
  const bannerBody = useRef(null);
  const visibleBannerKey = tab === "activity" && activityView === "history" ? banner?.key : null;
  useLayoutEffect(() => {
    if (bannerBody.current) bannerBody.current.scrollTop = 0;
  }, [visibleBannerKey]);
  const bannerTurn = turns.length > 1 && {
    at: turns.indexOf(banner) + 1,
    of: turns.length,
    next: () => setBannerPick({ key: String(turns[(turns.indexOf(banner) + 1) % turns.length].key), raises: bannerRaises.current }),
  };

  // The frame's settings gear, the same on every tab: Activity's own (over
  // its history), or what Send or Request told (`frameToggles`). None over
  // the contact book: its toggle closes it first.
  const shownToggles = tab === "activity" ? { settingsOn: activitySettings, gear: activityView === "history" && !activitySettings, settings: () => setActivityView("settings") } : frameToggles[tab];
  // A notice waits for Activity's history: never on Send or Request, whose
  // pads, slides and buttons it would cover, nor over Withdraw or the
  // settings, which say nothing of the activity.
  const shownNotice = notice && tab === "activity" && activityView === "history" && !shownToggles?.settingsOn ? notice : null;
  useEffect(() => {
    if (!shownNotice) return;
    const timer = setTimeout(() => setNotice(null), NOTICE_MS);
    return () => clearTimeout(timer);
  }, [shownNotice]);
  const noticeMessage = shownNotice && { key: shownNotice.key, text: shownNotice.text, onDismiss: () => setNotice(null) };
  // The banner takes space in the frame above the card; one opened tall
  // scrolls there so the Activity rows and footer still have room.
  const cardOpen = !!cardOwner && sameShown(cardOwner.view, walletView);
  // My contact, beside the tab bar on every tab and in its style: its
  // card, fullscreen.
  const myContactButton = <MyContactButton onOpen={() => setCardOwner({ view: walletView })} />;

  // Send's latest sends, newest first: the payments Activity's Pay again
  // makes again (to a contact's card), each with that contact's card as it
  // is now, and the gifts whose link is still offered.
  const latestSends = [
    ...shownTransfers.flatMap((tx) => {
      const to = tx.withdrawal ? undefined : payAgainOf(tx);
      return to ? [{ id: tx.id, created: tx.created, amount: tx.amount, name: nameOfTransfer(tx) ?? to.name, card: to.card }] : [];
    }),
    ...gifts.map((g) => giftRow(g, { paying: shownTransfers, giftFunding, givingGifts, takingBackGifts, walletIdentity: walletView?.identity ?? null, walletInstance: walletView?.instance ?? null }))
      .filter(giftOffered)
      .map((tx) => ({ id: tx.id, created: tx.created, amount: tx.amount, name: historyLabel(tx), gift: tx.gift })),
  ].sort((a, b) => (b.created ?? "").localeCompare(a.created ?? ""));

  const renderSend = (inActivity) => (
    <SendFlow
      acceptCards={acceptCards}
      onCourierChanged={courierChanged}
      inActivity={inActivity}
      start={inActivity ? { withdraw: true, unlock: activityView === "unlock" && { payment: activityShown.payment } } : sendStart}
      draft={inActivity ? null : sendDraft.current}
      header={sendTop}
      onFull={inActivity ? undefined : setSendFull}
      onToggles={inActivity ? undefined : sendToggles}
      book={book}
      nameAtMailbox={nameAtMailbox}
      actions={contactActions}
      faucet={faucetContact}
      balance={balance}
      price={price}
      onSend={send}
      onGift={sendGift}
      gifts={gifts}
      recent={inActivity ? [] : latestSends}
      // That contact, that amount, on the pad.
      onPayAgain={(row) => openSend(row.card, row.amount)}
      // Send's gift view follows the return where it was asked for.
      onTakeBackGift={takeBackGift}
      onGiftLink={takeGift}
      onDone={() => { setActivityView("history"); showTab("activity"); }}
      onUnlocked={claimAfterUnlock}
      tipped={tipped}
      profiles={xProfiles}
      onTipBatch={NAMES?.batchAvailable && walletView ? () => {
        // The list's calls are the shown wallet's; the
        // profile lookup names no wallet.
        setTipBatch({ generation: renderedGeneration, names: { ...NAMES.as(walletView), profile: NAMES.profile } });
      } : null}
    />
  );

  // The login and the wallet cross-fade, as do the top sections; a pane
  // slides in from its tab's side while the one it replaces fades out toward
  // the other (popLayout takes the leaving one out of the layout at once).
  return (
    <WalletViewContext.Provider value={walletView}>
    <div className="relative">
      <AnimatePresence initial={false} mode="popLayout">
        {screen === "gift" ? (
          <motion.div key="gift" {...FADE}>
            <GiftLanding
              secret={giftLink.secret}
              onCreate={() => {
                // The gift stays kept until its claim has saved it.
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
                  await replaceOpened(wallet.restoreKeyfile(file));
                  restored(true);
                } catch (e) {
                  throw new Error(uiError(e, "This file is not a wallet"));
                }
              }}
              onRestore={async (words) => {
                try {
                  // The words of the wallet stored here open it as it is.
                  restored((await replaceOpened(wallet.initialize(words))).restored);
                } catch (e) {
                  throw new Error(uiError(e, "Could not unlock wallet"));
                }
              }}
            />
          </motion.div>
        ) : (
          <motion.div key="wallet" {...FADE}>
            <NoticeContext.Provider value={noticeMessage}>
            <MyCardOpen.Provider value={cardOpen}>
            <WalletFrame
              key={walletFrameKey}
              tab={tab}
              onSelect={selectTab}
              action={myContactButton}
              contacts={
                <ContactsButton
                  on={bookOpen}
                  onClick={() => {
                    setBookOpen(!bookOpen);
                    people.setPanel({ view: "list" });
                  }}
                />
              }
              settings={!bookOpen && shownToggles?.gear && <SettingsGear label={tab === "send" ? "Send settings" : "Request settings"} onClick={shownToggles.settings} />}
              full={bookOpen || (tab === "activity" ? activitySettings : tab === "request" ? requestFull : sendFull)}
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
                {/* Under the contact book the pane takes no input: its pad
                    would still hear the keyboard, and its slide the Tab key. */}
                <div className="contents" inert={bookOpen || undefined}>
                <AnimatePresence initial={false} mode="popLayout" custom={shift}>
                  <Pane key={tab === "send" ? `send-${sendStart.key}` : tab} dir={shift}>
                    {tab === "activity" && (
                      <div className="relative flex min-h-0 flex-1 flex-col overflow-x-hidden">
                      {/* The banner stands over the history; the contacts, the
                          settings and Withdraw take the card without it. */}
                      {/* The body and pager share the height limit so the
                          history keeps its room. Only the body scrolls and
                          animates, so Next stays visible and keeps focus. */}
                      <div className="flex max-h-[min(200px,32dvh)] shrink-0 flex-col">
                        <div ref={bannerBody} className="no-scrollbar min-h-0 overflow-y-auto [overflow-anchor:none]">
                          <AnimatePresence initial={false}>
                            {activityView === "history" && banner && (
                              <Collapse key={banner.key}>
                                <div className={bannerTurn ? "pb-1" : "pb-3"}>{banner}</div>
                              </Collapse>
                            )}
                          </AnimatePresence>
                        </div>
                        {activityView === "history" && banner && bannerTurn && (
                          <div className="flex shrink-0 items-center justify-end gap-1 pb-2 text-[12px]">
                            <span aria-live="polite">{bannerTurn.at} of {bannerTurn.of}</span>
                            <TextAction icon={CHEVRON_RIGHT_ICON} label="Show the next notice" onClick={bannerTurn.next}>Next</TextAction>
                          </div>
                        )}
                      </div>
                      {activitySettings ? (
                        <div className="flex min-h-0 flex-1 flex-col gap-2">
                          <WalletSettings actions={contactActions} acceptCards={acceptCards} onCourierChanged={courierChanged} handles={settingsName} claim={claimPage} onClose={() => setActivityView("history")} />
                        </div>
                      ) : (
                      <BoxFrame view={activityWithdraw ? activityView : "history"}>
                      {activityWithdraw ? renderSend(true) : (
                      <ActivityLayout
                        message={<CardNotice />}
                        foot={(wallet.withdrawals.available || wallet.lightning.available || wallet.FAUCET) && (
                          <ActivityFoot withdraw={wallet.withdrawals.available || wallet.lightning.available ? <WithdrawButton onClick={() => setActivityView("withdraw")} /> : null} more={wallet.FAUCET ? <GetCoinsLink onClick={openFaucet} /> : null} />
                        )}
                        history={
                          <AnimatePresence initial={false} mode="wait">
                            <motion.div key={transfers.length || shownQueued.length || gifts.length || historyRequests.length || contactRequests.rows.length || introduced.length ? "history" : "empty"} {...FADE}>
                              {transfers.length || shownQueued.length || gifts.length || historyRequests.length || contactRequests.rows.length || introduced.length ? (
                                <History
                                  initialOpen={openedRow}
                                  transfers={shownTransfers}
                                  onUnlockWithdrawals={(tx) => setActivityView("unlock", tx.id)}
                                  queued={shownQueued}
                                  gifts={gifts}
                                  giftFunding={giftFunding}
                                  givingGifts={givingGifts}
                                  takingBackGifts={takingBackGifts}
                                  walletIdentity={walletView?.identity ?? null}
                                  walletInstance={walletView?.instance ?? null}
                                  requests={historyRequests}
                                  requestStatus={requestStatus}
                                  contactRows={contactRequests.rows}
                                  introduced={introduced}
                                  contacts={book.contacts}
                                  rowPayments={rowPayments}
                                  balance={balanceRead ? balance : null}
                                  paidRequests={contactRequests.paid}
                                  price={price}
                                  nameOf={nameOfTransfer}
                                  labelOf={labelOfTransfer}
                                  onName={(tx, name) => rememberPayees({ [`mailbox:${tx.recipientMailbox}`]: name ? LABEL_PREFIX + name : null })}
                                  contactOf={contactOfTransfer}
                                  payAgainOf={payAgainOf}
                                  contactCards={new Set(book.contacts.map((c) => c.card))}
                                  // The wallet cancels no request sent to a contact still pending.
                                  pendingContacts={new Set(book.contacts.filter((c) => c.pending).map((c) => c.id))}
                                  acceptCards={acceptCards.on}
                                  onAddContact={(card) => {
                                    setBookOpen(true);
                                    people.setPanel({ view: "add", card });
                                  }}
                                  // A request paid from its row must still be open when the wallet pays it.
                                  // Where it was listed goes with it (`listed`): that listing must still hold it.
                                  onPay={(request, { requireUnpaid = false, listed = null } = {}) => openSend(request, 0, null, false, false, { requireUnpaid, listed })}
                                  // Paid from its row, by its slide: false when nothing was sent.
                                  onPayNow={(request, amount, to) => payFromRow(book.view, request, amount, to)}
                                  // Added and paid: anonymously, as the wallet pays a contact
                                  // whose acceptance it has not heard confirmed (`attribution`
                                  // names nobody until then), so nothing claims to tell them.
                                  // Both in the wallet the book that listed it was read under.
                                  onAcceptIntroduction={async (introduction, request, name, pay) => {
                                    const { view } = book;
                                    const contact = await contactActions.acceptIntroduction(introduction.mailbox, name);
                                    if (!pay) return;
                                    // Accepted, the request is the contact's (its record, by the
                                    // contact's id and its hash): that record must still be open
                                    // when the wallet pays it, so a cancellation since is not paid.
                                    const listed = Number.isSafeInteger(contact) ? { received: { contact, hash: request.hash } } : null;
                                    if (request.amount) payFromRow(view, request.request, request.amount, { listed });
                                    else openSend(request.request, 0, null, false, false, { requireUnpaid: true, listed });
                                  }}
                                  onDismissIntroduction={(introduction) => contactActions.dismissIntroduction(introduction.mailbox, introduction.requests.map((r) => r.hash)).catch(() => refreshRef.current?.())}
                                  onResend={(q) => openSend(q.address, q.amount, q.id, false, false, choicesOf(q))}
                                  onTakeBackGift={(gift) => takeBackGift(gift, walletView)}
                                  onShowRequest={(entry) => {
                                    showRequest(entry.request);
                                    openRequest("qr");
                                  }}
                                  onDismissRequested={(entry) => {
                                    // Every contact's open request of that hash is dismissed.
                                    setBook((previous) => ({ ...previous, requested: previous.requested.filter((r) => r.hash !== entry.hash), received: previous.received.map((r) => (r.hash === entry.hash && r.state === "open" ? { ...r, state: "dismissed" } : r)) }));
                                    contactActions.dismissRequest(entry.hash).catch(() => refreshRef.current?.());
                                  }}
                                  onCancelRequested={(entry) => {
                                    setBook((previous) => ({ ...previous, sent: previous.sent.map((r) => (r.hash === entry.hash ? { ...r, state: "cancelled" } : r)) }));
                                    contactActions.cancelRequest(entry.contact, entry.hash).catch((e) => {
                                      setFailure({ key: Date.now(), title: "Could not cancel the request", detail: uiError(e, "Could not cancel the request") });
                                      refreshRef.current?.();
                                    });
                                  }}
                                  faucetBusy={faucetBusy}
                                  welcomeAvailable={offers.welcome}
                                  coordinationAvailable={canCoordinateFaucet}
                                  onRetryFaucet={openFaucet}
                                  onTakeBack={takeBackTip}
                                  profiles={xProfiles}
                                />
                              ) : (
                                <NoTransactions />
                              )}
                            </motion.div>
                          </AnimatePresence>
                        }
                      />
                      )}
                      </BoxFrame>
                      )}
                      </div>
                    )}
                    {tab === "request" && (
                      <RequestPanel
                        draft={requestDraft.current}
                        request={requestCheck ? request : ""}
                        acceptCards={acceptCards}
                        checked={requestCheck}
                        shown={(displaySelectedRequest && requestCheck?.owner && requestCheck.owner === metadataIdentity && requests.find((entry) => entry.request === shownRequest && requestCheck.holds(entry.request))) || null}
                        book={book}
                        price={price}
                        initialMode={requestInitialMode}
                        // A request's code opened from Activity's row closes back to Activity.
                        onCloseCode={requestInitialMode === "qr" ? () => showTab("activity") : undefined}
                        contact={requestContact}
                        header={requestTop}
                        onFull={setRequestFull}
                        onToggles={requestToggles}
                        onCreate={createRequest}
                        onReveal={revealHeld}
                        onShow={showRequest}
                        onCourier={changeCourier}
                        actions={contactActions}
                        onAsk={askContact}
                        viewRef={requestView}
                        name={settingsName}
                        claim={claimPage}
                        open={openRequests}
                      />
                    )}
                    {tab === "send" && renderSend(false)}
                  </Pane>
                </AnimatePresence>
                </div>
                {/* The contact book over the tab's pane, which keeps its state under it. */}
                <AnimatePresence initial={false}>
                  {bookOpen && (
                    <motion.div key="book" {...FADE} className="absolute inset-0 z-20 flex flex-col gap-2 bg-white dark:bg-black">
                      <BoxFrame view="contacts">
                        <ContactRows
                          contacts={book.contacts}
                          introductions={book.introductions}
                          sent={book.sent}
                          empty={book.contacts.length === 0}
                          faucet={faucetContact}
                          allContacts={book.contacts}
                          panel={people.panel}
                          onPanel={people.setPanel}
                          nameField={people.nameField}
                          actions={contactActions}
                          onSend={(c) => openSend(c.card)}
                          onRequest={(c) => openRequest(null, c)}
                        />
                      </BoxFrame>
                      {/* Back, as under the settings: from a contact's page,
                          an introduction or a form to the list, from the
                          list back to the tab. */}
                      {people.panel.view === "list" ? (
                        <FootButton icon={CHEVRON_LEFT_ICON} label="Close contacts" onClick={() => setBookOpen(false)}>Back</FootButton>
                      ) : people.panel.view === "request" ? (
                        <FootButton icon={CHEVRON_LEFT_ICON} label="Back to the contact" onClick={() => people.setPanel({ view: "contact", contact: people.panel.contact })}>Back</FootButton>
                      ) : (
                        <FootButton icon={CHEVRON_LEFT_ICON} label="Back to the contact list" onClick={() => people.setPanel({ view: "list" })}>Back</FootButton>
                      )}
                    </motion.div>
                  )}
                </AnimatePresence>
              </div>
            </WalletFrame>
            <AnimatePresence>{cardOpen && <MyCardDialog key="my-card" actions={contactActions} onClose={() => setCardOwner(null)} />}</AnimatePresence>
            {activeTipBatch && (
              <Modal open onClose={() => setTipBatch(null)} title="Tip a list on X">
                <TipBatch names={activeTipBatch}
                  onPaid={() => {
                    if (renderedGeneration !== walletGeneration.current) return;
                    tipsChecked.current.checked = 0;
                    refresh().then(() => renderedGeneration === walletGeneration.current && wallet.deliverPending());
                  }}
                  onActivity={() => { setTipBatch(null); showTab("activity"); }} />
              </Modal>
            )}
            {NAMES && (
              <Modal open={restoreOpen(restoreAsk) && restoreDeferred !== renderedGeneration} onClose={() => {}} showClose={false} closeOnEscape={false} closeOnBackdrop={false} title="X handle">
                <RestoreHandle key={renderedGeneration} unsaved={restoreHeld} onAnswer={(handle) => answerRestore(handle, renderedGeneration)} onDefer={() => setRestoreDeferred(renderedGeneration)} />
              </Modal>
            )}
            </MyCardOpen.Provider>
            </NoticeContext.Provider>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
    </WalletViewContext.Provider>
  );
}

// Reduced motion keeps the fades and drops the movement.
watchSystemTheme();
createRoot(document.getElementById("root")).render(
  <MotionConfig reducedMotion="user">
    <App />
  </MotionConfig>,
);
